package store

import (
	"cmp"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"slices"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgtype"

	"github.com/magickvoice/sentinel/server/gateway/internal/auth"
)

// CallSummary matches the CallSummary schema in contracts/openapi.yaml.
type CallSummary struct {
	ID             string     `json:"id"`
	StartedAt      time.Time  `json:"started_at"`
	EndedAt        *time.Time `json:"ended_at"`
	DurationMS     *int       `json:"duration_ms"`
	UserUID        string     `json:"user_uid"`
	AccountRef     *string    `json:"account_ref"`
	Direction      *string    `json:"direction"`
	CaptureTier    string     `json:"capture_tier"`
	Status         string     `json:"status"`
	Disposition    *string    `json:"disposition"`
	Summary        *string    `json:"summary"`
	SentimentDelta *float64   `json:"sentiment_delta"`
	FlagCount      int        `json:"flag_count"`
	MaxSeverity    *string    `json:"max_severity"`
	PTP            *PTP       `json:"ptp"`
	// ContinuesCallID names the earlier record of the same conversation. The
	// all-zero UUID means there was one and it cannot be identified. The named call
	// may not exist, or may not be visible to this caller.
	ContinuesCallID *string `json:"continues_call_id"`
	// ClockFault is why StartedAt is known to be wrong, or nil.
	ClockFault *string `json:"clock_fault"`
}

type PTP struct {
	Present          bool    `json:"present"`
	AmountPaise      *int64  `json:"amount_paise"`
	DueDate          *string `json:"due_date"`
	Confidence       float64 `json:"confidence"`
	AgentConfirmed   *bool   `json:"agent_confirmed"`
	AgentAmountPaise *int64  `json:"agent_amount_paise"`
	AgentDueDate     *string `json:"agent_due_date"`
	// The transcript span the amount and date were read from. Without it a reviewer
	// cannot jump to the promise, which is the whole point of extracting one.
	EvidenceSpanMS []int32 `json:"evidence_span_ms,omitempty"`
}

// CallFilter is the query surface shared by the me, team and compliance listings.
type CallFilter struct {
	UserUID     string
	TeamID      string
	From        *time.Time
	To          *time.Time
	Disposition string
	Search      string
	HasFlags    *bool
	Limit       int
	Cursor      *time.Time
}

func (f CallFilter) limit() int {
	switch {
	case f.Limit <= 0:
		return 50
	case f.Limit > 200:
		return 200
	default:
		return f.Limit
	}
}

const callSelect = `
SELECT c.id::text, c.started_at, c.ended_at, c.duration_ms, c.user_uid, c.account_ref,
       c.direction, c.capture_tier, c.status,
       a.disposition, a.summary, (a.sentiment->>'delta')::float8,
       COALESCE(f.n, 0), f.max_severity,
       p.amount_paise, p.due_date::text, p.confidence,
       p.agent_confirmed, p.agent_amount_paise, p.agent_due_date::text,
       lower(p.extracted_span), upper(p.extracted_span),
       c.continues_call_id::text, c.clock_fault
  FROM calls c
  LEFT JOIN analyses a ON a.call_id = c.id
  LEFT JOIN ptps p ON p.call_id = c.id
  LEFT JOIN LATERAL (
        SELECT count(*) AS n,
               (ARRAY['critical','high','medium','low'])[
                 min(array_position(ARRAY['critical','high','medium','low'], severity))
               ] AS max_severity
          FROM flags fl WHERE fl.call_id = c.id AND fl.established
  ) f ON true
`

