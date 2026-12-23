package ingest

import (
	"context"
	"errors"
	"strings"
	"testing"
	"time"

	"github.com/oklog/ulid/v2"

	"github.com/magickvoice/sentinel/server/gateway/internal/blob"
	"github.com/magickvoice/sentinel/server/gateway/internal/store"
	"github.com/magickvoice/sentinel/server/gateway/internal/testdb"
	"github.com/magickvoice/sentinel/server/gateway/internal/wire"
)

// The production sink against a real, migrated Postgres. Skipped without one; run through
// db/test/gateway_it.sh.

const (
	sinkTenant = "11111111-1111-1111-1111-111111111111"
	sinkRival  = "22222222-2222-2222-2222-222222222222"
	sinkDevice = "dddddddd-0000-0000-0000-000000000001"
)

type sinkFixture struct {
	*testing.T
	db   *testdb.Pools
	sink *DBSink
}

func newSinkFixture(t *testing.T) *sinkFixture {
	db := testdb.Open(t, "ingest")
	f := &sinkFixture{T: t, db: db, sink: &DBSink{
		Store: store.New(db.App), Blob: blob.Dir{Root: t.TempDir()}, Tenant: sinkTenant,
	}}
	f.exec(`TRUNCATE tenants, calls RESTART IDENTITY CASCADE`)
	f.exec(`INSERT INTO tenants (id, name, idp_tenant_id) VALUES ($1,'Acme','acme'), ($2,'Rival','rival')`,
		sinkTenant, sinkRival)
	f.exec(`INSERT INTO users (firebase_uid, tenant_id, role, display_name) VALUES
	        ('agent-a',$1,'agent','A'), ('agent-b',$1,'agent','B'), ('rival-a',$2,'agent','R')`,
		sinkTenant, sinkRival)
	f.exec(`INSERT INTO devices (id, tenant_id, machine_guid, hw_fingerprint, cert_fingerprint,
	                             os_build, capture_tier, agent_version)
	        VALUES ($1,$2,'mg','hw','cf','10.0.22631','A','1.0.0')`, sinkDevice, sinkTenant)
	return f
}

func (f *sinkFixture) exec(sql string, args ...any) {
	f.Helper()
	if _, err := f.db.Admin.Exec(context.Background(), sql, args...); err != nil {
		f.Fatalf("%v\n%s", err, sql)
	}
}

func (f *sinkFixture) scalar(sql string, args ...any) string {
	f.Helper()
	var out *string
	if err := f.db.Admin.QueryRow(context.Background(), sql, args...).Scan(&out); err != nil {
		f.Fatalf("%v\n%s", err, sql)
	}
	if out == nil {
		return "<null>"
	}
	return *out
}

func (f *sinkFixture) start(user string, continues *string) (string, string) {
	id := ulid.Make().String()
	asUUID, _ := callUUIDFromULID(id)
	cs := callStart()
	cs.CallID, cs.UserUID, cs.DeviceID, cs.ContinuesCallID = id, user, sinkDevice, continues
	if _, _, err := f.sink.EnsureCall(cs, sinkTenant, sinkDevice); err != nil {
		f.Fatalf("EnsureCall: %v", err)
	}
	return id, asUUID
}

func TestACorruptTimestampDoesNotStopACallFromFinishing(t *testing.T) {
	for _, at := range []uint64{1 << 62, 1<<63 - 1, 1<<64 - 1} {
		f := newSinkFixture(t)
		id, asUUID := f.start("agent-a", nil)
		rec := media(wire.ChannelNear, 0)
		rec.CallID, rec.TimestampMS = ulid.MustParse(id), at
		if err := f.sink.PutSegment(id, rec); err != nil {
			t.Fatal(err)
		}
		for _, end := range []string{"2026-09-01T10:00:01Z", "2020-01-01T00:00:00Z"} {
			f.exec(`UPDATE calls SET ended_at = NULL`)
			if err := f.sink.FinishCall(wire.CallEnd{CallID: id, EndedAt: end, Reason: "hangup"}, true); err != nil {
				t.Errorf("timestamp %d, end %s: %v", at, end, err)
			}
		}
		if got := f.scalar(`SELECT status FROM calls WHERE id = $1`, asUUID); got != "transcribing" {
			t.Errorf("status %s", got)
		}
	}
}

