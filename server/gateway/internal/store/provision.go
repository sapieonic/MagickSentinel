package store

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"

	"github.com/magickvoice/sentinel/server/gateway/internal/auth"
)

// Provisioning: creating a customer, its teams, its people and its capture policy.
//
// All of it runs as sentinel_app inside AsSystem, under the same row-level security as
// every other query. There is no privileged path here, only the tenant context being set
// to the tenant that is being created or changed.

// invitePrefix marks a users row created before the person has ever signed in.
//
// The primary key is the identity provider's user id, which does not exist until the
// first sign-in, so an administrator can only name people by email. The placeholder is
// replaced by the real id on that first sign-in; see ResolveUser. A provider user id
// cannot collide with it, because those do not contain a colon.
const invitePrefix = "email:"

// InviteUID is the placeholder primary key for an email address.
func InviteUID(email string) string {
	return invitePrefix + strings.ToLower(strings.TrimSpace(email))
}

// ResolveUser returns the users row for a verified caller, claiming an outstanding
// invitation when there is one.
//
// verifiedEmail must be empty unless the identity provider asserts it verified the
// address: claiming on an unverified address would hand the invited role to whoever
// typed it first.
//
// It also keeps the address on the row, which is how AddUser finds the person again.
func (s *Store) ResolveUser(ctx context.Context, tenantID, uid, verifiedEmail string) (*User, error) {
	// A uid that looks like a placeholder must never match one.
	if strings.HasPrefix(uid, invitePrefix) {
		return nil, ErrNotFound
	}
	var u User
	err := s.AsSystem(ctx, tenantID, func(tx pgx.Tx) error {
		var known *string
		err := tx.QueryRow(ctx,
			`SELECT firebase_uid, tenant_id::text, role, team_id::text, display_name, status, sign_in_email
			   FROM users WHERE firebase_uid = $1`, uid).
			Scan(&u.FirebaseUID, &u.TenantID, &u.Role, &u.TeamID, &u.DisplayName, &u.Status, &known)
		if err == nil {
			// A suspended account does not take back an address it was made to give up.
			if verifiedEmail == "" || (known != nil && (*known == verifiedEmail || u.Status != "active")) {
				return nil
			}
			_, err = tx.Exec(ctx, `UPDATE users SET sign_in_email = $2 WHERE firebase_uid = $1`, uid, verifiedEmail)
			return err
		}
		if !errors.Is(err, pgx.ErrNoRows) {
			return err
		}
		if verifiedEmail == "" {
			return ErrNotFound
		}
		// One statement, so two first requests racing each other cannot both claim:
		// the loser matches no row and gets a 403 that its next request clears.
		// Suspended invitations are not claimed, so a withdrawn invite stays withdrawn.
		err = tx.QueryRow(ctx,
			`UPDATE users SET firebase_uid = $1, sign_in_email = $3
			  WHERE firebase_uid = $2 AND status = 'active'
			  RETURNING firebase_uid, tenant_id::text, role, team_id::text, display_name, status`,
			uid, InviteUID(verifiedEmail), verifiedEmail).
			Scan(&u.FirebaseUID, &u.TenantID, &u.Role, &u.TeamID, &u.DisplayName, &u.Status)
		if errors.Is(err, pgx.ErrNoRows) {
			return ErrNotFound
		}
		if err != nil {
			return err
		}
		return auditTx(ctx, tx, &auth.Identity{TenantID: tenantID, UserUID: uid},
			"user.claim_invite", "user", uid, nil)
	})
	if err != nil {
		return nil, err
	}
	return &u, nil
}

// cli is the actor recorded for changes made from the command line. The person is not
// known to us, only that they had the database credential.
func cli(tenantID string) *auth.Identity {
	return &auth.Identity{TenantID: tenantID, UserUID: "cli", Role: auth.RoleAdmin}
}

// NewTenant describes a customer to create.
type NewTenant struct {
	// ID is optional; one is generated when it is empty.
	ID          string
	Name        string
	IDPTenantID string
	Timezone    string
}