// ListCalls returns a page of calls visible to the caller.
//
// Visibility is not expressed here: row-level security already limits the rows to
// what this role may see. The filters below narrow that set, they do not widen it,
// which is why a supervisor passing another team's id gets an empty page rather than
// someone else's calls.
func (s *Store) ListCalls(ctx context.Context, id *auth.Identity, f CallFilter) ([]CallSummary, *time.Time, error) {
	out := []CallSummary{}
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		defer func() { _ = auditList(ctx, tx, id, f, out) }()
		rows, err := tx.Query(ctx, callSelect+`
 WHERE ($1::text  IS NULL OR c.user_uid = $1)
   AND ($2::uuid  IS NULL OR c.team_id = $2)
   AND ($3::timestamptz IS NULL OR c.started_at >= $3)
   AND ($4::timestamptz IS NULL OR c.started_at <  $4)
   AND ($5::text  IS NULL OR a.disposition = $5)
   AND ($6::timestamptz IS NULL OR c.started_at < $6)
   AND ($7::text  IS NULL OR EXISTS (
         SELECT 1 FROM transcripts t
          WHERE t.call_id = c.id
            AND to_tsvector('simple', t.text) @@ plainto_tsquery('simple', $7)))
   AND ($8::boolean IS NULL OR c.has_flags = $8)
 ORDER BY c.started_at DESC
 LIMIT $9`,
			nullText(f.UserUID), nullUUID(f.TeamID), f.From, f.To,
			nullText(f.Disposition), f.Cursor, nullText(f.Search), f.HasFlags, f.limit())
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			c, err := scanCall(rows)
			if err != nil {
				return err
			}
			out = append(out, c)
		}
		return rows.Err()
	})
	if err != nil {
		return nil, nil, err
	}
	var next *time.Time
	if len(out) == f.limit() {
		next = &out[len(out)-1].StartedAt
	}
	return out, next, nil
}

// auditList records a listing that returned call content.
//
// Spec section 12.8 requires the audit log to cover reads and exports, not only
// writes, and a page of this listing carries summaries and account references — a
// reviewer paging the compliance queue reads borrower data, and that has to leave a
// trace. Auditing only the detail view would miss it entirely.
//
// The entry holds call ids and counts. It deliberately does not hold the free-text
// search term: a QA user searching for a borrower by name would otherwise write that
// name into a table the whole tenant's admins can read, which is the leak the audit
// log exists to detect rather than to cause.
func auditList(ctx context.Context, tx pgx.Tx, id *auth.Identity, f CallFilter, out []CallSummary) error {
	if len(out) == 0 {
		return nil
	}
	// Cap the id list. A 200-row page is a legitimate export-shaped read and the
	// count plus the first ids are enough to reconstruct it from the query log.
	const maxIDs = 200
	ids := make([]string, 0, min(len(out), maxIDs))
	for i, c := range out {
		if i == maxIDs {
			break
		}
		ids = append(ids, c.ID)
	}
	return auditTx(ctx, tx, id, "call.list", "call", "", map[string]any{
		"count":      len(out),
		"call_ids":   ids,
		"searched":   f.Search != "",
		"user_uid":   f.UserUID,
		"team_id":    f.TeamID,
		"has_flags":  f.HasFlags,
	})
}

func min(a, b int) int {
	if a < b {
		return a
	}
	return b
}

func scanCall(rows pgx.Rows) (CallSummary, error) {
	var c CallSummary
	var amount, agentAmount *int64
	var dueDate, agentDueDate *string
	var confidence *float64
	var agentConfirmed *bool
	var spanStart, spanEnd *int32
	err := rows.Scan(&c.ID, &c.StartedAt, &c.EndedAt, &c.DurationMS, &c.UserUID,
		&c.AccountRef, &c.Direction, &c.CaptureTier, &c.Status,
		&c.Disposition, &c.Summary, &c.SentimentDelta, &c.FlagCount, &c.MaxSeverity,
		&amount, &dueDate, &confidence, &agentConfirmed, &agentAmount, &agentDueDate,
		&spanStart, &spanEnd, &c.ContinuesCallID, &c.ClockFault)
	if err != nil {
		return c, err
	}
	if confidence != nil {
		c.PTP = &PTP{
			Present: amount != nil, AmountPaise: amount, DueDate: dueDate,
			Confidence: *confidence, AgentConfirmed: agentConfirmed,
			AgentAmountPaise: agentAmount, AgentDueDate: agentDueDate,
		}
		if spanStart != nil && spanEnd != nil {
			c.PTP.EvidenceSpanMS = []int32{*spanStart, *spanEnd}
		}
	}
	return c, nil
}

