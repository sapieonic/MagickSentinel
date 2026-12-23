"""The persistence layer against a real, migrated PostgreSQL.

Skipped unless ``SENTINEL_PIPELINE_TEST_DATABASE_URL`` and
``SENTINEL_PIPELINE_TEST_ADMIN_DATABASE_URL`` are set, which keeps
``python -m pytest`` runnable with no database — the same pattern the gateway's Go
integration tests follow, and for the same reason: the default suite has to stay
something anyone can run.

``tests/pg_integration.sh`` boots a throwaway cluster, applies every migration and
sets both variables.

What this covers that the fake-connection tests cannot:

* that every statement in :mod:`sentinel_pipeline.persistence` actually parses and
  runs against the schema as it is today,
* that the ``sentinel_pipeline`` role can do what the pipeline needs and **nothing
  wider** — the isolation assertions here are the pipeline's half of
  ``db/test/rls_test.sh``, which covers ``sentinel_app``,
* that the upserts really are idempotent in Postgres, including the two cases where a
  re-run must lose to a human: a reviewed flag and a corrected promise-to-pay,
* and that ``db/migrations/0008``'s tenant-listing function is executable by this
  role and returns the retention periods the purge reads (OPEN-6).

The application DSN connects as ``sentinel_pipeline``; the admin DSN is the schema
owner and is used only to seed fixtures and to read back rows the pipeline role must
not be able to see.
"""

import importlib.util
import os
from dataclasses import replace
from datetime import date, datetime, timedelta, timezone

import pytest

from sentinel_pipeline.db import Database, DatabaseConfig, call_uuid
from sentinel_pipeline.models import (
    Analysis,
    CallContext,
    Channel,
    ChannelTranscript,
    Disposition,
    Finding,
    PromiseToPay,
    Severity,
    Transcript,
    Word,
)
from sentinel_pipeline.persistence import (
    CallNotFound,
    PostgresCallRepository,
    PostgresCoverageStore,
    PostgresRetentionStore,
    PostgresSegmentIndex,
    PostgresSink,
    list_tenants,
)

APP_DSN = os.environ.get("SENTINEL_PIPELINE_TEST_DATABASE_URL")
ADMIN_DSN = os.environ.get("SENTINEL_PIPELINE_TEST_ADMIN_DATABASE_URL")

# psycopg is an install-time extra, so a checkout with only `pytest` and
# `jsonschema` -- the documented minimum the rest of this suite runs on -- has no
# driver. Gate on the import as well as the DSNs: pg_integration.sh sets both
# variables, so without this check a missing driver surfaces as nineteen errors
# at fixture setup rather than as a skip, which reads as a broken tree.
_HAVE_PSYCOPG = importlib.util.find_spec("psycopg") is not None

pytestmark = pytest.mark.skipif(
    not (APP_DSN and ADMIN_DSN and _HAVE_PSYCOPG),
    reason="set SENTINEL_PIPELINE_TEST_DATABASE_URL and "
           "SENTINEL_PIPELINE_TEST_ADMIN_DATABASE_URL, and install the psycopg "
           "extra (see tests/pg_integration.sh)",
)

T1 = "11111111-1111-1111-1111-111111111111"
T2 = "22222222-2222-2222-2222-222222222222"
CALL = "01J8ZQ8H2Q7X9K3M4N5P6R7S8T"
DEVICE = "dddddddd-0000-0000-0000-000000000001"
STARTED = datetime(2026, 9, 1, 5, 30, tzinfo=timezone.utc)

# Statements are applied one at a time: psycopg refuses multiple commands in a
# statement that carries parameters, and the parameters are what keep the fixture
# readable next to the constants above.
CLEAN = """
DELETE FROM coverage_daily; DELETE FROM audit_log; DELETE FROM flags;
DELETE FROM model_spend; DELETE FROM ptps; DELETE FROM analyses; DELETE FROM transcripts;
DELETE FROM media_segments; DELETE FROM calls; DELETE FROM devices;
DELETE FROM rule_sets; DELETE FROM users; DELETE FROM tenants;
"""