// CreateTenant creates a customer with rule set version 1 active.
//
// The rule set matters as much as the row. Migration 0004 seeds one only for tenants
// that existed when it ran, and a tenant without one has nothing to evaluate calls
// against.
func (s *Store) CreateTenant(ctx context.Context, t NewTenant) (string, error) {
	if t.ID == "" {
		t.ID = uuid.NewString()
	}
	if _, err := uuid.Parse(t.ID); err != nil {
		return "", fmt.Errorf("tenant id: %w", err)
	}
	if t.Timezone == "" {
		t.Timezone = "Asia/Kolkata"
	}
	id := cli(t.ID)
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		// The calling-hours rule is evaluated in this zone, so a typo would be a
		// wrong compliance finding on every call rather than an error anyone sees.
		var known bool
		if err := tx.QueryRow(ctx,
			`SELECT EXISTS (SELECT 1 FROM pg_timezone_names WHERE name = $1)`, t.Timezone,
		).Scan(&known); err != nil {
			return err
		}
		if !known {
			return fmt.Errorf("unknown time zone %q", t.Timezone)
		}
		if _, err := tx.Exec(ctx,
			`INSERT INTO tenants (id, name, idp_tenant_id, timezone) VALUES ($1, $2, $3, $4)`,
			t.ID, t.Name, t.IDPTenantID, t.Timezone); err != nil {
			return err
		}
		tag, err := tx.Exec(ctx,
			`INSERT INTO rule_sets (tenant_id, version, definition, active, created_by)
			 SELECT $1, 1, definition, true, 'system'
			   FROM default_rule_set ORDER BY version DESC LIMIT 1`, t.ID)
		if err != nil {
			return err
		}
		if tag.RowsAffected() == 0 {
			return errors.New("no default rule set in this database; are the migrations applied?")
		}
		return auditTx(ctx, tx, id, "tenant.create", "tenant", t.ID, nil)
	})
	return t.ID, err
}

// CreateTeam creates a team, or returns the existing one of that name.
func (s *Store) CreateTeam(ctx context.Context, tenantID, name string) (string, error) {
	var teamID string
	id := cli(tenantID)
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		if err := tx.QueryRow(ctx,
			`INSERT INTO teams (tenant_id, name) VALUES ($1, $2)
			 ON CONFLICT (tenant_id, name) DO UPDATE SET name = excluded.name
			 RETURNING id::text`, tenantID, name).Scan(&teamID); err != nil {
			return err
		}
		return auditTx(ctx, tx, id, "team.create", "team", teamID, nil)
	})
	return teamID, err
}

// NewUser is a person to add, or to change into this. All of it is set: an empty TeamName
// leaves them in no team.
type NewUser struct {
	// Exactly one of UID, the identity provider's id, and Email.
	UID, Email string

	Role, DisplayName, TeamName string

	// NewAccount says that Email belongs to an account that has never signed in, whoever
	// used it before.
	NewAccount bool
}

// AddedUser says what AddUser did. Whoever ran it has to be able to tell a changed person
// from a new row that nobody may ever sign in to.
type AddedUser struct {
	// UID is empty for an invitation, which has none yet.
	UID string
	// Changed is false when the row, or the invitation, was not there before.
	Changed bool
	// Suspended are the accounts that had the address before, after NewAccount.
	Suspended []string
}

// Why AddUser changed nothing. Each needs a decision by whoever is adding the person.
var (
	// ErrAddressUnknown: somebody here signed in before migration 0012, so their address
	// is not known, and they may be the one meant.
	ErrAddressUnknown = errors.New("store: somebody whose address is not known may be the person meant")
	// ErrAddressSuspended: letting the person back in and inviting the address's next
	// owner are different things, and the second must not take over the first's calls.
	ErrAddressSuspended = errors.New("store: the account with this address is suspended")
	// ErrAddressAmbiguous: more than one account signs in with this address.
	ErrAddressAmbiguous = errors.New("store: several accounts have this address")
	// ErrOtherTenant: users are keyed by the provider's id, or by the address while they
	// are invited, and that key is in use in another tenant.
	ErrOtherTenant = errors.New("store: in use in another tenant")
)