// CallDetail adds the transcript, sentiment and flags.
type CallDetail struct {
	CallSummary
	Transcript    []TranscriptTurn `json:"transcript"`
	Sentiment     json.RawMessage  `json:"sentiment"`
	Flags         []Flag           `json:"flags"`
	TalkRatio     *float64         `json:"talk_ratio"`
	Interruptions *int             `json:"interruptions"`
	NextAction    *string          `json:"next_action"`
	AudioURL      *string          `json:"audio_url"`
	// ContinuedByCallID is the record that carries this conversation on, if it has
	// arrived and the caller may see it.
	ContinuedByCallID *string `json:"continued_by_call_id"`
	// RulesSkipped lists compliance rules that were not assessed on this record.
	// "No finding" and "not assessed" are different answers.
	RulesSkipped json.RawMessage `json:"rules_skipped"`
}

type TranscriptTurn struct {
	Channel    int16    `json:"channel"`
	Speaker    string   `json:"speaker"`
	StartMS    int      `json:"start_ms"`
	EndMS      int      `json:"end_ms"`
	Text       string   `json:"text"`
	Confidence *float64 `json:"confidence"`
}

type Flag struct {
	ID             string  `json:"id"`
	CallID         string  `json:"call_id"`
	RuleID         string  `json:"rule_id"`
	RuleSetVersion int     `json:"rule_set_version"`
	Severity       string  `json:"severity"`
	Tier           int     `json:"tier"`
	SpanStartMS    *int    `json:"span_start_ms"`
	SpanEndMS      *int    `json:"span_end_ms"`
	EvidenceText   *string `json:"evidence_text"`
	JudgeRationale *string `json:"judge_rationale"`
	// CrossRecord marks a finding that holds only if two linked recordings are one call.
	CrossRecord bool `json:"cross_record"`
	// NeedsReview is true while nobody has confirmed that link: neither the judge nor a
	// reviewer. Such a flag is a suspicion and must not be presented as a finding.
	NeedsReview   bool       `json:"needs_review"`
	Status        string     `json:"status"`
	ReviewerUID   *string    `json:"reviewer_uid"`
	AgentResponse *string    `json:"agent_response"`
	ResolvedAt    *time.Time `json:"resolved_at"`
	CreatedAt     time.Time  `json:"created_at"`
}

// GetCall loads one call. Reading call content is audited, not just writing it: a
// compliance product must be able to answer who read a borrower's call.
func (s *Store) GetCall(ctx context.Context, id *auth.Identity, callID string) (*CallDetail, error) {
	var d CallDetail
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		rows, err := tx.Query(ctx, callSelect+` WHERE c.id = $1`, callID)
		if err != nil {
			return err
		}
		found := rows.Next()
		if !found {
			rows.Close()
			return ErrNotFound
		}
		d.CallSummary, err = scanCall(rows)
		rows.Close()
		if err != nil {
			return err
		}

		// The subquery runs under the caller's own row-level security, like the row
		// it hangs off, so it cannot reveal a call they may not open.
		if err := tx.QueryRow(ctx,
			`SELECT c.rules_skipped,
			        (SELECT n.id::text FROM calls n
			          WHERE n.tenant_id = c.tenant_id AND n.continues_call_id = c.id
			          ORDER BY n.started_at LIMIT 1)
			   FROM calls c WHERE c.id = $1`, callID,
		).Scan(&d.RulesSkipped, &d.ContinuedByCallID); err != nil {
			return err
		}

		if err := tx.QueryRow(ctx,
			`SELECT a.sentiment, a.talk_ratio, a.interruptions, a.next_action
			   FROM analyses a WHERE a.call_id = $1`, callID,
		).Scan(&d.Sentiment, &d.TalkRatio, &d.Interruptions, &d.NextAction); err != nil &&
			!errors.Is(err, pgx.ErrNoRows) {
			return err
		}

		d.Transcript, err = transcriptTurns(ctx, tx, callID)
		if err != nil {
			return err
		}
		d.Flags, err = flagsForCall(ctx, tx, callID)
		if err != nil {
			return err
		}
		return auditTx(ctx, tx, id, "call.read", "call", callID, nil)
	})
	if err != nil {
		return nil, err
	}
	return &d, nil
}