SEED = [
    """INSERT INTO tenants (id, name, idp_tenant_id, policy) VALUES
         (%(t1)s, 'Acme BPO', 'acme',
          '{"language":"hi-IN","cdr_agent_map":{"AG-1":"agent-a"}}'),
         (%(t2)s, 'Rival BPO', 'rival', '{}')""",
    """INSERT INTO users (firebase_uid, tenant_id, role, display_name) VALUES
         ('agent-a', %(t1)s, 'agent', 'Agent A'),
         ('rival-a', %(t2)s, 'agent', 'Rival A')""",
    """INSERT INTO devices (id, tenant_id, machine_guid, hw_fingerprint,
                            cert_fingerprint, os_build, capture_tier, agent_version)
       VALUES (%(device)s, %(t1)s, 'mg-1', 'hw-1', 'cf-1', '10.0.22631', 'B', '1.0.0')""",
    """INSERT INTO calls (id, tenant_id, device_id, user_uid, started_at, duration_ms,
                          account_ref, capture_tier, status)
       VALUES (%(call)s, %(t1)s, %(device)s, 'agent-a', %(started)s, 300000,
               'LN-88213', 'B', 'transcribing')""",
    # One segment per case the reader has to distinguish: a current non-foreign
    # segment, a current foreign one that must never be transcribed, and an expired
    # one for the purge.
    """INSERT INTO media_segments (tenant_id, call_id, channel, seq, s3_key, bytes,
                                   duration_ms, timestamp_ms, foreign_audio, received_at)
       VALUES
         (%(t1)s, %(call)s, 1, 0, 'audio/t1/2026-09-01/c/1/00000000.opus', 100, 1000,
          0, false, now()),
         (%(t1)s, %(call)s, 0, 0, 'audio/t1/2026-09-01/c/0/00000000.opus', 100, 1000,
          0, true, now()),
         (%(t1)s, %(call)s, 0, 1, 'audio/t1/2026-06-01/c/0/00000001.opus', 100, 1000,
          1000, false, now() - interval '90 days')""",
    """INSERT INTO rule_sets (tenant_id, version, definition, active, created_by)
       SELECT t.id, 1, d.definition, true, 'system'
         FROM tenants t CROSS JOIN default_rule_set d""",
]


@pytest.fixture()
def admin():
    import psycopg

    with psycopg.connect(ADMIN_DSN, autocommit=True) as conn:
        yield conn


@pytest.fixture()
def db(admin):
    params = {"t1": T1, "t2": T2, "call": call_uuid(CALL), "device": DEVICE,
              "started": STARTED}
    admin.execute(CLEAN)
    for statement in SEED:
        admin.execute(statement, params)
    database = Database(DatabaseConfig(dsn=APP_DSN)).open()
    try:
        yield database
    finally:
        database.close()


@pytest.fixture()
def context(db) -> CallContext:
    return PostgresCallRepository(db).call_context(T1, CALL)


def transcript_for(ctx: CallContext) -> Transcript:
    return Transcript(context=ctx, channels={
        Channel.NEAR: ChannelTranscript(
            channel=Channel.NEAR, text="hello there",
            words=[Word("hello", 0, 400, 0.9), Word("there", 400, 800, 0.8)],
            language="hi", provider="fake-asr", provider_version="1", confidence=0.9),
    })


def analysis_for() -> Analysis:
    return Analysis(
        summary="The agent discussed an overdue amount.",
        disposition=Disposition.PTP,
        ptp=PromiseToPay(True, 1_500_000, date(2026, 9, 15), 0.8, (1_000, 2_000)),
        sentiment={"far": [], "near": []}, talk_ratio=0.5, interruptions=1,
        model="fake-analysis", prompt_version="analysis-v1",
        input_tokens=10, output_tokens=5,
    )


FINDING = Finding("false_legal_threat", Severity.CRITICAL, 1, 100, 200,
                  "we will file a police case")


# ------------------------------------------------------------------- the role


def test_the_pipeline_connects_as_a_role_that_cannot_bypass_rls(db):
    # If this ever passes while connected as the owner, every other assertion in this
    # file is meaningless.
    db.assert_rls_enforced()


def test_a_query_with_no_tenant_context_returns_zero_rows_not_everything(db):
    # The property db/test/rls_test.sh asserts for sentinel_app, asserted here for
    # sentinel_pipeline. This is the failure mode the whole design is built around.
    with db.without_tenant("proving the failure mode") as conn:
        assert conn.execute("SELECT count(*) FROM calls").fetchone()[0] == 0
        assert conn.execute("SELECT count(*) FROM media_segments").fetchone()[0] == 0
        assert conn.execute("SELECT count(*) FROM transcripts").fetchone()[0] == 0