// AddUser creates a person or changes them. The change applies from their next request,
// whatever their token says; see the API's resolveUser.
//
// It never makes an invitation for somebody who has signed in already. Nobody would claim
// it, and their role would stay what it was.
func (s *Store) AddUser(ctx context.Context, tenantID string, n NewUser) (AddedUser, error) {
	var done AddedUser
	if (n.UID == "") == (n.Email == "") || strings.HasPrefix(n.UID, invitePrefix) {
		return done, errors.New("store: a user needs either a uid or an email address")
	}
	id := cli(tenantID)
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		var teamID *string
		if n.TeamName != "" {
			if err := tx.QueryRow(ctx, `SELECT id::text FROM teams WHERE name = $1`, n.TeamName).
				Scan(&teamID); err != nil {
				if errors.Is(err, pgx.ErrNoRows) {
					return fmt.Errorf("no team named %q in this tenant", n.TeamName)
				}
				return err
			}
		}
		key := n.UID
		if n.Email != "" {
			var err error
			if key, err = personByEmail(ctx, tx, id, n, &done); err != nil {
				return err
			}
		}
		if err := tx.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM users WHERE firebase_uid = $1)`, key).
			Scan(&done.Changed); err != nil {
			return err
		}
		if _, err := tx.Exec(ctx,
			`INSERT INTO users (firebase_uid, tenant_id, role, team_id, display_name)
			 VALUES ($1, $2, $3, $4, $5)
			 ON CONFLICT (firebase_uid) DO UPDATE
			   SET role = excluded.role, team_id = excluded.team_id,
			       display_name = excluded.display_name, status = 'active'`,
			key, tenantID, n.Role, teamID, n.DisplayName); err != nil {
			// Row-level security hides the other tenant's row until it is in the way.
			var pg *pgconn.PgError
			if errors.As(err, &pg) && pg.Code == "42501" {
				return ErrOtherTenant
			}
			return err
		}
		done.UID = auditableUID(key)
		return auditTx(ctx, tx, id, "user.provision", "user", done.UID, map[string]any{"role": n.Role})
	})
	return done, err
}

// personByEmail returns the key of the row that n.Email stands for: the account that signs
// in with it, or else the invitation, outstanding or yet to be made.
func personByEmail(ctx context.Context, tx pgx.Tx, id *auth.Identity, n NewUser, done *AddedUser) (string, error) {
	invite := InviteUID(n.Email)
	email := strings.TrimPrefix(invite, invitePrefix)
	// The invitation first, and locked. A first sign-in that is claiming it right now is
	// waited for, and the next statement then sees the account it became.
	if _, err := tx.Exec(ctx, `SELECT 1 FROM users WHERE firebase_uid = $1 FOR UPDATE`, invite); err != nil {
		return "", err
	}
	rows, err := tx.Query(ctx,
		`SELECT firebase_uid, status FROM users WHERE sign_in_email = $1 ORDER BY firebase_uid FOR UPDATE`, email)
	if err != nil {
		return "", err
	}
	var active, all []string
	var uid, status string
	if _, err := pgx.ForEachRow(rows, []any{&uid, &status}, func() error {
		all = append(all, uid)
		if status == "active" {
			active = append(active, uid)
		}
		return nil
	}); err != nil {
		return "", err
	}

	if n.NewAccount {
		for _, uid := range all {
			if _, err := tx.Exec(ctx,
				`UPDATE users SET status = 'suspended', sign_in_email = '' WHERE firebase_uid = $1`, uid); err != nil {
				return "", err
			}
			if err := auditTx(ctx, tx, id, "user.update", "user", uid,
				map[string]any{"status": "suspended"}); err != nil {
				return "", err
			}
		}
		done.Suspended = all
		return invite, nil
	}
	switch {
	case len(active) > 1:
		return "", ErrAddressAmbiguous
	case len(active) == 1:
		// An invitation beside the account is a change that was never applied. This
		// one replaces it, and left there it would admit another account.
		_, err := tx.Exec(ctx, `DELETE FROM users WHERE firebase_uid = $1`, invite)
		return active[0], err
	case len(all) > 0:
		return "", ErrAddressSuspended
	}
	var unknown bool
	if err := tx.QueryRow(ctx,
		`SELECT EXISTS (SELECT 1 FROM users WHERE sign_in_email IS NULL AND status = 'active'
		                   AND NOT starts_with(firebase_uid, $1))`, invitePrefix).Scan(&unknown); err != nil {
		return "", err
	}
	if unknown {
		return "", ErrAddressUnknown
	}
	return invite, nil
}

// auditableUID is a users key as the audit log may hold it: nothing for an invitation,
// whose key contains the address.
func auditableUID(key string) string {
	if strings.HasPrefix(key, invitePrefix) {
		return ""
	}
	return key
}

// Person is a users row as whoever runs the command line needs to see it.
type Person struct {
	// UID is empty for an invitation.
	UID string
	// Email is nil when nobody knows it.
	Email *string
	// State is active, suspended, invited, withdrawn (an invitation that was suspended)
	// or ignored (an invitation for somebody who has an account and will not claim it).
	State, Role, TeamName, DisplayName string
}

// People lists everybody in a tenant, with the addresses that the API does not give out.
func (s *Store) People(ctx context.Context, tenantID string) ([]Person, error) {
	var out []Person
	err := s.AsIdentity(ctx, cli(tenantID), func(tx pgx.Tx) error {
		rows, err := tx.Query(ctx,
			`SELECT CASE WHEN i.invited THEN '' ELSE u.firebase_uid END,
			        CASE WHEN i.invited THEN substr(u.firebase_uid, length($1) + 1)
			             ELSE NULLIF(u.sign_in_email, '') END,
			        CASE WHEN NOT i.invited THEN u.status
			             WHEN u.status <> 'active' THEN 'withdrawn'
			             WHEN EXISTS (SELECT 1 FROM users o
			                           WHERE o.sign_in_email = substr(u.firebase_uid, length($1) + 1)) THEN 'ignored'
			             ELSE 'invited' END,
			        u.role, COALESCE(t.name, ''), u.display_name
			   FROM users u
			   CROSS JOIN LATERAL (SELECT starts_with(u.firebase_uid, $1) AS invited) i
			   LEFT JOIN teams t ON t.id = u.team_id
			  ORDER BY u.display_name, u.firebase_uid`, invitePrefix)
		if err != nil {
			return err
		}
		out, err = pgx.CollectRows(rows, pgx.RowToStructByPos[Person])
		return err
	})
	return out, err
}

// policyColumns are the policy settings that live in their own columns. Writing one into
// the JSON document as well would leave two values for it, with the desktop obeying one
// and the server the other.
var policyColumns = map[string]string{
	"offline_grace_hours":        "offline_grace_hours",
	"idle_signout_minutes":       "idle_signout_minutes",
	"allow_agent_audio_playback": "allow_agent_audio_playback",
}

// policyDocument are the settings that live in tenants.policy. `retention` is refused by
// omission: how long borrower audio is kept is OPEN-6, not a capture setting. The second
// row is read by the pipeline (persistence.py), not by desktops.
var policyDocument = map[string]bool{
	"pinned_devices": true, "softphone": true, "vad": true,
	"language": true, "cdr_agent_map": true, "model_kill_switch": true,
}

// policyShape is every setting above as contracts/openapi.yaml declares it.
type policyShape struct {
	PinnedDevices *[]struct {
		ContainerID  string  `json:"container_id"`
		FriendlyName *string `json:"friendly_name"`
	} `json:"pinned_devices"`
	Softphone struct {
		ProcessNames         []string `json:"process_names"`
		Detection            string   `json:"detection"`
		ExcludedProcessNames []string `json:"excluded_process_names"`
		AccountRefSelector   *string  `json:"uia_account_ref_selector"`
	} `json:"softphone"`
	VAD struct {
		SpeechToConfirm *int64 `json:"speech_ms_to_confirm"`
		ArmedTimeout    *int64 `json:"armed_timeout_ms"`
		HangupSilence   *int64 `json:"hangup_silence_ms"`
		Wrap            *int64 `json:"wrap_ms"`
		Debounce        *int64 `json:"debounce_ms"`
	} `json:"vad"`
	OfflineGrace  *int64            `json:"offline_grace_hours"`
	IdleSignout   *int64            `json:"idle_signout_minutes"`
	AgentPlayback bool              `json:"allow_agent_audio_playback"`
	Language      string            `json:"language"`
	CDRAgentMap   map[string]string `json:"cdr_agent_map"`
	KillSwitch    bool              `json:"model_kill_switch"`
}

// checkPolicy refuses a patch that a desktop could not use. A desktop reads the policy as
// a whole, so one value it cannot parse leaves it without any of it, and a value it can
// parse but not live with (a call ended by no silence at all) stops the floor recording.
// Neither shows on the server.
func checkPolicy(patch map[string]json.RawMessage) error {
	for k, raw := range patch {
		if _, isColumn := policyColumns[k]; !isColumn && !policyDocument[k] {
			return fmt.Errorf("unknown policy setting %q", k)
		}
		if string(bytes.TrimSpace(raw)) == "null" {
			return fmt.Errorf("%s: null is not a value; give the setting itself", k)
		}
	}
	encoded, err := json.Marshal(patch)
	if err != nil {
		return err
	}
	var p policyShape
	dec := json.NewDecoder(bytes.NewReader(encoded))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&p); err != nil {
		return fmt.Errorf("policy: %w", err)
	}
	for _, r := range []struct {
		name     string
		value    *int64
		min, max int64
	}{
		{"vad.speech_ms_to_confirm", p.VAD.SpeechToConfirm, 0, 600_000},
		{"vad.armed_timeout_ms", p.VAD.ArmedTimeout, 0, 600_000},
		{"vad.hangup_silence_ms", p.VAD.HangupSilence, 1_000, 600_000},
		{"vad.wrap_ms", p.VAD.Wrap, 0, 600_000},
		{"vad.debounce_ms", p.VAD.Debounce, 0, 600_000},
		{"offline_grace_hours", p.OfflineGrace, 0, 720},
		{"idle_signout_minutes", p.IdleSignout, 0, 1440}, // 0 is "never",
	} {
		if r.value != nil && (*r.value < r.min || *r.value > r.max) {
			return fmt.Errorf("%s must be between %d and %d", r.name, r.min, r.max)
		}
	}
	switch p.Softphone.Detection {
	case "", "any_application":
	case "configured":
		if len(p.Softphone.ProcessNames) == 0 {
			return errors.New(`softphone.detection "configured" records only softphone.process_names, and there are none`)
		}
	default:
		return fmt.Errorf("unknown softphone.detection %q", p.Softphone.Detection)
	}
	return nil
}

// SetPolicy merges patch into the tenant's policy and bumps policy_version, which is what
// makes desktops fetch it: they compare the version in each heartbeat reply with the one
// they hold, so an edit without a bump reaches nobody until the next sign-in.
//
// Each top-level key replaces the previous value of that key.
func (s *Store) SetPolicy(ctx context.Context, tenantID string, patch map[string]json.RawMessage) (int64, error) {
	if err := checkPolicy(patch); err != nil {
		return 0, err
	}
	doc := map[string]json.RawMessage{}
	id := cli(tenantID)
	var version int64
	err := s.AsIdentity(ctx, id, func(tx pgx.Tx) error {
		keys := make([]string, 0, len(patch))
		for k, raw := range patch {
			keys = append(keys, k)
			col, isColumn := policyColumns[k]
			switch {
			case isColumn:
				// col comes from the map above, never from the input.
				if _, err := tx.Exec(ctx,
					`UPDATE tenants SET `+col+` = ($2::jsonb #>> '{}')::`+columnType(col)+` WHERE id = $1`,
					tenantID, string(raw)); err != nil {
					return fmt.Errorf("%s: %w", k, err)
				}
			default:
				doc[k] = raw
			}
		}
		encoded, err := json.Marshal(doc)
		if err != nil {
			return err
		}
		err = tx.QueryRow(ctx,
			`UPDATE tenants SET policy = policy || $2::jsonb, policy_version = policy_version + 1
			  WHERE id = $1 RETURNING policy_version`, tenantID, string(encoded)).Scan(&version)
		if errors.Is(err, pgx.ErrNoRows) {
			return ErrNotFound
		}
		if err != nil {
			return err
		}
		return auditTx(ctx, tx, id, "policy.update", "tenant", tenantID,
			map[string]any{"version": version, "settings": keys})
	})
	return version, err
}