// transcriptTurns merges the two channels into a single time-ordered list.
//
// There is no diarization step and there must never be one: the channels are already
// separate, so the speaker is known exactly rather than inferred.
func transcriptTurns(ctx context.Context, tx pgx.Tx, callID string) ([]TranscriptTurn, error) {
	rows, err := tx.Query(ctx,
		`SELECT channel, text, word_timings, confidence FROM transcripts
		  WHERE call_id = $1 ORDER BY channel`, callID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	var channels [][]TranscriptTurn
	for rows.Next() {
		var channel int16
		var text string
		var timings []byte
		var confidence *float64
		if err := rows.Scan(&channel, &text, &timings, &confidence); err != nil {
			return nil, err
		}
		speaker := "borrower"
		if channel == 1 {
			speaker = "agent"
		}
		var timed []struct {
			StartMS int    `json:"start_ms"`
			EndMS   int    `json:"end_ms"`
			Text    string `json:"text"`
		}
		if err := json.Unmarshal(timings, &timed); err != nil || len(timed) == 0 {
			if text != "" {
				channels = append(channels, []TranscriptTurn{{
					Channel: channel, Speaker: speaker, Text: text, Confidence: confidence,
				}})
			}
			continue
		}
		words := make([]TranscriptTurn, 0, len(timed))
		for _, w := range timed {
			words = append(words, TranscriptTurn{
				Channel: channel, Speaker: speaker,
				StartMS: w.StartMS, EndMS: w.EndMS, Text: w.Text, Confidence: confidence,
			})
		}
		channels = append(channels, words)
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	return turnsFromWords(channels), nil
}

const (
	// turnPauseMS ends a turn whoever speaks next.
	turnPauseMS = 1000
	// turnReplyPauseMS ends one when the other side spoke in the gap. Without it a quick
	// question, answer, question reads as two questions followed by an answer.
	turnReplyPauseMS = 200
)

// turnsFromWords joins each channel's words into turns and orders the turns by when they
// start. Words are never moved between channels, and when both sides talk at once each
// keeps its own turn, so an interruption reads as one.
func turnsFromWords(channels [][]TranscriptTurn) []TranscriptTurn {
	byStart := func(a, b TranscriptTurn) int { return cmp.Compare(a.StartMS, b.StartMS) }
	for _, words := range channels {
		slices.SortStableFunc(words, byStart)
	}
	spokeBetween := func(self, from, to int) bool {
		for i, words := range channels {
			if i == self {
				continue
			}
			at, _ := slices.BinarySearchFunc(words, from, func(w TranscriptTurn, ms int) int {
				return cmp.Compare(w.StartMS, ms)
			})
			if at < len(words) && words[at].StartMS < to {
				return true
			}
		}
		return false
	}

	turns := []TranscriptTurn{}
	for i, words := range channels {
		for n, w := range words {
			if n > 0 {
				last := &turns[len(turns)-1]
				gap := w.StartMS - last.EndMS
				if gap < turnPauseMS &&
					(gap < turnReplyPauseMS || !spokeBetween(i, last.EndMS, w.StartMS)) {
					last.Text += " " + w.Text
					last.EndMS = max(last.EndMS, w.EndMS)
					continue
				}
			}
			turns = append(turns, w)
		}
	}
	slices.SortStableFunc(turns, byStart)
	return turns
}

// flags.established (migration 0010) is false for a suspicion that rests on two linked
// recordings. Those are listed for reviewers but left out of every count.
const flagColumns = `id::text, call_id::text, rule_id, rule_set_version, severity, tier,
	span_start_ms, span_end_ms, evidence_text, judge_rationale, cross_record,
	NOT established AND status <> 'dismissed', status, reviewer_uid, agent_response,
	resolved_at, created_at`

func scanFlag(row pgx.Row, f *Flag) error {
	return row.Scan(&f.ID, &f.CallID, &f.RuleID, &f.RuleSetVersion, &f.Severity,
		&f.Tier, &f.SpanStartMS, &f.SpanEndMS, &f.EvidenceText, &f.JudgeRationale,
		&f.CrossRecord, &f.NeedsReview, &f.Status, &f.ReviewerUID, &f.AgentResponse,
		&f.ResolvedAt, &f.CreatedAt)
}

func flagsForCall(ctx context.Context, tx pgx.Tx, callID string) ([]Flag, error) {
	rows, err := tx.Query(ctx,
		`SELECT `+flagColumns+`
		   FROM flags WHERE call_id = $1 ORDER BY severity, span_start_ms`, callID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	return scanFlags(rows)
}

func scanFlags(rows pgx.Rows) ([]Flag, error) {
	out := []Flag{}
	for rows.Next() {
		var f Flag
		if err := scanFlag(rows, &f); err != nil {
			return nil, err
		}
		out = append(out, f)
	}
	return out, rows.Err()
}

// FlagFilter drives the compliance queue.
type FlagFilter struct {
	Severity string
	Status   string
	RuleID   string
	// From and To bound when the flag was raised, by our clock.
	From, To *time.Time
	Limit    int
	// Cursor is the last flag of the previous page.
	Cursor *FlagCursor
}

// FlagCursor is a flag's place in the queue. The id alone would not do: the flag may have
// been resolved, and so left the listing, by the time the next page is asked for.
type FlagCursor struct {
	Severity string    `json:"s"`
	RaisedAt time.Time `json:"t"`
	ID       string    `json:"i"`
}

func (c FlagCursor) String() string {
	b, _ := json.Marshal(c)
	return base64.RawURLEncoding.EncodeToString(b)
}

// ParseFlagCursor reverses String.
func ParseFlagCursor(s string) (*FlagCursor, error) {
	b, err := base64.RawURLEncoding.DecodeString(s)
	if err != nil {
		return nil, err
	}
	var c FlagCursor
	if err := json.Unmarshal(b, &c); err != nil {
		return nil, err
	}
	var id pgtype.UUID
	if err := id.Scan(c.ID); err != nil {
		return nil, err
	}
	return &c, nil
}

// ListFlags returns a page of the queue, worst severity first and newest first within
// one, and where the next page starts if there may be one.
func (s *Store) ListFlags(ctx context.Context, id *auth.Identity, f FlagFilter) ([]Flag, *FlagCursor, error) {
	out := []Flag{}
	var next *FlagCursor
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		limit := f.Limit
		if limit <= 0 {
			limit = 50
		}
		limit = min(limit, 200)
		var after FlagCursor
		if f.Cursor != nil {
			after = *f.Cursor
		}
		rows, err := tx.Query(ctx,
			`SELECT `+flagColumns+`
			   FROM flags, array_position(ARRAY['critical','high','medium','low'], severity) AS rank
			  WHERE ($1::text IS NULL OR severity = $1)
			    AND ($2::text IS NULL OR status = $2)
			    AND ($3::text IS NULL OR rule_id = $3)
			    AND ($4::timestamptz IS NULL OR created_at >= $4)
			    AND ($5::timestamptz IS NULL OR created_at <  $5)
			    AND ($6::uuid IS NULL
			         OR rank > array_position(ARRAY['critical','high','medium','low'], $7)
			         OR (severity = $7 AND (created_at, id) < ($8, $6)))
			  ORDER BY rank, created_at DESC, id DESC
			  LIMIT $9`,
			nullText(f.Severity), nullText(f.Status), nullText(f.RuleID), f.From, f.To,
			nullUUID(after.ID), after.Severity, after.RaisedAt, limit)
		if err != nil {
			return err
		}
		defer rows.Close()
		if out, err = scanFlags(rows); err != nil || len(out) < limit {
			return err
		}
		last := out[len(out)-1]
		next = &FlagCursor{Severity: last.Severity, RaisedAt: last.CreatedAt, ID: last.ID}
		return nil
	})
	return out, next, err
}

// UpdateFlag assigns, upholds or dismisses a flag, writing the reviewer trail.
func (s *Store) UpdateFlag(ctx context.Context, id *auth.Identity, flagID, status, reviewerUID, note string, at time.Time) (*Flag, error) {
	var f Flag
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		var resolvedAt *time.Time
		if status == "upheld" || status == "dismissed" {
			resolvedAt = &at
		}
		row := tx.QueryRow(ctx,
			`UPDATE flags
			    SET status = COALESCE(NULLIF($2,''), status),
			        reviewer_uid = COALESCE(NULLIF($3,''), reviewer_uid),
			        reviewer_note = COALESCE(NULLIF($4,''), reviewer_note),
			        resolved_at = COALESCE($5, resolved_at)
			  WHERE id = $1
			  RETURNING `+flagColumns,
			flagID, status, reviewerUID, note, resolvedAt)
		if err := scanFlag(row, &f); err != nil {
			if errors.Is(err, pgx.ErrNoRows) {
				return ErrNotFound
			}
			return err
		}
		return auditTx(ctx, tx, id, "flag.update", "flag", flagID,
			map[string]any{"status": status})
	})
	if err != nil {
		return nil, err
	}
	return &f, nil
}

