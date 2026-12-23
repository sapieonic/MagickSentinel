package store

import (
	"context"
	"sort"
	"time"

	"github.com/jackc/pgx/v5"

	"github.com/magickvoice/sentinel/server/gateway/internal/auth"
)

// AgentStats is the agent self-view and the unit a scorecard is built from.
type AgentStats struct {
	UserUID           string   `json:"user_uid"`
	DisplayName       string   `json:"display_name"`
	From              string   `json:"from"`
	To                string   `json:"to"`
	Calls             int      `json:"calls"`
	CoveragePct       *float64 `json:"coverage_pct"`
	PTPRate           float64  `json:"ptp_rate"`
	PTPAmountPaise    int64    `json:"ptp_amount_paise"`
	AvgSentimentDelta *float64 `json:"avg_sentiment_delta"`
	TalkRatio         *float64 `json:"talk_ratio"`
	FlagsPer1000      float64  `json:"flags_per_1000"`
}

// Everything here is per conversation, not per record. A conversation the desktop split on
// silence is several rows, and counting rows would show an agent whose borrowers pause a
// lot as making more calls with a worse promise rate. `root` is the first record of the
// conversation within the period; a continuation whose earlier part is missing or
// outside the period stands for itself.
//
//   - A promise repeated in a later part is one promise, so the latest amount in the
//     conversation is the one that counts. Summing every part would report money twice.
//   - A rule broken in two parts is one flag, and two rules broken are two.
//   - Talk ratio is a share of the conversation, so its parts weigh by their length: a
//     tail of ten seconds must not count as much as the ten minutes before it.
//   - Sentiment runs from the opening of the first part to the close of the last. Adding
//     or averaging the parts' own deltas would leave out what changed between them.
const statsQuery = `
WITH RECURSIVE scope AS (
  SELECT c.id, c.user_uid, c.continues_call_id, c.started_at, c.duration_ms
    FROM calls c
   WHERE c.started_at >= $2 AND c.started_at < $3
     AND ($1::text IS NULL OR c.user_uid = $1)
),
chain AS (
  SELECT s.id, s.id AS root, 0 AS depth
    FROM scope s
   WHERE NOT EXISTS (SELECT 1 FROM scope p
                      WHERE p.id = s.continues_call_id AND p.user_uid = s.user_uid)
  UNION ALL
  SELECT s.id, c.root, c.depth + 1
    FROM scope s
    JOIN chain c ON s.continues_call_id = c.id
    JOIN scope p ON p.id = c.id AND p.user_uid = s.user_uid
   WHERE c.depth < 1000
),
conv AS (
  SELECT s.id, s.user_uid, s.started_at, COALESCE(c.root, s.id) AS root,
         COALESCE(c.depth, 0) AS part, GREATEST(COALESCE(s.duration_ms, 0), 1)::float8 AS ms
    FROM scope s LEFT JOIN chain c ON c.id = s.id
),
promised AS (
  SELECT DISTINCT ON (v.root) v.user_uid, v.root,
         COALESCE(p.agent_amount_paise, p.amount_paise) AS paise
    FROM conv v JOIN ptps p ON p.call_id = v.id
   WHERE COALESCE(p.agent_amount_paise, p.amount_paise) IS NOT NULL
   ORDER BY v.root, v.started_at DESC
),
flagged AS (
  SELECT v.user_uid, count(DISTINCT (v.root, f.rule_id)) AS n
    FROM conv v JOIN flags f ON f.call_id = v.id
   WHERE f.established
   GROUP BY v.user_uid
),
whole AS (
  SELECT v.user_uid, v.root,
         bool_or(a.disposition = 'ptp') AS ptp,
         sum(a.talk_ratio * v.ms) / sum(v.ms) FILTER (WHERE a.talk_ratio IS NOT NULL) AS talk_ratio,
         CASE WHEN count(a.call_id) < 2 THEN max((a.sentiment->>'delta')::float8)
              ELSE (array_agg((a.sentiment->>'far_close')::float8 ORDER BY v.part DESC, v.started_at DESC)
                      FILTER (WHERE a.sentiment->>'far_close' IS NOT NULL))[1]
                 - (array_agg((a.sentiment->>'far_open')::float8 ORDER BY v.part, v.started_at)
                      FILTER (WHERE a.sentiment->>'far_open' IS NOT NULL))[1]
         END AS sentiment_delta
    FROM conv v LEFT JOIN analyses a ON a.call_id = v.id
   GROUP BY v.user_uid, v.root
),
-- Joined per agent and not per conversation: the planner cannot tell how many rows come out
-- of the recursion, and picks a nested loop over every pair of conversations.
agg AS (
  SELECT w.user_uid, w.calls, w.ptp_calls, w.sentiment_delta, w.talk_ratio,
         COALESCE(pr.paise, 0)::bigint AS ptp_paise, COALESCE(fl.n, 0) AS flag_count
    FROM (SELECT user_uid, count(*) AS calls, count(*) FILTER (WHERE ptp) AS ptp_calls,
                 avg(sentiment_delta) AS sentiment_delta, avg(talk_ratio) AS talk_ratio
            FROM whole GROUP BY user_uid) w
    LEFT JOIN (SELECT user_uid, sum(paise) AS paise FROM promised GROUP BY user_uid) pr
           ON pr.user_uid = w.user_uid
    LEFT JOIN flagged fl ON fl.user_uid = w.user_uid
)
SELECT agg.user_uid, COALESCE(u.display_name, agg.user_uid), agg.calls, agg.ptp_calls,
       agg.ptp_paise, agg.sentiment_delta, agg.talk_ratio, agg.flag_count,
       (SELECT CASE WHEN sum(cd.dialer_calls) > 0
                    THEN 1.0 * sum(cd.captured_calls) / sum(cd.dialer_calls) END
          FROM coverage_daily cd
         WHERE cd.user_uid = agg.user_uid
           AND cd.date >= $2::date AND cd.date < $3::date)
  FROM agg LEFT JOIN users u ON u.firebase_uid = agg.user_uid
`