func TestAContinuationIsStoredEvenWhenItsPredecessorIsNot(t *testing.T) {
	f := newSinkFixture(t)
	missing := ulid.Make().String()
	missingUUID, _ := callUUIDFromULID(missing)
	garbage := "not-a-ulid"

	_, plain := f.start("agent-a", nil)
	_, linked := f.start("agent-a", &missing)
	_, unusable := f.start("agent-a", &garbage)
	for id, want := range map[string]string{
		plain: "<null>", linked: missingUUID, unusable: unknownPredecessor,
	} {
		if got := f.scalar(`SELECT continues_call_id::text FROM calls WHERE id = $1`, id); got != want {
			t.Errorf("continues_call_id = %s, want %s", got, want)
		}
	}
}

func TestEnsureCallDoesNotMistakeAMissingRowForAReconnect(t *testing.T) {
	f := newSinkFixture(t)

	// No users row in this tenant: nothing is inserted, and answering `resume` would
	// have the client stream a whole call into foreign-key failures.
	cs := callStart()
	cs.UserUID, cs.DeviceID = "rival-a", sinkDevice
	if existed, _, err := f.sink.EnsureCall(cs, sinkTenant, sinkDevice); err == nil {
		t.Fatalf("an unprovisioned user was given a call (existed=%v)", existed)
	}

	id, _ := f.start("agent-a", nil)
	cs.CallID, cs.UserUID = id, "agent-b"
	if _, _, err := f.sink.EnsureCall(cs, sinkTenant, sinkDevice); !errors.Is(err, ErrNotCallersCall) {
		t.Fatalf("agent-b reopened agent-a's call: %v", err)
	}
	cs.UserUID = "agent-a"
	if existed, _, err := f.sink.EnsureCall(cs, sinkTenant, sinkDevice); err != nil || !existed {
		t.Fatalf("a real reconnect: existed=%v err=%v", existed, err)
	}
}

func TestAnIncompleteCallIsHeldAndThenReleased(t *testing.T) {
	f := newSinkFixture(t)
	id, asUUID := f.start("agent-a", nil)
	end := wire.CallEnd{CallID: id, EndedAt: t0.Add(time.Minute).Format(time.RFC3339Nano), Reason: "silence"}
	due := func() string {
		return f.scalar(`SELECT (next_attempt_at <= now())::text FROM call_finalize_outbox WHERE call_id = $1`, asUUID)
	}

	if err := f.sink.FinishCall(end, false); err != nil {
		t.Fatal(err)
	}
	if got := due(); got != "false" {
		t.Fatal("a call with missing audio was handed to the pipeline immediately")
	}
	// Bounded: the hold is a delay, never a condition.
	if got := f.scalar(`SELECT (next_attempt_at <= now() + interval '5 minutes')::text
	                      FROM call_finalize_outbox WHERE call_id = $1`, asUUID); got != "true" {
		t.Fatal("the hold is longer than the contract's five minutes")
	}
	if err := f.sink.FinishCall(end, true); err != nil {
		t.Fatal(err)
	}
	if got := due(); got != "true" {
		t.Fatal("completing the audio did not release the call")
	}
	if got := f.scalar(`SELECT end_reason FROM calls WHERE id = $1`, asUUID); got != "silence" {
		t.Fatalf("end_reason = %q", got)
	}
}

func TestAudioThatArrivesAfterTheHandOffIsAssessedToo(t *testing.T) {
	f := newSinkFixture(t)
	id, asUUID := f.start("agent-a", nil)
	end := wire.CallEnd{CallID: id, Reason: "hangup", EndedAt: "2026-09-01T10:01:00Z"}
	if err := f.sink.FinishCall(end, false); err != nil {
		t.Fatal(err)
	}
	// The hold ran out ten minutes ago and the pipeline has the call.
	f.exec(`UPDATE call_finalize_outbox SET published_at = now() - interval '10 minutes', attempt = 1`)
	queued := func() string {
		return f.scalar(`SELECT (published_at IS NULL AND next_attempt_at <= now())::text
		                   FROM call_finalize_outbox WHERE call_id = $1`, asUUID)
	}
	// A replay that brings nothing new costs nothing.
	if err := f.sink.FinishCall(end, true); err != nil {
		t.Fatal(err)
	}
	if queued() != "false" {
		t.Fatal("a replayed call.end sent the call through the pipeline again")
	}
	rec := media(wire.ChannelNear, 7)
	rec.CallID = ulid.MustParse(id)
	if err := f.sink.PutSegment(id, rec); err != nil {
		t.Fatal(err)
	}
	if err := f.sink.FinishCall(end, true); err != nil {
		t.Fatal(err)
	}
	if queued() != "true" {
		t.Fatal("the late audio was stored and will never be transcribed")
	}
}