// RespondToFlag records an agent's response to a flag on their own call.
//
// An agent who can see and contest a flag treats the system as a tool; one who only
// hears about flags in a review treats it as surveillance. RLS restricts the update
// to the agent's own calls.
func (s *Store) RespondToFlag(ctx context.Context, id *auth.Identity, flagID, response string) (*Flag, error) {
	var f Flag
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		row := tx.QueryRow(ctx,
			`UPDATE flags SET agent_response = $2 WHERE id = $1
			 RETURNING `+flagColumns,
			flagID, response)
		if err := scanFlag(row, &f); err != nil {
			if errors.Is(err, pgx.ErrNoRows) {
				return ErrNotFound
			}
			return err
		}
		return auditTx(ctx, tx, id, "flag.agent_response", "flag", flagID, nil)
	})
	if err != nil {
		return nil, err
	}
	return &f, nil
}

// Confirmation is an agent's correction of a call's disposition and PTP.
type Confirmation struct {
	Disposition string
	PTPPresent  bool
	AmountPaise *int64
	DueDate     *string
	Note        string
}

// ConfirmCall records the agent's corrections without overwriting the model's
// extraction: both are kept so accuracy can be measured against real corrections.
func (s *Store) ConfirmCall(ctx context.Context, id *auth.Identity, callID string, c Confirmation, windowHours int, at time.Time) error {
	return s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		var endedAt *time.Time
		if err := tx.QueryRow(ctx, `SELECT ended_at FROM calls WHERE id = $1`, callID).
			Scan(&endedAt); err != nil {
			if errors.Is(err, pgx.ErrNoRows) {
				return ErrNotFound
			}
			return err
		}
		if endedAt != nil && at.Sub(*endedAt) > time.Duration(windowHours)*time.Hour {
			return ErrCorrectionWindowClosed
		}
		if _, err := tx.Exec(ctx,
			`INSERT INTO ptps (tenant_id, call_id, confidence, agent_confirmed,
			                   agent_amount_paise, agent_due_date, corrected_at)
			 SELECT c.tenant_id, c.id, 0, $2, $3, $4::date, $5 FROM calls c WHERE c.id = $1
			 ON CONFLICT (call_id) DO UPDATE
			   SET agent_confirmed = excluded.agent_confirmed,
			       agent_amount_paise = excluded.agent_amount_paise,
			       agent_due_date = excluded.agent_due_date,
			       corrected_at = excluded.corrected_at`,
			callID, c.PTPPresent, c.AmountPaise, c.DueDate, at); err != nil {
			return err
		}
		detail := map[string]any{"disposition": c.Disposition, "ptp_present": c.PTPPresent}
		return auditTx(ctx, tx, id, "call.confirm", "call", callID, detail)
	})
}