func (s *Store) agentStats(ctx context.Context, tx pgx.Tx, userUID string, from, to time.Time) ([]AgentStats, error) {
	rows, err := tx.Query(ctx, statsQuery, nullText(userUID), from, to)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	out := []AgentStats{}
	for rows.Next() {
		var a AgentStats
		var ptpCalls, flagCount int
		if err := rows.Scan(&a.UserUID, &a.DisplayName, &a.Calls, &ptpCalls,
			&a.PTPAmountPaise, &a.AvgSentimentDelta, &a.TalkRatio, &flagCount, &a.CoveragePct); err != nil {
			return nil, err
		}
		if a.Calls > 0 {
			a.PTPRate = float64(ptpCalls) / float64(a.Calls)
			a.FlagsPer1000 = 1000 * float64(flagCount) / float64(a.Calls)
		}
		a.From, a.To = from.Format("2006-01-02"), to.Format("2006-01-02")
		out = append(out, a)
	}
	return out, rows.Err()
}

// PeerMedian is the team median an agent is compared against.
//
// It has to be computed outside the caller's row-level security context, because an
// agent can only see their own rows and a median of one is themselves. The values
// returned are aggregates over the agent's own team — no per-agent numbers, no names,
// and nothing that identifies a colleague. Comparison against the median is the
// point; a leaderboard on a collections floor produces gaming, not improvement, so
// there is no endpoint that returns the ranked list to an agent.
func (s *Store) PeerMedian(ctx context.Context, tenantID, userUID string, from, to time.Time) (AgentStats, error) {
	agents := []AgentStats{}
	err := s.AsSystem(ctx, tenantID, func(tx pgx.Tx) error {
		var teamID *string
		if err := tx.QueryRow(ctx,
			`SELECT team_id::text FROM users WHERE firebase_uid = $1`, userUID).Scan(&teamID); err != nil {
			return err
		}
		if teamID == nil {
			// No team, no peers. Returning the tenant-wide median instead would
			// compare an unassigned agent against a population they are not part of.
			return nil
		}
		rows, err := tx.Query(ctx, statsQuery+`
 WHERE agg.user_uid IN (SELECT firebase_uid FROM users WHERE team_id = $4::uuid)`,
			nil, from, to, *teamID)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var a AgentStats
			var ptpCalls, flagCount int
			if err := rows.Scan(&a.UserUID, &a.DisplayName, &a.Calls, &ptpCalls,
				&a.PTPAmountPaise, &a.AvgSentimentDelta, &a.TalkRatio, &flagCount,
				&a.CoveragePct); err != nil {
				return err
			}
			if a.Calls > 0 {
				a.PTPRate = float64(ptpCalls) / float64(a.Calls)
				a.FlagsPer1000 = 1000 * float64(flagCount) / float64(a.Calls)
			}
			agents = append(agents, a)
		}
		return rows.Err()
	})
	if err != nil {
		return AgentStats{}, err
	}
	return medianOf(agents, from, to), nil
}

