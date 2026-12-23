package ingest

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"sync"
	"time"

	"github.com/jackc/pgx/v5"

	"github.com/magickvoice/sentinel/server/gateway/internal/blob"
	"github.com/magickvoice/sentinel/server/gateway/internal/store"
	"github.com/magickvoice/sentinel/server/gateway/internal/telemetry"
	"github.com/magickvoice/sentinel/server/gateway/internal/wire"
)

// DBSink is the production Sink: audio to object storage, metadata to Postgres.
type DBSink struct {
	Store  *store.Store
	Blob   blob.Store
	Tenant string
	Ctx    context.Context
	// Metrics may be nil; every recorder tolerates it.
	Metrics *telemetry.Metrics

	// startedAt remembers each open call's start instant so PutSegment can report
	// ingest lag — how far behind live the floor is — without a query per segment.
	// A connection carries at most Config.MaxCallsPerConn calls, so the map is
	// bounded by that rather than by the shift's call volume.
	//
	// Guarded by a mutex even though ingest is single-goroutine per connection: a
	// Sink is handed to a Session by a closure in main.go, and the next thing that
	// wants a segment count will reach for it from somewhere else. A contended-free
	// mutex costs nothing and removes the question.
	mu        sync.Mutex
	startedAt map[string]time.Time
}

var _ Sink = (*DBSink)(nil)

func (d *DBSink) ctx() context.Context {
	if d.Ctx != nil {
		return d.Ctx
	}
	return context.Background()
}

func (d *DBSink) rememberStart(callID string, startedAt time.Time) {
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.startedAt == nil {
		d.startedAt = map[string]time.Time{}
	}
	d.startedAt[callID] = startedAt
}

func (d *DBSink) startOf(callID string) (time.Time, bool) {
	d.mu.Lock()
	defer d.mu.Unlock()
	t, ok := d.startedAt[callID]
	return t, ok
}

func (d *DBSink) forgetStart(callID string) {
	d.mu.Lock()
	defer d.mu.Unlock()
	delete(d.startedAt, callID)
}

// EnsureCall creates the call row if it is new, and reports the durable ack
// watermarks so a reconnect resumes from the right place.
//
// The insert is ON CONFLICT DO NOTHING on a client-generated id, which is what makes
// the reconnect path idempotent without a second round trip to check first.
func (d *DBSink) EnsureCall(cs wire.CallStart, tenantID, deviceID string) (bool, map[uint8]uint32, error) {
	ctx := d.ctx()
	callUUID, err := callUUIDFromULID(cs.CallID)
	if err != nil {
		return false, nil, err
	}
	startedAt, err := time.Parse(time.RFC3339Nano, cs.StartedAt)
	if err != nil {
		return false, nil, fmt.Errorf("ingest: bad started_at %q: %w", cs.StartedAt, err)
	}

	continues, linkOK := continuesUUID(cs)
	if !linkOK {
		slog.Warn("ingest: continues_call_id is not usable; storing the call as a "+
			"continuation of an unknown record", "call_id", callUUID)
	}

	var existed bool
	acked := map[uint8]uint32{}
	err = d.Store.AsSystem(ctx, tenantID, func(tx pgx.Tx) error {
		tag, err := tx.Exec(ctx,
			`INSERT INTO calls (id, tenant_id, device_id, user_uid, team_id, started_at,
			                    direction, account_ref, dialer_call_id, capture_tier, status,
			                    continues_call_id)
			 SELECT $1, $2, $3, $4, u.team_id, $5, $6, $7, $8, $9, 'ingesting', $10
			   FROM users u WHERE u.firebase_uid = $4 AND u.tenant_id = $2
			 ON CONFLICT (id) DO NOTHING`,
			callUUID, tenantID, deviceID, cs.UserUID, startedAt,
			cs.Direction, cs.AccountRef, cs.DialerCallID, cs.Tier, continues)
		if err != nil {
			return err
		}
		existed = tag.RowsAffected() == 0
		if existed {
			// "Nothing inserted" has two other meanings besides a reconnect, and
			// answering either with `resume` makes the client stream a whole call
			// into foreign-key failures: the id is somebody else's, or this user has
			// no row in this tenant.
			var owner string
			err := tx.QueryRow(ctx, `SELECT user_uid FROM calls WHERE id = $1`, callUUID).Scan(&owner)
			switch {
			case errors.Is(err, pgx.ErrNoRows):
				return fmt.Errorf("ingest: call not created: user is not provisioned in this " +
					"tenant, or the call id is already in use")
			case err != nil:
				return err
			case owner != cs.UserUID:
				return ErrNotCallersCall
			}
		}
		if err := store.MarkWrongClockTx(ctx, tx, callUUID); err != nil {
			return err
		}

		rows, err := tx.Query(ctx,
			`SELECT channel, through_seq FROM ingest_watermarks WHERE call_id = $1`, callUUID)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var ch int16
			var seq int32
			if err := rows.Scan(&ch, &seq); err != nil {
				return err
			}
			acked[uint8(ch)] = uint32(seq)
		}
		return rows.Err()
	})
	if err != nil {
		return false, nil, err
	}
	if existed && len(acked) == 0 {
		// The row exists but nothing is acked yet: still a resume, so the client is
		// told to start from zero rather than being handed a fresh call.
		acked = map[uint8]uint32{}
	}
	d.rememberStart(cs.CallID, startedAt)
	return existed, acked, nil
}