var ErrCorrectionWindowClosed = errors.New("store: the correction window has closed")

func nullText(s string) *string {
	if s == "" {
		return nil
	}
	return &s
}

func nullUUID(s string) *string { return nullText(s) }


// Team is the minimum a supervisor needs to pick a scope.
type Team struct {
	ID   string `json:"id"`
	Name string `json:"name"`
}

// ListTeams returns the teams visible to the caller.
//
// Team membership reaches the client only as a single team_id claim, so a supervisor
// responsible for more than one team has no other way to discover them. RLS scopes
// the rows to the tenant.
func (s *Store) ListTeams(ctx context.Context, id *auth.Identity) ([]Team, error) {
	out := []Team{}
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		rows, err := tx.Query(ctx, `SELECT id::text, name FROM teams ORDER BY name`)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var t Team
			if err := rows.Scan(&t.ID, &t.Name); err != nil {
				return err
			}
			out = append(out, t)
		}
		return rows.Err()
	})
	return out, err
}

// LiveCallEvent is one row of the supervisor floor view.
type LiveCallEvent struct {
	CallID        string    `json:"call_id"`
	UserUID       string    `json:"user_uid"`
	DisplayName   string    `json:"display_name"`
	State         string    `json:"state"`
	StartedAt     time.Time `json:"started_at"`
	ElapsedMS     int64     `json:"elapsed_ms"`
	SentimentFar  *float64  `json:"sentiment_far"`
	SentimentNear *float64  `json:"sentiment_near"`
	Alert         *string   `json:"alert"`
}