def test_another_tenants_context_sees_none_of_this_tenants_rows(db):
    with db.as_system(T2) as conn:
        assert conn.execute("SELECT count(*) FROM calls").fetchone()[0] == 0
    assert PostgresSegmentIndex(db, T2).segments_for(CALL, Channel.NEAR) == []
    with pytest.raises(CallNotFound):
        PostgresCallRepository(db).call_context(T2, CALL)


# ------------------------------------------------------------ migration 0008


def test_the_tenant_listing_function_is_executable_and_carries_the_periods(db):
    tenants = {t.tenant_id: t for t in list_tenants(db)}
    assert set(tenants) == {T1, T2}
    # OPEN-6: read per tenant, never hard-coded. These are the schema placeholders.
    assert tenants[T1].audio_retention_days == 30
    assert tenants[T1].transcript_retention_days == 365
    assert tenants[T1].timezone == "Asia/Kolkata"


def test_the_gateways_role_cannot_enumerate_tenants_through_that_function(db, admin):
    # EXECUTE on a new function defaults to PUBLIC, which would have handed the
    # customer list to sentinel_app and to anything else with a login. 0008 revokes
    # it and grants the pipeline alone — the gateway never needs it, because every
    # gateway request already knows its tenant from a verified token.
    import psycopg

    admin.execute("SET ROLE sentinel_app")
    try:
        with pytest.raises(psycopg.errors.InsufficientPrivilege):
            admin.execute("SELECT * FROM sentinel_pipeline_tenants()").fetchall()
    finally:
        admin.execute("RESET ROLE")


# ----------------------------------------------------------------- reading


def test_foreign_audio_is_excluded_by_the_query_itself(db):
    index = PostgresSegmentIndex(db, T1)
    assert [r.seq for r in index.segments_for(CALL, Channel.FAR)] == [1]
    assert [r.seq for r in index.segments_for(CALL, Channel.NEAR)] == [0]


def test_the_call_context_is_read_whole(context):
    assert context.user_uid == "agent-a"
    assert context.duration_ms == 300_000
    assert context.account_ref == "LN-88213"
    assert context.capture_tier == "B"
    assert context.language == "hi-IN"


def test_the_active_rule_set_and_the_budget_come_back(db):
    repo = PostgresCallRepository(db)
    assert repo.rule_engine(T1).rule_set.version == 1
    budget = repo.budget(T1)
    assert budget.spent_paise == 0 and budget.kill_switch is False


# ----------------------------------------------------------------- writing


def test_every_write_is_idempotent_under_redelivery(db, context, admin):
    sink = PostgresSink(db, T1)
    for _ in range(2):
        sink.save_transcript(CALL, transcript_for(context))
        sink.save_analysis(CALL, analysis_for(), 417)
        sink.save_findings(CALL, 1, [FINDING])
        sink.set_status(CALL, "complete")

    counts = admin.execute(
        "SELECT (SELECT count(*) FROM transcripts), (SELECT count(*) FROM analyses),"
        "       (SELECT count(*) FROM ptps), (SELECT count(*) FROM flags)").fetchone()
    assert counts == (1, 1, 1, 1)
    assert admin.execute("SELECT status, has_flags FROM calls").fetchone() == \
        ("complete", True)


def test_word_timings_are_stored_in_the_shape_the_portal_reads(db, context, admin):
    PostgresSink(db, T1).save_transcript(CALL, transcript_for(context))
    row = admin.execute("SELECT word_timings->0 FROM transcripts").fetchone()[0]
    # store/queries.go's transcriptTurns falls back to whole-channel text when these
    # keys are not what it expects, so a rename empties the transcript view silently.
    assert set(row) >= {"text", "start_ms", "end_ms"}


def test_money_stays_an_integer_number_of_paise(db, context, admin):
    PostgresSink(db, T1).save_analysis(CALL, analysis_for(), 417)
    cost = admin.execute("SELECT cost_paise FROM analyses").fetchone()[0]
    assert cost == 417 and isinstance(cost, int)