func columnType(col string) string {
	if col == "allow_agent_audio_playback" {
		return "boolean"
	}
	return "int"
}

// StaleCallAfter is how long an unfinished call is left alone before it is processed with
// what arrived. Longer than the desktop's 72-hour spool, so that nothing is closed while
// its audio could still turn up.
const StaleCallAfter = "80 hours"

// FinalizeStaleCalls hands over calls whose call.end never came: the desktop was
// switched off mid-call and never came back, or was replaced. Without this the audio we
// do hold is never transcribed, and nothing anywhere says so.
//
// A call with no audio at all is marked discarded; there is nothing to assess.
func (s *Store) FinalizeStaleCalls(ctx context.Context, tenantID string) (finalized, discarded int64, err error) {
	err = s.AsSystem(ctx, tenantID, func(tx pgx.Tx) error {
		rows, err := tx.Query(ctx,
			`WITH stale AS (
			   SELECT c.id, c.started_at,
			          -- Bounded, or one corrupt timestamp stops this for the whole tenant.
			          (SELECT LEAST(86400000, GREATEST(0, max(LEAST(m.timestamp_ms, 86400000) + m.duration_ms)))
			             FROM media_segments m WHERE m.call_id = c.id HAVING count(*) > 0) AS captured_ms
			     FROM calls c
			    WHERE c.status = 'ingesting' AND c.ended_at IS NULL
			      AND c.created_at < now() - $1::interval
			      AND NOT EXISTS (SELECT 1 FROM media_segments m
			                       WHERE m.call_id = c.id AND m.received_at > now() - $1::interval)
			      FOR UPDATE OF c SKIP LOCKED
			 ), closed AS (
			   UPDATE calls c
			      SET ended_at = s.started_at + s.captured_ms * interval '1 millisecond',
			          duration_ms = s.captured_ms, end_reason = 'error',
			          status = 'transcribing', updated_at = now()
			     FROM stale s WHERE c.id = s.id AND s.captured_ms IS NOT NULL
			   RETURNING c.id, c.tenant_id, c.ended_at
			 )
			 INSERT INTO call_finalize_outbox (call_id, tenant_id, finalized_at)
			 SELECT id, tenant_id, ended_at FROM closed
			 ON CONFLICT (call_id) DO NOTHING
			 RETURNING call_id::text`, StaleCallAfter)
		if err != nil {
			return err
		}
		closed, err := pgx.CollectRows(rows, pgx.RowTo[string])
		if err != nil {
			return err
		}
		finalized = int64(len(closed))
		for _, id := range closed {
			if err := MarkWrongClockTx(ctx, tx, id); err != nil {
				return err
			}
		}
		tag, err := tx.Exec(ctx,
			`UPDATE calls c SET ended_at = c.started_at, duration_ms = 0, end_reason = 'error',
			        status = 'discarded', updated_at = now()
			  WHERE c.status = 'ingesting' AND c.ended_at IS NULL
			    AND c.created_at < now() - $1::interval
			    AND NOT EXISTS (SELECT 1 FROM media_segments m WHERE m.call_id = c.id)`,
			StaleCallAfter)
		discarded = tag.RowsAffected()
		return err
	})
	return finalized, discarded, err
}

// RequeueCalls hands every call the pipeline gave up on back to it, and returns how many.
//
// A call counts as given up on when it was published longer ago than olderThan and is
// still not complete. The outbox row is reset rather than a message published here, so
// that this goes out the same way, and as reliably, as the first time.
func (s *Store) RequeueCalls(ctx context.Context, tenantID string, olderThan time.Duration) (int64, error) {
	var n int64
	err := s.AsIdentity(ctx, cli(tenantID), func(tx pgx.Tx) error {
		tag, err := tx.Exec(ctx,
			`UPDATE call_finalize_outbox o
			    SET published_at = NULL, next_attempt_at = now(), attempt = 0, last_error = NULL
			   FROM calls c
			  WHERE c.id = o.call_id AND c.status IN ('transcribing', 'analyzing', 'failed')
			    AND o.published_at < now() - $1::float8 * interval '1 second'`,
			olderThan.Seconds())
		n = tag.RowsAffected()
		return err
	})
	return n, err
}