// PutSegment writes the audio then the row. That order matters: a row pointing at an
// object that does not exist is a broken call, whereas an object with no row is
// garbage the retention sweep collects.
func (d *DBSink) PutSegment(callID string, r wire.MediaRecord) error {
	ctx := d.ctx()
	callUUID, err := callUUIDFromULID(callID)
	if err != nil {
		return err
	}
	now := time.Now().UTC()
	day := now.Format("2006-01-02")
	key := blob.SegmentKey(d.Tenant, day, callID, r.Channel, r.Seq)
	if err := d.Blob.Put(ctx, key, r.Payload); err != nil {
		return fmt.Errorf("ingest: store segment audio: %w", err)
	}
	if err := d.Store.AsSystem(ctx, d.Tenant, func(tx pgx.Tx) error {
		_, err := tx.Exec(ctx,
			`INSERT INTO media_segments
			   (tenant_id, call_id, channel, seq, s3_key, bytes, duration_ms,
			    timestamp_ms, foreign_audio, silence_inserted)
			 VALUES ($1, $2, $3, $4, $5, $6, 1000, $7, $8, $9)
			 ON CONFLICT (call_id, channel, seq) DO NOTHING`,
			d.Tenant, callUUID, int16(r.Channel), int32(r.Seq), key, len(r.Payload),
			int64(r.TimestampMS), r.Flags.Foreign, r.Flags.SilenceInserted)
		return err
	}); err != nil {
		return err
	}

	// Recorded after the write, so the counter only ever counts audio that is
	// durable in both places. Counting on arrival would make a dead object store
	// look like a healthy floor, which is precisely the failure /readyz and these
	// metrics exist to surface.
	d.Metrics.IngestSegment(ctx, d.Tenant, r.Channel, len(r.Payload))
	if startedAt, ok := d.startOf(callID); ok {
		// Ingest lag: how old this audio was by the time it was stored. Derived
		// from the call's start instant plus the frame's call-relative timestamp,
		// which is the only pair available without a query per segment.
		//
		// It is an approximation and the error is worth naming: a desktop whose
		// clock is off shifts every one of its lag samples by that offset, and
		// collections desktops are not reliably time-synced (the same reason
		// auth.Verifier carries a leeway). What the number is actually good for is
		// the large signal — a floor draining a spool backlog after an outage
		// reports lag in hours, and clock skew does not reach hours. The
		// recorder clamps negatives, which is what skew in the other direction
		// looks like.
		captured := startedAt.Add(time.Duration(r.TimestampMS) * time.Millisecond)
		d.Metrics.IngestLag(ctx, d.Tenant, now.Sub(captured))
	}
	return nil
}

func (d *DBSink) SetWatermark(callID string, channel uint8, throughSeq uint32) error {
	ctx := d.ctx()
	callUUID, err := callUUIDFromULID(callID)
	if err != nil {
		return err
	}
	return d.Store.AsSystem(ctx, d.Tenant, func(tx pgx.Tx) error {
		_, err := tx.Exec(ctx,
			`INSERT INTO ingest_watermarks (call_id, channel, through_seq, updated_at)
			 VALUES ($1, $2, $3, now())
			 ON CONFLICT (call_id, channel)
			 DO UPDATE SET through_seq = GREATEST(ingest_watermarks.through_seq, excluded.through_seq),
			               updated_at = now()`,
			callUUID, int16(channel), int32(throughSeq))
		return err
	})
}