def test_the_budget_counts_every_model_call_including_re_runs(db, admin):
    sink, repo = PostgresSink(db, T1), PostgresCallRepository(db)
    before = repo.budget(T1).spent_paise
    for _ in range(2):
        sink.save_analysis(CALL, analysis_for(), 417)   # not where the budget looks
        sink.record_spend(CALL, "analysis", "m", 1_000, 100, 417)
        sink.record_spend(CALL, "judge", "m", 500, 50, 83)
    sink.record_spend(CALL, "judge", "nobody-priced-me", 500, 50, None)
    assert repo.budget(T1).spent_paise - before == 1_000
    # Last month is last month.
    admin.execute("UPDATE model_spend SET created_at = created_at - interval '40 days' "
                  "WHERE purpose = 'judge'")
    assert repo.budget(T1).spent_paise - before == 834
    with pytest.raises(Exception, match="permission denied"):
        with db.as_system(T1) as conn:
            conn.execute("DELETE FROM model_spend")


def test_a_finding_that_rests_on_two_records_is_stored_as_one(db, admin):
    sink = PostgresSink(db, T1)
    sink.save_findings(CALL, 1, [replace(FINDING, cross_record=True)])
    assert admin.execute("SELECT cross_record, tier FROM flags").fetchall() == [(True, 1)]
    has_flags = "SELECT has_flags FROM calls"
    assert admin.execute(has_flags).fetchone() == (False,), "that would show it to the bank"
    # The judge came back and upheld it: the suspicion makes way for the reviewed one.
    sink.save_findings(CALL, 1, [replace(FINDING, cross_record=True, tier=2)])
    assert admin.execute("SELECT cross_record, tier FROM flags").fetchall() == [(True, 2)]
    assert admin.execute(has_flags).fetchone() == (True,)


def test_a_reviewers_decision_survives_a_re_run_that_no_longer_finds_it(db, context, admin):
    sink = PostgresSink(db, T1)
    sink.save_findings(CALL, 1, [FINDING])
    admin.execute("UPDATE flags SET status='dismissed', reviewer_uid='qa-1', "
                  "reviewer_note='not a threat in context'")

    sink.save_findings(CALL, 2, [])   # the rule set changed; the rule no longer fires

    assert admin.execute("SELECT status, reviewer_uid FROM flags").fetchone() == \
        ("dismissed", "qa-1")


def test_an_untouched_flag_is_cleared_by_a_re_run_that_no_longer_produces_it(db, admin):
    sink = PostgresSink(db, T1)
    sink.save_findings(CALL, 1, [FINDING])
    sink.save_findings(CALL, 2, [])
    assert admin.execute("SELECT count(*) FROM flags").fetchone()[0] == 0


def test_an_agents_corrected_promise_to_pay_is_never_overwritten(db, admin):
    sink = PostgresSink(db, T1)
    sink.save_analysis(CALL, analysis_for(), 1)
    admin.execute("UPDATE ptps SET agent_confirmed = true, agent_amount_paise = 999, "
                  "corrected_at = now()")

    sink.save_analysis(CALL, analysis_for(), 2)

    # The agent's figure is the record; ours is a guess about it.
    assert admin.execute("SELECT agent_amount_paise FROM ptps").fetchone()[0] == 999


def test_a_re_run_with_no_promise_retracts_only_the_uncorrected_one(db, admin):
    sink = PostgresSink(db, T1)
    sink.save_analysis(CALL, analysis_for(), 1)
    no_ptp = analysis_for()
    no_ptp.ptp = PromiseToPay(present=False)
    sink.save_analysis(CALL, no_ptp, 1)
    assert admin.execute("SELECT count(*) FROM ptps").fetchone()[0] == 0


# --------------------------------------------------------------- retention


def test_the_purge_deletes_expired_rows_and_keeps_the_rest(db, admin):
    store = PostgresRetentionStore(db)
    cutoff = datetime.now(timezone.utc) - timedelta(days=30)

    assert store.count_audio_before(T1, cutoff) == 1
    keys = store.audio_keys_before(T1, cutoff, 100)
    assert store.delete_media_rows(T1, [(k[0], k[1], k[2]) for k in keys]) == 1
    assert store.count_audio_before(T1, cutoff) == 0
    # The two recent segments, including the foreign one, are still there: retention
    # is about age, and a foreign segment is kept as the record of what was discarded.
    assert admin.execute("SELECT count(*) FROM media_segments").fetchone()[0] == 2


