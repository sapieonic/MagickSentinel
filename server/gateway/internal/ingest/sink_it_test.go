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