// FinishCall records call.end and, in the same transaction, queues the finalize
// message that hands the call to the pipeline.
//
// The two writes are one commit, and that is the whole design. Publishing to NATS
// here instead — after the transaction, in this function or in the caller — leaves a
// window in which the call is finalized in Postgres and the publish fails: broker
// restarting, network partition, this pod evicted between the two statements. The
// call then has audio in object storage, a row saying `transcribing`, minutes the
// customer is billed for, and nothing that will ever transcribe it. No error is
// raised, the request succeeded, and the call is simply absent from the compliance
// queue — indistinguishable from the thousands of calls that legitimately carry no
// findings. In a product sold on "100% of calls monitored", that is invisible data
// loss in the exact dimension the customer is buying.
//
// So the intent to publish is committed with the finalize, and
// internal/outbox drains it with retries. The argument in full, including why a
// retry loop around the publish is not equivalent, is in
// db/migrations/0007_finalize_outbox.up.sql.
//
// An incomplete call is queued too, with its first publish deferred by FinalizeHold, so
// that a hole nobody ever fills delays the call rather than stranding it. A later
// complete call.end brings that publish forward.
func (d *DBSink) FinishCall(ce wire.CallEnd, complete bool) error {
	ctx := d.ctx()
	callUUID, err := callUUIDFromULID(ce.CallID)
	if err != nil {
		return err
	}
	endedAt, err := time.Parse(time.RFC3339Nano, ce.EndedAt)
	if err != nil {
		return fmt.Errorf("ingest: bad ended_at %q: %w", ce.EndedAt, err)
	}
	var finalized bool
	if err := d.Store.AsSystem(ctx, d.Tenant, func(tx pgx.Tx) error {
		if err := store.MarkWrongClockTx(ctx, tx, callUUID); err != nil {
			return err
		}
		// The end normally tells how long the call was. It cannot when it is before the
		// start, a day after it, or still to come; then the audio tells.
		var stored time.Time
		err := tx.QueryRow(ctx,
			`WITH call AS (
			   SELECT c.id, c.started_at,
			          $2 < c.started_at OR $2 > c.started_at + interval '1 day'
			            OR $2 > now() + interval '2 minutes' AS impossible,
			          LEAST(86400000, GREATEST(0, (SELECT max(LEAST(m.timestamp_ms, 86400000) + m.duration_ms)
			                                         FROM media_segments m WHERE m.call_id = c.id))) AS heard_ms
			     FROM calls c WHERE c.id = $1
			 ), ended AS (
			   SELECT id, started_at, impossible, CASE WHEN impossible
			            THEN started_at + heard_ms * interval '1 millisecond' ELSE $2 END AS at
			     FROM call
			 )
			 UPDATE calls c
			    SET ended_at = e.at, end_reason = $3,
			        duration_ms = (EXTRACT(epoch FROM (e.at - e.started_at)) * 1000)::int,
			        clock_fault = CASE WHEN e.impossible THEN COALESCE(c.clock_fault, 'inconsistent')
			                           ELSE c.clock_fault END,
			        status = 'transcribing', updated_at = now()
			   FROM ended e
			  WHERE c.id = e.id AND c.ended_at IS NULL
			  RETURNING c.ended_at`,
			callUUID, endedAt, ce.Reason).Scan(&stored)
		// The `ended_at IS NULL` guard is what makes call.end idempotent, and the
		// enqueue rides on the same guard rather than repeating it: a replayed
		// call.end after a reconnect affects no row here and must not hand the
		// call to the pipeline a second time. (The outbox's primary key would
		// absorb it anyway; conditioning on the guard means the second attempt
		// does not even reach the table, so a call whose finalize has already been
		// published and pruned cannot be re-queued.)
		if errors.Is(err, pgx.ErrNoRows) {
			if complete {
				return store.ReleaseCallFinalizeTx(ctx, tx, callUUID)
			}
			return nil
		}
		if err != nil {
			return err
		}
		finalized = true
		var hold time.Duration
		if !complete {
			hold = FinalizeHold
		}
		// The end as stored, which is not the desktop's when that was impossible: the
		// message and the row have to name the same instant.
		return store.EnqueueCallFinalizeTx(ctx, tx, d.Tenant, callUUID, stored, hold)
	}); err != nil {
		return err
	}
	if finalized {
		d.Metrics.CallFinalized(ctx, d.Tenant)
	}
	d.forgetStart(ce.CallID)
	return nil
}

// unknownPredecessor is what continues_call_id holds when the client says a record is a
// continuation but does not name one we can use. See migration 0009.
const unknownPredecessor = "00000000-0000-0000-0000-000000000000"

// continuesUUID converts the call.start link. It never fails: a link is a hint about how
// to assess the audio, and refusing the audio over a bad hint would be a far worse
// outcome. ok is false when the link was present but unusable.
func continuesUUID(cs wire.CallStart) (link *string, ok bool) {
	if cs.ContinuesCallID == nil || *cs.ContinuesCallID == "" {
		return nil, true
	}
	unknown := unknownPredecessor
	id, err := callUUIDFromULID(*cs.ContinuesCallID)
	if err != nil {
		return &unknown, false
	}
	if self, err := callUUIDFromULID(cs.CallID); err != nil || id == self {
		return &unknown, false
	}
	return &id, true
}

var errBadCallID = errors.New("ingest: call id is not a ULID")

// callUUIDFromULID reinterprets the 128-bit ULID as a UUID, which is how the client's
// identifier lands in a uuid column without losing information or needing a mapping
// table.
func callUUIDFromULID(s string) (string, error) {
	b, err := parseULID(s)
	if err != nil {
		return "", fmt.Errorf("%w: %q", errBadCallID, s)
	}
	return fmt.Sprintf("%x-%x-%x-%x-%x", b[0:4], b[4:6], b[6:8], b[8:10], b[10:16]), nil
}