def test_the_purge_writes_one_audit_entry_carrying_counts_only(db, admin):
    PostgresRetentionStore(db).audit(T1, "retention.purge",
                                     {"audio_segments": 1, "transcripts": 0})
    row = admin.execute("SELECT action, actor_uid, detail FROM audit_log").fetchone()
    assert row[0] == "retention.purge" and row[1] == "system"
    assert row[2] == {"audio_segments": 1, "transcripts": 0}


def test_transcripts_are_deleted_on_their_own_much_longer_clock(db, context, admin):
    PostgresSink(db, T1).save_transcript(CALL, transcript_for(context))
    store = PostgresRetentionStore(db)
    # Nothing is 365 days old, so the transcript survives an audio purge.
    old = datetime.now(timezone.utc) - timedelta(days=365)
    assert store.count_transcripts_before(T1, old) == 0
    assert store.delete_transcripts_before(T1, old, 100) == 0
    assert admin.execute("SELECT count(*) FROM transcripts").fetchone()[0] == 1


# ---------------------------------------------------------------- coverage


def test_coverage_reads_our_side_and_writes_the_reconciled_row(db, admin):
    from sentinel_pipeline.coverage import CdrCall, reconcile

    store = PostgresCoverageStore(db)
    assert store.agent_map(T1) == {"AG-1": "agent-a"}

    captured = store.captured_calls(T1, date(2026, 9, 1), "Asia/Kolkata")
    assert [c.user_uid for c in captured] == ["agent-a"]

    rows = reconcile(T1, date(2026, 9, 1),
                     [CdrCall("AG-1", STARTED, 300_000),
                      CdrCall("AG-1", STARTED + timedelta(hours=1), 60_000)],
                     captured, agent_for=store.agent_map(T1))
    assert store.write_coverage(rows) == 1
    assert store.write_coverage(rows) == 1, "a re-run corrects rather than duplicating"

    stored = admin.execute("SELECT dialer_calls, captured_calls, gap_reason "
                           "FROM coverage_daily").fetchone()
    assert stored[0] == 2 and stored[1] == 1
    assert "device events" in stored[2]


# ------------------------------------------------- one conversation, two records

PART2 = "01J8ZQAB00X7X9K3M4N5P6R7S9"
INTRO = ("Good morning, my name is Ravi and I am calling from Acme Recovery Services on "
         "behalf of the bank regarding your loan account which is overdue")
DENIAL = "wrong number he is not here I am the neighbour"
DISCLOSURE = "his outstanding is fifteen thousand rupees please pass on the message to him today"


class ASRByLoudness:
    """Says a different line for each recording, keyed on its first sample."""

    name, version = "fake-asr", "1"
    lines = {1_001: INTRO, 1_002: DENIAL, 1_003: DISCLOSURE, 1_004: "okay I will tell him"}

    def __init__(self):
        self.fails: set[int] = set()        # recordings the provider is refusing now
        self.meanwhile: dict[int, object] = {}   # what happens while one is transcribed

    def transcribe(self, audio, *, sample_rate, language_hint=None):
        from sentinel_pipeline.providers import FakeASR

        sample = int.from_bytes(audio[:2], "little")
        if sample in self.fails:
            raise RuntimeError("429")
        self.meanwhile.pop(sample, lambda: None)()
        result = FakeASR(text=self.lines[sample]).transcribe(audio, sample_rate=sample_rate)
        if sample == 1_002:
            # The denial answers the introduction rather than talking over it.
            result.words = [replace(w, start_ms=w.start_ms + 15_000, end_ms=w.end_ms + 15_000)
                            for w in result.words]
        return result