func TestCallsADesktopNeverFinishedAreClosedOnlyOnceTheirAudioCannotArrive(t *testing.T) {
	f := newSinkFixture(t)
	abandoned, abandonedUUID := f.start("agent-a", nil)
	recent, recentUUID := f.start("agent-a", nil)
	_, emptyUUID := f.start("agent-a", nil)
	for _, id := range []string{abandoned, recent} {
		rec := media(wire.ChannelNear, 4)
		rec.CallID = ulid.MustParse(id)
		if err := f.sink.PutSegment(id, rec); err != nil {
			t.Fatal(err)
		}
	}
	f.exec(`UPDATE calls SET created_at = now() - interval '5 days'`)
	// Still draining its spool: old call, fresh audio.
	f.exec(`UPDATE media_segments SET received_at = now() - interval '5 days' WHERE call_id = $1`, abandonedUUID)

	finalized, discarded, err := f.sink.Store.FinalizeStaleCalls(context.Background(), sinkTenant)
	if err != nil || finalized != 1 || discarded != 1 {
		t.Fatalf("finalized=%d discarded=%d err=%v", finalized, discarded, err)
	}
	for id, want := range map[string]string{
		abandonedUUID: "transcribing/5000/queued", recentUUID: "ingesting/<null>/", emptyUUID: "discarded/0/",
	} {
		got := f.scalar(`SELECT c.status || '/' || COALESCE(c.duration_ms::text,'<null>') || '/' ||
		                        CASE WHEN o.call_id IS NULL THEN '' ELSE 'queued' END
		                   FROM calls c LEFT JOIN call_finalize_outbox o ON o.call_id = c.id
		                  WHERE c.id = $1`, id)
		if !strings.EqualFold(got, want) {
			t.Errorf("got %s, want %s", got, want)
		}
	}
}

func TestAStartTimeIsMarkedOnlyWhenTheClockIsProvenWrong(t *testing.T) {
	f := newSinkFixture(t)
	f.exec(`UPDATE devices SET enrolled_at = now() - interval '30 days'`)
	const day = 24 * time.Hour

	// send plays one call of n seconds: started and ended by the desktop's clock, and the
	// audio arriving now. measured is what the last heartbeat found, and how long ago.
	send := func(started, length time.Duration, seconds uint32, offset, measured time.Duration) (fault, ms string) {
		t.Helper()
		at := time.Now().Add(-measured)
		sent := at.Add(-offset)
		if err := f.sink.Store.TouchDevice(context.Background(), sinkTenant, sinkDevice, "IDLE", "A",
			"10", "1", 0, &sent, at); err != nil {
			t.Fatal(err)
		}
		id := ulid.Make().String()
		asUUID, _ := callUUIDFromULID(id)
		cs := callStart()
		cs.CallID, cs.DeviceID = id, sinkDevice
		start := time.Now().Add(started)
		cs.StartedAt = start.Format(time.RFC3339Nano)
		if _, _, err := f.sink.EnsureCall(cs, sinkTenant, sinkDevice); err != nil {
			t.Fatal(err)
		}
		if seconds > 0 {
			rec := media(wire.ChannelNear, seconds-1)
			rec.CallID = ulid.MustParse(id)
			if err := f.sink.PutSegment(id, rec); err != nil {
				t.Fatal(err)
			}
		}
		if err := f.sink.FinishCall(wire.CallEnd{CallID: id, Reason: "hangup",
			EndedAt: start.Add(length).Format(time.RFC3339Nano)}, true); err != nil {
			t.Fatal(err)
		}
		if got := f.scalar(`SELECT count(*)::text FROM call_finalize_outbox WHERE call_id = $1`, asUUID); got != "1" {
			t.Error("the call was not handed to the pipeline")
		}
		if got := f.scalar(`SELECT (o.finalized_at - c.ended_at)::text FROM call_finalize_outbox o
		                      JOIN calls c ON c.id = o.call_id WHERE c.id = $1`, asUUID); got != "00:00:00" {
			t.Errorf("the message names an end %s away from the stored one", got)
		}
		return f.scalar(`SELECT clock_fault FROM calls WHERE id = $1`, asUUID),
			f.scalar(`SELECT duration_ms::text FROM calls WHERE id = $1`, asUUID)
	}

	minute := time.Minute
	for _, c := range []struct {
		name             string
		started, length  time.Duration
		seconds          uint32
		offset, measured time.Duration
		fault, ms        string
	}{
		{"live call", -minute, minute, 60, 0, 0, "<null>", "60000"},
		{"a clock a minute fast", 0, minute, 60, -minute, 0, "<null>", "60000"},
		{"sent after three days offline", -3 * day, minute, 60, 0, 0, "<null>", "60000"},
		{"the same, before the first heartbeat", -3 * day, minute, 60, 3 * day, 3 * day, "<null>", "60000"},
		{"two days ahead", 2 * day, minute, 60, 0, 0, "future", "60000"},
		{"audio from the future", minute, 9 * minute, 540, 0, 0, "future", "540000"},
		{"three hours slow", -3 * time.Hour, minute, 60, 3 * time.Hour, 0, "device_clock", "60000"},
		{"reset to years ago", -3000 * day, minute, 60, 0, 0, "before_enrolment", "60000"},
		{"ends before it starts", -time.Hour, -minute, 42, 0, 0, "inconsistent", "42000"},
		{"ends years after it starts", -time.Hour, 3000 * day, 42, 0, 0, "inconsistent", "42000"},
		{"ends tomorrow", -time.Hour, 20 * time.Hour, 42, 0, 0, "inconsistent", "42000"},
	} {
		if fault, ms := send(c.started, c.length, c.seconds, c.offset, c.measured); fault != c.fault || ms != c.ms {
			t.Errorf("%s: fault %s and %s ms, want %s and %s", c.name, fault, ms, c.fault, c.ms)
		}
	}
}