// AgentStats returns one agent's numbers. RLS keeps an agent to their own row.
func (s *Store) AgentStats(ctx context.Context, id *auth.Identity, userUID string, from, to time.Time) (AgentStats, error) {
	out := AgentStats{
		UserUID: userUID,
		From:    from.Format("2006-01-02"),
		To:      to.Format("2006-01-02"),
	}
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		rows, err := s.agentStats(ctx, tx, userUID, from, to)
		if err != nil {
			return err
		}
		if len(rows) > 0 {
			out = rows[0]
		}
		return nil
	})
	return out, err
}

// TeamScorecards returns each agent's numbers plus the team median.
//
// The median, not a rank. Leaderboards on a collections floor produce gaming, not
// improvement, so the API does not offer an ordering that invites one.
func (s *Store) TeamScorecards(ctx context.Context, id *auth.Identity, teamID string, from, to time.Time) (AgentStats, []AgentStats, error) {
	var agents []AgentStats
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		var err error
		agents, err = s.agentStats(ctx, tx, "", from, to)
		return err
	})
	if err != nil {
		return AgentStats{}, nil, err
	}
	if agents == nil {
		agents = []AgentStats{}
	}
	// Sort by name so the response order carries no ranking signal.
	sort.Slice(agents, func(i, j int) bool { return agents[i].DisplayName < agents[j].DisplayName })
	return medianOf(agents, from, to), agents, nil
}

func medianOf(agents []AgentStats, from, to time.Time) AgentStats {
	m := AgentStats{
		UserUID:     "median",
		DisplayName: "Team median",
		From:        from.Format("2006-01-02"),
		To:          to.Format("2006-01-02"),
	}
	if len(agents) == 0 {
		return m
	}
	m.Calls = int(medianFloat(collect(agents, func(a AgentStats) (float64, bool) {
		return float64(a.Calls), true
	})))
	m.PTPRate = medianFloat(collect(agents, func(a AgentStats) (float64, bool) {
		return a.PTPRate, a.Calls > 0
	}))
	m.FlagsPer1000 = medianFloat(collect(agents, func(a AgentStats) (float64, bool) {
		return a.FlagsPer1000, a.Calls > 0
	}))
	m.PTPAmountPaise = int64(medianFloat(collect(agents, func(a AgentStats) (float64, bool) {
		return float64(a.PTPAmountPaise), true
	})))
	if v := collect(agents, func(a AgentStats) (float64, bool) {
		if a.AvgSentimentDelta == nil {
			return 0, false
		}
		return *a.AvgSentimentDelta, true
	}); len(v) > 0 {
		d := medianFloat(v)
		m.AvgSentimentDelta = &d
	}
	if v := collect(agents, func(a AgentStats) (float64, bool) {
		if a.TalkRatio == nil {
			return 0, false
		}
		return *a.TalkRatio, true
	}); len(v) > 0 {
		d := medianFloat(v)
		m.TalkRatio = &d
	}
	if v := collect(agents, func(a AgentStats) (float64, bool) {
		if a.CoveragePct == nil {
			return 0, false
		}
		return *a.CoveragePct, true
	}); len(v) > 0 {
		d := medianFloat(v)
		m.CoveragePct = &d
	}
	return m
}

func collect(agents []AgentStats, f func(AgentStats) (float64, bool)) []float64 {
	var out []float64
	for _, a := range agents {
		if v, ok := f(a); ok {
			out = append(out, v)
		}
	}
	return out
}

func medianFloat(v []float64) float64 {
	if len(v) == 0 {
		return 0
	}
	sort.Float64s(v)
	mid := len(v) / 2
	if len(v)%2 == 1 {
		return v[mid]
	}
	return (v[mid-1] + v[mid]) / 2
}