@pytest.fixture()
def conversation(db, admin):
    """Part one: an introduction and a denial. Part two, 40 s later: the disclosure."""
    from sentinel_pipeline.analysis import CallAnalyzer
    from sentinel_pipeline.blobstore import MemoryBlobStore
    from sentinel_pipeline.cost import CostPolicy
    from sentinel_pipeline.providers import FakeAnalysisProvider
    from sentinel_pipeline.segments import SegmentCodec
    from sentinel_pipeline.service import FinalizeMessage, FinalizeService

    admin.execute("DELETE FROM media_segments")
    admin.execute("UPDATE calls SET duration_ms = 40000")
    admin.execute(
        """INSERT INTO calls (id, tenant_id, device_id, user_uid, started_at, duration_ms,
                              account_ref, capture_tier, status, continues_call_id)
           VALUES (%s, %s, %s, 'agent-a', %s, 90000, 'LN-88213', 'B', 'transcribing', %s)""",
        (call_uuid(PART2), T1, DEVICE, STARTED + timedelta(seconds=80), call_uuid(CALL)))
    blobs = {}
    for sample, call, channel in ((1_001, CALL, 1), (1_002, CALL, 0),
                                  (1_003, PART2, 1), (1_004, PART2, 0)):
        key = f"audio/{sample}"
        blobs[key] = sample.to_bytes(2, "little") * 16_000
        admin.execute(
            """INSERT INTO media_segments (tenant_id, call_id, channel, seq, s3_key, bytes,
                                           duration_ms, timestamp_ms, foreign_audio)
               VALUES (%s, %s, %s, 0, %s, 100, 1000, 0, false)""",
            (T1, call_uuid(call), channel, key))
    service = FinalizeService(
        db=db, blob=MemoryBlobStore(blobs), asr=ASRByLoudness(),
        analyzer=CallAnalyzer(FakeAnalysisProvider()), judge=None,
        cost_policy=CostPolicy(), codec=SegmentCodec(raw_pcm=True))

    def finalize(call):
        return service.finalize(FinalizeMessage(call, T1))
    finalize.service = service
    return finalize


def compliance_of(admin, call):
    flags = {r[0] for r in admin.execute(
        "SELECT rule_id FROM flags WHERE call_id = %s", (call_uuid(call),)).fetchall()}
    skipped = {s["rule_id"]: s["reason"] for s in admin.execute(
        "SELECT rules_skipped FROM calls WHERE id = %s", (call_uuid(call),)).fetchone()[0]}
    return flags, skipped


@pytest.mark.parametrize("order", [(CALL, PART2), (PART2, CALL)])
def test_the_findings_do_not_depend_on_which_part_is_finalized_first(conversation, admin, order):
    for call in order:
        assert conversation(call).status == "complete"

    first, first_skipped = compliance_of(admin, CALL)
    assert first == set()
    assert first_skipped == {"missing_identification": "window_not_reached",
                             "no_purpose_disclosure": "window_not_reached"}
    # Part two never introduces anybody and must not be flagged for it: the opening
    # rules are assessed there, over both parts, and pass. It does repeat the debt to
    # somebody who said, in part one, that they are a neighbour.
    second, second_skipped = compliance_of(admin, PART2)
    assert second == {"third_party_disclosure"}
    assert admin.execute("SELECT cross_record, tier FROM flags").fetchall() == [(True, 1)]
    assert second_skipped == {
        "outside_call_hours": "judged_on_earlier_record",
        "repeat_contact": "judged_on_earlier_record",
    }


def one_side_of_part_one(conversation):
    """Part one as a rate limit leaves it: the borrower's denial has not been read."""
    from sentinel_pipeline.consumer import Incomplete

    asr = conversation.service.asr
    asr.fails = {1_002}
    with pytest.raises(Incomplete):
        conversation(CALL)
    asr.fails = set()


def third_part(admin, link=PART2):
    """The disclosure again, straight after part two."""
    call = "01J8ZQCC00X7X9K3M4N5P6R7S9"
    admin.execute(
        """INSERT INTO calls (id, tenant_id, device_id, user_uid, started_at, duration_ms,
                              account_ref, capture_tier, status, continues_call_id)
           VALUES (%s, %s, %s, 'agent-a', %s, 30000, 'LN-88213', 'B', 'transcribing', %s)""",
        (call_uuid(call), T1, DEVICE, STARTED + timedelta(seconds=180), call_uuid(link)))
    admin.execute(
        """INSERT INTO media_segments (tenant_id, call_id, channel, seq, s3_key, bytes,
                                       duration_ms, timestamp_ms, foreign_audio)
           SELECT tenant_id, %s, channel, seq, s3_key, bytes, duration_ms, timestamp_ms, false
             FROM media_segments WHERE call_id = %s""", (call_uuid(call), call_uuid(PART2)))
    return call