func TestAClockMeasuredTodayDoesNotMarkACallSentDaysAgo(t *testing.T) {
	f := newSinkFixture(t)
	f.exec(`UPDATE devices SET enrolled_at = '2026-01-01', clock_offset_ms = 0, clock_checked_at = now()`)
	stale, staleUUID := f.start("agent-a", nil)
	done, doneUUID := f.start("agent-a", nil)
	for _, id := range []string{stale, done} {
		rec := media(wire.ChannelNear, 0)
		rec.CallID = ulid.MustParse(id)
		if err := f.sink.PutSegment(id, rec); err != nil {
			t.Fatal(err)
		}
	}
	if err := f.sink.FinishCall(wire.CallEnd{CallID: done, EndedAt: "2026-09-01T10:00:01Z", Reason: "hangup"}, true); err != nil {
		t.Fatal(err)
	}
	f.exec(`UPDATE calls SET created_at = now() - interval '5 days'`)
	f.exec(`UPDATE media_segments SET received_at = now() - interval '5 days'`)
	f.exec(`UPDATE devices SET clock_offset_ms = 10800000`)

	// One is closed by the nightly job; the other's call.start is repeated on a reconnect.
	if n, _, err := f.sink.Store.FinalizeStaleCalls(context.Background(), sinkTenant); err != nil || n != 1 {
		t.Fatalf("finalized=%d err=%v", n, err)
	}
	cs := callStart()
	cs.CallID, cs.DeviceID = done, sinkDevice
	if _, _, err := f.sink.EnsureCall(cs, sinkTenant, sinkDevice); err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{staleUUID, doneUUID} {
		if got := f.scalar(`SELECT clock_fault FROM calls WHERE id = $1`, id); got != "<null>" {
			t.Errorf("marked %s by a clock that was right when the call was sent", got)
		}
	}
}

func TestACorruptTimestampDoesNotStopTheOtherAbandonedCalls(t *testing.T) {
	f := newSinkFixture(t)
	for _, at := range []uint64{0, 1 << 40, 1 << 62, 1<<63 - 1} {
		id, _ := f.start("agent-a", nil)
		rec := media(wire.ChannelNear, 0)
		rec.CallID, rec.TimestampMS = ulid.MustParse(id), at
		if err := f.sink.PutSegment(id, rec); err != nil {
			t.Fatal(err)
		}
	}
	f.exec(`UPDATE calls SET created_at = now() - interval '5 days'`)
	f.exec(`UPDATE media_segments SET received_at = now() - interval '5 days'`)
	if n, _, err := f.sink.Store.FinalizeStaleCalls(context.Background(), sinkTenant); err != nil || n != 4 {
		t.Fatalf("finalized=%d err=%v", n, err)
	}
	if got := f.scalar(`SELECT count(*)::text FROM call_finalize_outbox o JOIN calls c ON c.id = o.call_id
	                     WHERE o.finalized_at = c.ended_at`); got != "4" {
		t.Errorf("%s of 4 messages name the stored end", got)
	}
}