// LiveCalls returns the calls currently in flight for a team.
//
// `state` is the capturing device's last reported capture state, not the call row's
// ingest status. The contract types it as a CaptureState and that is also what a
// supervisor needs: "IN_CALL" and "WRAP" say what is happening on the floor right
// now, whereas "ingesting" only says the server is still receiving bytes.
//
// "In flight" means no ended_at and started within the last two hours. The window
// matters: a call whose client died mid-upload never gets an ended_at, and without
// it those ghosts accumulate on the floor view until a supervisor stops believing
// the screen.
func (s *Store) LiveCalls(ctx context.Context, id *auth.Identity, teamID string, now time.Time) ([]LiveCallEvent, error) {
	var out []LiveCallEvent
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		rows, err := tx.Query(ctx, `
SELECT c.id::text, c.user_uid, COALESCE(u.display_name, c.user_uid),
       COALESCE(d.last_capture_state, 'IN_CALL'), c.started_at
  FROM calls c
  LEFT JOIN users u ON u.firebase_uid = c.user_uid
  LEFT JOIN devices d ON d.id = c.device_id
 WHERE c.ended_at IS NULL
   AND c.started_at > $2
   AND ($1::uuid IS NULL OR c.team_id = $1)
 ORDER BY c.started_at`, nullUUID(teamID), now.Add(-2*time.Hour))
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var e LiveCallEvent
			if err := rows.Scan(&e.CallID, &e.UserUID, &e.DisplayName, &e.State,
				&e.StartedAt); err != nil {
				return err
			}
			e.ElapsedMS = now.Sub(e.StartedAt).Milliseconds()
			// Live sentiment arrives with the streaming ASR path in phase 5. Until
			// then the fields are null rather than zero: zero would render as
			// neutral on a sparkline and read as a measurement.
			out = append(out, e)
		}
		return rows.Err()
	})
	return out, err
}