def test_a_side_of_part_one_read_later_reaches_every_part_after_it(conversation, admin):
    one_side_of_part_one(conversation)
    parts = [PART2, third_part(admin)]
    for call in parts:
        conversation(call)
        assert compliance_of(admin, call)[1]["third_party_disclosure"] == "audio_unavailable"

    conversation(CALL)   # the retry

    for call in parts:
        flags, skipped = compliance_of(admin, call)
        assert flags == {"third_party_disclosure"}, call
        assert "third_party_disclosure" not in skipped
    before = admin.execute("SELECT id, created_at FROM flags ORDER BY id").fetchall()
    conversation(CALL)   # and a redelivery adds nothing
    assert admin.execute("SELECT id, created_at FROM flags ORDER BY id").fetchall() == before


def test_a_side_read_while_part_two_was_being_transcribed_is_not_missed(conversation, admin):
    one_side_of_part_one(conversation)
    conversation.service.asr.meanwhile[1_003] = lambda: conversation(CALL)
    conversation(PART2)
    assert compliance_of(admin, PART2)[0] == {"third_party_disclosure"}


def test_what_arrives_counts_even_if_a_still_earlier_part_never_does(conversation, admin):
    admin.execute("UPDATE calls SET continues_call_id = %s WHERE id = %s",
                  ("00000000-0000-0000-0000-000000000000", call_uuid(CALL)))
    conversation(PART2)
    assert compliance_of(admin, PART2)[0] == set()
    conversation(CALL)
    flags, skipped = compliance_of(admin, PART2)
    assert flags == {"third_party_disclosure"}
    assert skipped["missing_identification"] == "predecessor_unavailable"


def test_links_that_form_a_loop_end(conversation, admin):
    third = third_part(admin)
    for call in (CALL, PART2, third):
        conversation(call)
    admin.execute("UPDATE calls SET continues_call_id = %s WHERE id = %s",
                  (call_uuid(third), call_uuid(CALL)))
    assert conversation(CALL).status == "complete"


FLAG_ROW = ("SELECT tier, status, evidence_text, judge_rationale, rule_set_version FROM flags "
            "WHERE call_id = %s")


def test_a_re_run_of_part_two_leaves_a_verdict_and_a_decision_alone(conversation, admin):
    from sentinel_pipeline.compliance.judge import ComplianceJudge
    from sentinel_pipeline.providers import FakeJudgeProvider

    upheld = {"rule_id": "third_party_disclosure", "confidence": 0.9, "verdict": "upheld",
              "rationale": "The same neighbour is told what is owed.",
              "evidence_span_ms": [0, 2_000], "evidence_text": "his outstanding"}
    judge = FakeJudgeProvider(responses=[upheld])
    conversation.service.judge = ComplianceJudge(judge)
    conversation(CALL)
    conversation(PART2)
    verdict = admin.execute(FLAG_ROW, (call_uuid(PART2),)).fetchall()
    assert [row[0] for row in verdict] == [2]

    # The judge is down when part one is finalized again: it is not asked, and nothing goes
    # back to being a suspicion.
    judge.responses = [{"verdict": "maybe"}]
    asked = len(judge.prompts)
    conversation(CALL)
    assert admin.execute(FLAG_ROW, (call_uuid(PART2),)).fetchall() == verdict
    assert len(judge.prompts) == asked

    # A reviewer dismissed the suspicion before the judge was there to look at it.
    admin.execute("UPDATE flags SET tier = 1, status = 'dismissed', reviewer_uid = 'qa-1', "
                  "evidence_text = 'as the reviewer saw it'")
    decided = admin.execute(FLAG_ROW, (call_uuid(PART2),)).fetchall()
    judge.responses = [upheld]
    conversation(CALL)
    assert admin.execute(FLAG_ROW, (call_uuid(PART2),)).fetchall() == decided


def test_a_decided_flag_keeps_the_evidence_it_was_decided_on(db, admin):
    sink = PostgresSink(db, T1)
    sink.save_findings(CALL, 1, [FINDING])
    admin.execute("UPDATE flags SET status = 'dismissed', reviewer_uid = 'qa-1'")
    sink.save_findings(CALL, 2, [replace(FINDING, evidence_text="something else")])
    assert admin.execute("SELECT status, evidence_text, rule_set_version FROM flags"
                         ).fetchall() == [("dismissed", FINDING.evidence_text, 1)]


def test_until_part_one_arrives_part_two_says_what_was_not_assessed(conversation, admin):
    conversation(PART2)
    flags, skipped = compliance_of(admin, PART2)
    assert flags == set()
    assert set(skipped.values()) == {"predecessor_unavailable"}
    assert "third_party_disclosure" in skipped


def test_another_agents_record_is_never_joined(conversation, admin):
    admin.execute("INSERT INTO users (firebase_uid, tenant_id, role, display_name) "
                  "VALUES ('agent-b', %s, 'agent', 'Agent B')", (T1,))
    admin.execute("UPDATE calls SET user_uid = 'agent-b' WHERE id = %s", (call_uuid(CALL),))
    conversation(CALL)
    conversation(PART2)
    flags, skipped = compliance_of(admin, PART2)
    assert flags == set() and set(skipped.values()) == {"predecessor_unavailable"}


def test_a_later_part_is_not_a_second_contact(conversation, db, admin):
    third = "01J8ZQC0000000000000000000"
    admin.execute(
        """INSERT INTO calls (id, tenant_id, device_id, user_uid, started_at, duration_ms,
                              account_ref, capture_tier)
           VALUES (%s, %s, %s, 'agent-a', %s, 90000, 'LN-88213', 'B')""",
        (call_uuid(third), T1, DEVICE, STARTED + timedelta(hours=1)))
    repo = PostgresCallRepository(db)
    assert repo.call_context(T1, third).prior_contacts_24h == 1
    # ... and the conversation's own count starts from before part one.
    conversation(CALL)
    assert repo.conversation(repo.call_context(T1, PART2)).prior_contacts_24h == 0


def test_a_wrong_clock_reaches_the_rules_and_the_count_of_contacts(db, admin):
    def add(call, started, received, fault):
        admin.execute(
            """INSERT INTO calls (id, tenant_id, device_id, user_uid, started_at, duration_ms,
                                  account_ref, capture_tier, created_at, clock_fault)
               VALUES (%s, %s, %s, 'agent-a', %s, 90000, 'LN-88213', 'B', %s, %s)""",
            (call_uuid(call), T1, DEVICE, started, received, fault))
    hour = timedelta(hours=1)
    right, wrong, old, late = (f"01J8ZQC000000000000000000{n}" for n in range(4))
    add(right, STARTED - hour, STARTED, None)
    # Dated two days ahead, and here two hours before this call: one of its 24 h, or not.
    add(wrong, STARTED + 48 * hour, STARTED - 2 * hour, "future")
    # Here before those 24 h began, and too long after this call to have come before it.
    add(old, STARTED - hour, STARTED - 25 * hour, "future")
    add(late, STARTED - hour, STARTED + 90 * hour, "device_clock")

    repo = PostgresCallRepository(db)
    ctx = repo.call_context(T1, CALL)
    assert (ctx.prior_contacts_24h, ctx.undated_contacts, ctx.clock_wrong) == (1, 1, False)
    assert repo.call_context(T1, wrong).clock_wrong

    admin.execute("UPDATE calls SET continues_call_id = %s, started_at = %s WHERE id = %s",
                  (call_uuid(right), STARTED - hour + timedelta(seconds=100), call_uuid(CALL)))
    admin.execute("UPDATE calls SET status = 'complete', clock_fault = 'device_clock' "
                  "WHERE id = %s", (call_uuid(right),))
    PostgresSink(db, T1).save_transcript(right, transcript_for(repo.call_context(T1, right)))
    ctx = repo.call_context(T1, CALL)
    joined = repo.conversation(ctx)
    assert not ctx.clock_wrong and joined.clock_wrong(ctx)


def test_a_database_restart_does_not_fail_the_next_finalize(admin):
    with Database(DatabaseConfig(dsn=APP_DSN, min_size=2, max_size=2)) as pooled:
        with pooled.as_system(T1), pooled.as_system(T1):
            pass
        # What a restart does to connections already in the pool.
        admin.execute("SELECT pg_terminate_backend(pid) FROM pg_stat_activity "
                      "WHERE usename = 'sentinel_pipeline'")
        with pooled.as_system(T1) as conn:
            assert conn.execute("SELECT 1").fetchone() == (1,)
