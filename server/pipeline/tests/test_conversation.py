"""One conversation recorded as several calls.

The desktop cuts a record after ten seconds of microphone silence. Every test here is a
way that cut could turn into a false entry on an agent's record (part two has no
introduction, because part one has it) or into a real one going missing (the denial is
in part one and the disclosure in part two).
"""

from dataclasses import replace
from datetime import datetime, timedelta, timezone

import pytest

from conftest import COMPLIANT_OPENING, channel
from sentinel_pipeline.analysis import CallAnalyzer
from sentinel_pipeline.compliance.engine import RuleEngine, load_default_rule_set
from sentinel_pipeline.compliance.judge import ComplianceJudge
from sentinel_pipeline.conversation import (
    MAX_PAUSE,
    Conversation,
    EarlierRecord,
    RecordRow,
    resolve,
)
from sentinel_pipeline.cost import CostPolicy, ModelPricing, TenantBudget
from sentinel_pipeline.coverage import CapturedCall, CdrCall, reconcile
from sentinel_pipeline.models import (
    CallContext,
    Channel,
    ChannelTranscript,
    Finding,
    Severity,
    StoredFlag,
    Transcript,
)
from sentinel_pipeline.providers import FakeAnalysisProvider, FakeASR, FakeJudgeProvider
from sentinel_pipeline.worker import Finalizer

T0 = datetime(2026, 9, 1, 5, 30, tzinfo=timezone.utc)  # 11:00 IST
OPENING_RULES = {"missing_identification", "no_purpose_disclosure"}
BLUNT = "You owe money. When are you paying? This is the third time I am asking."


def near(*segments):
    return channel(Channel.NEAR, *segments)


def far(*segments):
    return channel(Channel.FAR, *segments)


def record(*, n=(), f=(), at=T0, ms=60_000, interruptions=0, account="LN-1",
           prior=0) -> Transcript:
    """A record that captured both channels; an empty one is silence, not a fault."""
    ctx = CallContext("01J8ZQ8H2Q7X9K3M4N5P6R7S8T", "t1", "agent-a", at, ms,
                      account_ref=account, interruptions=interruptions,
                      prior_contacts_24h=prior)
    return Transcript(ctx, {Channel.NEAR: near(*n), Channel.FAR: far(*f)})


def earlier(t: Transcript, call_id="part-1") -> EarlierRecord:
    return EarlierRecord(call_id, t.context.started_at, t.context.duration_ms, t.channels,
                         t.context.interruptions)


def after(*parts: Transcript, broken=None, prior=None) -> Conversation:
    return Conversation([earlier(p, f"part-{i}") for i, p in enumerate(parts)], broken, prior)


@pytest.fixture
def engine():
    return RuleEngine(load_default_rule_set())


def fired(assessment):
    return {f.rule_id for f in assessment.findings}


def reasons(assessment):
    return {s.rule_id: s.reason for s in assessment.skipped}


# ------------------------------------------------------------------ the opening


def test_a_continuation_is_not_flagged_for_an_introduction_made_in_part_one(engine):
    part1 = record(n=[(2_000, COMPLIANT_OPENING)], f=[(500, "Hello")], ms=75_000)
    part2 = record(n=[(0, BLUNT)], f=[(9_000, "I will see")], at=T0 + timedelta(seconds=90))

    assert not fired(engine.assess(part1)) & OPENING_RULES
    second = engine.assess(part2, after(part1))
    assert not fired(second) & OPENING_RULES
    assert reasons(second)["missing_identification"] == "judged_on_earlier_record"


def test_a_first_part_cut_short_is_judged_where_its_window_ends(engine):
    # Part one is a hello and a hold. Whether the agent introduced themselves is only
    # known once part two exists, and it is filed there, once.
    part1 = record(n=[(1_000, "Hello sir")], f=[(500, "Hello, one minute")], ms=15_000)
    first = engine.assess(part1)
    assert not fired(first) & OPENING_RULES
    assert reasons(first)["missing_identification"] == "window_not_reached"

    good = record(n=[(0, COMPLIANT_OPENING)], f=[(12_000, "Yes")], ms=120_000,
                  at=T0 + timedelta(seconds=40))
    second = engine.assess(good, after(part1))
    assert not fired(second) & OPENING_RULES
    assert not OPENING_RULES & set(reasons(second)), "it was assessed, and it passed"

    # Short enough that this part by itself could not say either way.
    bad = record(n=[(0, BLUNT)], f=[(25_000, "Who is this")], ms=50_000,
                 at=T0 + timedelta(seconds=40))
    hits = {f.rule_id: f for f in engine.assess(bad, after(part1)).findings}
    assert OPENING_RULES <= set(hits)
    hit = hits["missing_identification"]
    # 1 s + 30 s of captured time, 15 s of it in part one. The pause does not count.
    assert (hit.span_start_ms, hit.span_end_ms) == (0, 16_000)
    # A reviewer plays the span on part two, so that is where the evidence has to be from.
    assert hit.evidence_text == bad.near.span_text(0, 16_000)
    assert 'In the earlier recording the agent said: "Hello sir"' in hit.rationale
    assert hit.needs_review, "and only as long as the two parts are one call"


def test_an_opening_the_agent_ended_in_silence_quotes_only_the_earlier_recording(engine):
    part1 = record(n=[(1_000, "Hello sir")], f=[(500, "Hello, one minute")], ms=15_000)
    part2 = record(n=[(47_000, BLUNT)], f=[(50_000, "Who is this")], ms=70_000,
                   at=T0 + timedelta(seconds=40))
    hits = [f for f in engine.assess(part2, after(part1)).findings
            if f.rule_id in OPENING_RULES]
    assert len(hits) == 2
    for hit in hits:
        assert hit.evidence_text is None and '"Hello sir"' in hit.rationale


def test_an_introduction_split_across_the_two_parts_is_a_complete_one(engine):
    part1 = record(n=[(1_000, "Good morning, my name is Ravi")], f=[(500, "Hello")], ms=15_000)
    part2 = record(n=[(0, "I am calling from Acme Recovery Services regarding your loan "
                          "which is overdue")],
                   f=[(9_000, "Yes")], ms=120_000, at=T0 + timedelta(seconds=30))
    assert not fired(engine.assess(part2, after(part1))) & OPENING_RULES


def test_the_window_opens_when_somebody_answers_not_when_it_starts_ringing(engine):
    # Fifty seconds of ringing with the agent talking to a colleague, then a proper
    # introduction. Measured from the start of the record this was a violation.
    t = record(n=[(3_000, "Haan coming in five minutes"), (51_000, COMPLIANT_OPENING)],
               f=[(50_000, "Hello?")], ms=180_000)
    assert not fired(engine.assess(t)) & OPENING_RULES
    late = record(n=[(3_000, "Haan coming"), (51_000, BLUNT)], f=[(50_000, "Hello?")],
                  ms=180_000)
    hit = next(f for f in engine.assess(late).findings
               if f.rule_id == "missing_identification")
    assert hit.span_end_ms == 80_000


def test_talking_to_nobody_is_not_a_failure_to_identify(engine):
    a = engine.assess(record(n=[(0, "Hello? Hello? Can you hear me?")], ms=90_000))
    assert not fired(a)
    assert reasons(a)["missing_identification"] == "no_borrower_speech"


def test_three_parts_are_one_conversation(engine):
    p1 = record(n=[(1_000, "Hello")], f=[(0, "Hello")], ms=11_000)
    p2 = record(n=[(0, "Are you there")], f=[(2_000, "Wait")], ms=12_000,
                at=T0 + timedelta(seconds=30))
    p3 = record(n=[(0, BLUNT)], f=[(8_000, "Who is this")], ms=120_000,
                at=T0 + timedelta(seconds=60))
    assert reasons(engine.assess(p2, after(p1)))["missing_identification"] == "window_not_reached"
    assert "missing_identification" in fired(engine.assess(p3, after(p1, p2)))
    p4 = record(n=[(0, BLUNT)], f=[(8_000, "No")], ms=120_000, at=T0 + timedelta(seconds=300))
    assert not fired(engine.assess(p4, after(p1, p2, p3)))


@pytest.mark.parametrize("why", ["predecessor_unavailable", "long_pause", "borrower_unclear"])
def test_without_part_one_nothing_about_the_opening_is_claimed(engine, why):
    # 22:00 as well: the hour the conversation began is unknown too.
    part2 = record(n=[(0, BLUNT)], f=[(9_000, "Yes")], ms=300_000, prior=9,
                   at=datetime(2026, 9, 1, 16, 30, tzinfo=timezone.utc))
    a = engine.assess(part2, Conversation(broken=why))
    assert not fired(a)
    assert reasons(a) == {r: why for r in OPENING_RULES | {"outside_call_hours",
                                                           "repeat_contact"}}


def test_conduct_rules_never_wait_for_an_earlier_record(engine):
    part2 = record(n=[(0, "We will file a police case against you")], f=[(5_000, "What")])
    a = engine.assess(part2, Conversation(broken="predecessor_unavailable"))
    assert "false_legal_threat" in fired(a)


CONDUCT_RULES = {"abusive_language", "threat_of_violence", "false_legal_threat",
                 "false_seizure_threat"}


def test_a_call_whose_agent_side_was_not_transcribed_does_not_look_clean(engine):
    # Capture fault, or the transcriber failed on that channel. No conduct rule can run,
    # and a complete call with no flags and nothing said would read as a pass.
    t = record(n=[(0, "x")], f=[(0, "Hello")], ms=120_000)
    del t.channels[Channel.NEAR]
    a = engine.assess(t)
    assert not fired(a)
    unread = {r for r, why in reasons(a).items() if why == "audio_unavailable"}
    assert unread == CONDUCT_RULES | OPENING_RULES | {"third_party_disclosure"}


def test_a_disclosure_is_not_cleared_when_the_borrower_side_was_not_transcribed(engine):
    t = record(n=[(0, COMPLIANT_OPENING), (40_000, DISCLOSURE)], f=[(0, "x")], ms=120_000)
    del t.channels[Channel.FAR]
    a = engine.assess(t)
    assert "third_party_disclosure" not in fired(a)
    assert reasons(a) == {"third_party_disclosure": "audio_unavailable"}


def test_an_earlier_part_with_no_agent_audio_proves_nothing(engine):
    p1 = record(n=[(0, "x")], f=[(0, "Hello")], ms=15_000)
    del p1.channels[Channel.NEAR]
    p2 = record(n=[(0, BLUNT)], f=[(9_000, "Yes")], ms=300_000, at=T0 + timedelta(seconds=30))
    a = engine.assess(p2, after(p1))
    assert not fired(a) & OPENING_RULES
    assert reasons(a)["missing_identification"] == "predecessor_unavailable"


# ------------------------------------------------------- third-party disclosure


DENIAL = "Wrong number, he is not here, I am the neighbour."
DISCLOSURE = "His outstanding is fifteen thousand rupees, please pass on the message."


def test_a_denial_in_part_one_and_a_disclosure_in_part_two_is_a_breach(engine):
    p1 = record(n=[(0, "Is that Mr Kumar?")], f=[(3_000, DENIAL)], ms=20_000)
    p2 = record(n=[(2_000, DISCLOSURE)], f=[(12_000, "Okay")], at=T0 + timedelta(seconds=60))
    assert "third_party_disclosure" not in fired(engine.assess(p1))
    hit = next(f for f in engine.assess(p2, after(p1)).findings
               if f.rule_id == "third_party_disclosure")
    assert hit.span_start_ms >= 0 and "outstanding" in hit.evidence_text
    assert "earlier record" in hit.rationale


# ------------------------------------------------- the link may join two borrowers


#: A dialer that never releases the microphone or the speakers: two borrowers' calls, a
#: minute apart, look like one conversation in two parts.
FIRST_BORROWER = record(n=[(0, "Is that Mr Kumar?")], f=[(3_000, DENIAL)], ms=20_000)


def second_borrower(**kw):
    return record(n=[(2_000, COMPLIANT_OPENING), (15_000, DISCLOSURE)], f=[(500, "Hello")],
                  ms=130_000, at=T0 + timedelta(seconds=60), **kw)


def test_evidence_from_two_records_is_never_a_finding_by_itself(engine):
    hit, = engine.assess(second_borrower(), after(FIRST_BORROWER)).findings
    assert hit.rule_id == "third_party_disclosure"
    assert hit.cross_record and hit.needs_review
    assert "may be different calls" in hit.rationale


def test_what_one_record_proves_does_not_lean_on_the_link(engine):
    # Denied in part one, and again in part two before the second disclosure.
    p2 = record(n=[(0, DISCLOSURE), (30_000, DISCLOSURE)], f=[(20_000, DENIAL)], ms=130_000,
                at=T0 + timedelta(seconds=60))
    hit, = [f for f in engine.assess(p2, after(FIRST_BORROWER)).findings
            if f.rule_id == "third_party_disclosure"]
    assert not hit.cross_record and hit.span_start_ms >= 30_000
    assert "earlier record" not in hit.rationale and "may be different" not in hit.rationale


def test_an_opening_that_fails_with_or_without_the_link_is_an_ordinary_finding(engine):
    p1 = record(n=[(1_000, "Hello sir")], f=[(500, "Hello, one minute")], ms=15_000)
    p2 = record(n=[(0, BLUNT)], f=[(12_000, "Who is this")], ms=120_000,
                at=T0 + timedelta(seconds=40))
    hits = [f for f in engine.assess(p2, after(p1)).findings if f.rule_id in OPENING_RULES]
    assert len(hits) == 2 and not any(f.cross_record for f in hits)
    assert not any("Hello sir" in f.evidence_text for f in hits), "that is another recording"


@pytest.mark.parametrize("last, linked_only", [(8, True), (14, False)])
def test_a_total_over_two_records_needs_review_unless_one_is_enough(engine, last, linked_only):
    say = dict(n=[(0, COMPLIANT_OPENING)], f=[(9_000, "Yes")])
    p1 = record(**say, interruptions=8)
    p2 = record(**say, interruptions=last, at=T0 + timedelta(seconds=90))
    hit, = engine.assess(p2, after(p1)).findings
    assert hit.rule_id == "excessive_interruption" and hit.needs_review is linked_only


def test_a_start_time_taken_from_a_ringing_record_needs_review(engine):
    # Rang at 07:59:40, answered at 08:00:10. Outside hours only if it is one call.
    ringing = record(ms=20_000, at=datetime(2026, 9, 1, 2, 29, 40, tzinfo=timezone.utc))
    p2 = record(n=[(0, COMPLIANT_OPENING)], f=[(9_000, "Yes")],
                at=datetime(2026, 9, 1, 2, 30, 10, tzinfo=timezone.utc))
    hit, = engine.assess(p2, after(ringing)).findings
    assert hit.rule_id == "outside_call_hours" and hit.needs_review


VERDICT = {"rule_id": "third_party_disclosure", "confidence": 0.8,
           "rationale": "The second part opens with a fresh greeting to a different person."}


def review_linked(judge, *, budget=None, judge_rules=True, asked=None):
    """Finalize the second borrower's call, linked to the first one's."""
    rule_set = load_default_rule_set()
    if not judge_rules:
        rule_set = replace(rule_set, rules=[replace(r, judge=False) for r in rule_set.rules])
    sink = Sink()
    f = Finalizer(asr=None, analyzer=None, rules=RuleEngine(rule_set),
                  judge=judge and ComplianceJudge(judge), segments=None, sink=sink,
                  cost_policy=CostPolicy(pricing={"fake-judge": ModelPricing("x", 1, 1)}))
    f.reassess(second_borrower(), budget or TenantBudget("t", 1_000), after(FIRST_BORROWER))
    return sink.saved[0]


def test_the_judge_gets_both_parts_and_is_told_the_link_may_be_wrong():
    judge = FakeJudgeProvider(responses=[{**VERDICT, "verdict": "not_a_violation"}])
    assert review_linked(judge) == [], "two borrowers, so nobody was told anything"
    prompt, = judge.prompts
    assert "THE LINK BETWEEN THE PARTS MAY BE WRONG" in prompt
    assert "[earlier record] BORROWER: Wrong number" in prompt
    assert "AGENT: " + COMPLIANT_OPENING.split(".")[0] in prompt and "outstanding" in prompt


def test_a_linked_finding_goes_to_the_judge_even_if_the_tenant_does_not_judge_that_rule():
    judge = FakeJudgeProvider(responses=[{
        **VERDICT, "verdict": "upheld", "evidence_span_ms": [15_000, 17_000],
        "evidence_text": "His outstanding"}])
    found, = review_linked(judge, judge_rules=False)
    assert found.tier == 2 and found.cross_record and not found.needs_review


def test_a_judge_that_quotes_the_earlier_recording_does_not_move_the_evidence_there():
    judge = FakeJudgeProvider(responses=[{
        **VERDICT, "verdict": "upheld", "evidence_span_ms": [0, 2_000],
        "evidence_text": "Is that Mr Kumar?"}])
    found, = review_linked(judge)
    assert found.tier == 2 and found.span_start_ms > 2_000
    assert "loan account" in found.evidence_text


class NoAnswer(FakeJudgeProvider):
    def judge(self, prompt):
        raise RuntimeError("provider unavailable")


@pytest.mark.parametrize("judge, budget", [
    (None, None),
    (NoAnswer(), None),
    (FakeJudgeProvider(responses=[{"verdict": "maybe"}]), None),
    (FakeJudgeProvider(responses=[{**VERDICT, "verdict": "inconclusive"}]), None),
    (FakeJudgeProvider(), TenantBudget("t", None, kill_switch=True)),
    (FakeJudgeProvider(), TenantBudget("t", 100, spent_paise=100)),
], ids=["none configured", "down", "unusable", "inconclusive", "kill switch", "no budget"])
def test_without_a_verdict_a_linked_finding_is_kept_as_needing_review(judge, budget):
    found, = review_linked(judge, budget=budget)
    assert (found.rule_id, found.tier, found.needs_review) == ("third_party_disclosure", 1, True)


# ------------------------------------------- the rules again, knowing more than before


def rerun(transcript, conversation, *stored, judge=None):
    sink = Sink()
    f = Finalizer(asr=None, analyzer=None, rules=RuleEngine(load_default_rule_set()),
                  judge=judge and ComplianceJudge(judge), segments=None, sink=sink,
                  cost_policy=CostPolicy(pricing={"fake-judge": ModelPricing("x", 1, 1)}))
    f.reassess(transcript, TenantBudget("t", 1_000), conversation, stored)
    findings, skipped = sink.saved
    return ([f.rule_id for f in findings], [f.rule_id for f in sink.kept],
            {s.rule_id: s.reason for s in skipped})


def test_a_finding_the_fuller_conversation_disproves_is_withdrawn(engine):
    # With only the agent's side of part one, the opening seemed to end before the agent
    # introduced themselves. The borrower's side shows that nobody had answered until later.
    p1 = record(n=[(1_000, "Hello sir")], f=[(14_000, "Hello")], ms=15_000)
    p2 = record(n=[(0, "One minute"), (20_000, COMPLIANT_OPENING)], f=[(25_000, "Yes")],
                ms=45_000, at=T0 + timedelta(seconds=40))
    half = replace(p1, channels={Channel.NEAR: p1.near})
    found = next(f for f in engine.assess(p2, after(half)).findings
                 if f.rule_id == "missing_identification")

    assert rerun(p2, after(p1), StoredFlag(found))[:2] == ([], [])
    # A person has acted on it, so it is theirs to settle.
    assert rerun(p2, after(p1), StoredFlag(found, touched=True))[:2] == (
        [], ["missing_identification"])
    # Part one cannot be read any more. That is no reason to take the finding back, and the
    # rule was assessed.
    _, kept, skipped = rerun(p2, Conversation(broken="predecessor_unavailable"),
                             StoredFlag(found))
    assert kept == ["missing_identification"]
    assert "missing_identification" not in skipped and "no_purpose_disclosure" in skipped


def test_what_the_judge_said_about_this_record_alone_is_not_asked_again():
    p1 = record(n=[(0, COMPLIANT_OPENING)], f=[(500, "Hello")], ms=75_000)
    p2 = record(n=[(0, "We will file a police case against you")], f=[(5_000, "What")],
                at=T0 + timedelta(seconds=90))
    judge = FakeJudgeProvider()
    # No flag was stored: the judge saw it, and dismissed it.
    assert rerun(p2, after(p1), judge=judge)[:2] == ([], [])
    upheld = Finding("false_legal_threat", Severity.CRITICAL, 2, 0, 1_000, "a police case")
    # Found by sampling: no term list points at it.
    sampled = Finding("third_party_disclosure", Severity.CRITICAL, 2, 0, 1_000, "you")
    assert rerun(p2, after(p1), StoredFlag(upheld), StoredFlag(sampled), judge=judge)[:2] == (
        [], ["false_legal_threat", "third_party_disclosure"])
    assert judge.prompts == []


def test_the_judge_is_not_asked_about_a_link_it_cannot_be_shown():
    # No agent audio in part one, so the join has no agent channel, and the borrower
    # only spoke long before the window the judge is shown.
    judge = FakeJudgeProvider()
    p1 = record(f=[(0, "Hello")], ms=400_000)
    finding = Finding("excessive_interruption", Severity.LOW, 1, rationale="x",
                      cross_record=True)
    p2 = record(n=[(0, BLUNT)], f=[(3_000, "Yes")], at=T0 + timedelta(seconds=430))
    assert ComplianceJudge(judge).review(finding, p2, after(p1)) == (None, 0, 0)
    assert judge.prompts == []


def test_a_disclosure_in_part_one_is_not_filed_again_on_part_two(engine):
    p1 = record(n=[(9_000, DISCLOSURE)], f=[(0, DENIAL)], ms=30_000)
    p2 = record(n=[(0, "Thank you, goodbye")], f=[(3_000, "Bye")], at=T0 + timedelta(seconds=60))
    assert "third_party_disclosure" in fired(engine.assess(p1))
    assert "third_party_disclosure" not in fired(engine.assess(p2, after(p1)))


@pytest.mark.parametrize("why", ["predecessor_unavailable", "long_pause", "borrower_unclear"])
def test_a_breach_heard_in_the_parts_that_are_here_does_not_need_the_one_that_is_not(
        engine, why):
    # Part one is missing. The denial is in part two and the disclosure in part three, next
    # to each other: nothing in part one can put either of them out of the window, or
    # unsay it. The opening is another matter, and is not judged.
    p2 = record(n=[(0, "Is that Mr Kumar?")], f=[(3_000, DENIAL)], ms=20_000)
    p3 = record(n=[(2_000, DISCLOSURE)], f=[(12_000, "Okay")], at=T0 + timedelta(seconds=60))
    a = engine.assess(p3, after(p2, broken=why))
    hit, = a.findings
    assert hit.rule_id == "third_party_disclosure" and hit.needs_review
    assert reasons(a)["missing_identification"] == why


def test_a_disclosure_whose_part_one_is_missing_is_recorded_as_unassessed(engine):
    p2 = record(n=[(0, DISCLOSURE)], f=[(9_000, "Okay")])
    a = engine.assess(p2, Conversation(broken="predecessor_unavailable"))
    assert "third_party_disclosure" not in fired(a)
    assert reasons(a)["third_party_disclosure"] == "predecessor_unavailable"


# ------------------------------------------------- facts about the conversation


def test_a_call_that_runs_past_closing_time_was_placed_in_hours(engine):
    p1 = record(n=[(0, COMPLIANT_OPENING)], f=[(9_000, "Yes")], ms=60_000,
                at=datetime(2026, 9, 1, 13, 28, tzinfo=timezone.utc))   # 18:58 IST
    p2 = record(n=[(0, "So, shall we say Friday")], f=[(3_000, "Fine")],
                at=datetime(2026, 9, 1, 13, 31, tzinfo=timezone.utc))   # 19:01 IST
    assert "outside_call_hours" not in fired(engine.assess(p2, after(p1)))
    assert "outside_call_hours" in fired(engine.assess(p2)), "a new call at 19:01 is outside"


def test_calls_placed_out_of_hours_are_filed_once_per_conversation(engine):
    late = datetime(2026, 9, 1, 16, 30, tzinfo=timezone.utc)
    ringing = record(ms=20_000, at=late)
    p2 = record(n=[(0, COMPLIANT_OPENING)], f=[(9_000, "Yes")], at=late + timedelta(seconds=30))
    p3 = record(n=[(0, "So Friday then")], f=[(3_000, "Ok")], at=late + timedelta(seconds=120))
    assert not fired(engine.assess(ringing))
    hit = next(f for f in engine.assess(p2, after(ringing)).findings
               if f.rule_id == "outside_call_hours")
    assert "22:00" in hit.evidence_text
    assert "outside_call_hours" not in fired(engine.assess(p3, after(ringing, p2)))


def test_repeat_contact_uses_the_count_from_before_the_conversation(engine):
    ringing = record(ms=20_000)
    p2 = record(n=[(0, COMPLIANT_OPENING)], f=[(9_000, "Yes")], prior=9,
                at=T0 + timedelta(seconds=30))
    assert "repeat_contact" not in fired(engine.assess(p2, after(ringing, prior=3)))
    assert "repeat_contact" in fired(engine.assess(p2, after(ringing, prior=4)))


def test_interruptions_add_up_and_are_filed_where_they_cross_the_line(engine):
    say = dict(n=[(0, COMPLIANT_OPENING)], f=[(9_000, "Yes")])
    p1 = record(**say, interruptions=8)
    p2 = record(**say, interruptions=8, at=T0 + timedelta(seconds=90))
    p3 = record(**say, interruptions=8, at=T0 + timedelta(seconds=180))
    assert "excessive_interruption" not in fired(engine.assess(p1))
    assert "excessive_interruption" in fired(engine.assess(p2, after(p1)))
    assert "excessive_interruption" not in fired(engine.assess(p3, after(p1, p2)))


@pytest.mark.parametrize("before, count, why", [
    ([], None, "no_analysis"), ([8], None, "no_analysis"), ([None], 8, "no_analysis"),
    ([None], 13, None), ([13], None, "judged_on_earlier_record"), ([8], 2, None),
])
def test_interruptions_nobody_counted_are_not_reported_as_few(engine, before, count, why):
    say = dict(n=[(0, COMPLIANT_OPENING)], f=[(0, "Yes")])
    parts = [record(**say, interruptions=i) for i in before]
    a = engine.assess(record(**say, interruptions=count, at=T0 + timedelta(seconds=90)),
                      after(*parts))
    assert reasons(a).get("excessive_interruption") == why


def test_a_record_nobody_spoke_in_yields_no_findings_at_any_hour(engine):
    a = engine.assess(record(ms=45_000, prior=9,
                             at=datetime(2026, 9, 1, 20, 0, tzinfo=timezone.utc)))
    assert a.findings == []
    assert set(reasons(a).values()) == {"no_speech"}


# ------------------------------------------------------------ which rows may join


def row(call_id, link=None, *, at=0, ms=60_000, **kw):
    return replace(RecordRow(call_id, link, "agent-a", "dev-1",
                             T0 + timedelta(seconds=at), ms), **kw)


def test_a_chain_resolves_nearest_first():
    rows = [row("c", "b", at=200), row("b", "a", at=100), row("a")]
    accepted, broken = resolve(rows)
    assert [r.call_id for r in accepted] == ["b", "a"] and broken is None


def test_an_ordinary_call_has_no_history():
    assert resolve([row("a")]) == ([], None)


@pytest.mark.parametrize("bad", [
    dict(user_uid="agent-b"),                       # a colleague's call
    dict(device_id="dev-2"),                        # another desktop
    dict(started_at=T0 + timedelta(seconds=300)),   # not actually earlier
    dict(status="transcribing"),                    # not finished yet
    dict(status="failed"),
])
def test_a_link_that_does_not_check_out_is_never_joined(bad):
    rows = [row("b", "a", at=100), row("a", **bad)]
    assert resolve(rows) == ([], "predecessor_unavailable")


def test_a_link_to_a_record_that_never_arrived_is_incomplete_not_absent():
    assert resolve([row("b", "a", at=100)]) == ([], "predecessor_unavailable")


def test_a_cycle_ends():
    a, b = row("a", "b", at=0), row("b", "a", at=100)
    assert resolve([b, a, b, a])[1] == "predecessor_unavailable"


def test_the_dialers_own_ids_outrank_the_link():
    # A dialer that never lets go of the microphone links every call to the last one.
    for key in ("dialer_call_id", "account_ref"):
        rows = [row("b", "a", at=100, **{key: "2"}), row("a", **{key: "1"})]
        assert resolve(rows) == ([], None)


def test_a_record_that_names_nobody_does_not_join_two_borrowers():
    def joined(*accounts, **middle):
        """Accounts of the records, the current one first."""
        last = len(accounts) - 1
        rows = [row(str(i), None if i == last else str(i + 1), at=100 * (last - i),
                    account_ref=a, **(middle if i == 1 else {}))
                for i, a in enumerate(accounts)]
        accepted, broken = resolve(rows)
        return len(accepted), broken

    # The unnamed one may be the end of A's call or the start of B's.
    assert joined("B", None, "A") == (0, "borrower_unclear")
    assert joined("B", None, None, "A") == (0, "borrower_unclear")
    assert joined("B", "B", None, "A") == (1, "borrower_unclear")
    # Here nothing is unclear: B's record is next to A's.
    assert joined("B", None, "B", "A") == (2, None)
    assert joined(None, "B", "A") == (1, None)
    # Nor here, where everything that is known agrees.
    assert joined("B", None, "B") == (2, None)
    assert joined(None, None, "A") == (2, None)

    # The dialer's call id places a record that has no account.
    rows = [row("c", "b", at=200, account_ref="B", dialer_call_id="7"),
            row("b", "a", at=100, dialer_call_id="7"), row("a", account_ref="A")]
    accepted, broken = resolve(rows)
    assert [r.call_id for r in accepted] == ["b"] and broken is None


def test_after_a_long_pause_nobody_can_say_whether_it_is_the_same_call():
    pause = int(MAX_PAUSE.total_seconds())
    near_miss = [row("b", "a", at=60 + pause), row("a")]
    assert resolve(near_miss)[1] is None
    assert resolve([row("b", "a", at=61 + pause), row("a")]) == ([], "long_pause")


# ------------------------------------------------------------------ the models


def test_the_judge_sees_the_denial_and_knows_it_is_from_before():
    p1 = record(n=[(0, "Is that Mr Kumar?")], f=[(3_000, DENIAL)], ms=20_000)
    p2 = record(n=[(100_000, DISCLOSURE)], f=[(112_000, "Okay")], ms=130_000,
                at=T0 + timedelta(seconds=60))
    finding = Finding("third_party_disclosure", Severity.CRITICAL, 1, 100_000, 104_000, "x")
    prompt = ComplianceJudge(FakeJudgeProvider()).build_prompt(finding, p2, after(p1))
    assert "[earlier record] BORROWER: Wrong number" in prompt
    assert "[100000 ms] AGENT: His outstanding" in prompt
    assert "in several parts" in prompt
    assert "[-" not in prompt, "a negative time would be quoted back as evidence"
    alone = ComplianceJudge(FakeJudgeProvider()).build_prompt(finding, p2)
    assert "earlier record" not in alone


def test_the_analyser_gets_a_bounded_tail_of_what_came_before():
    p1 = record(n=[(0, "START " + "word " * 5_000 + "Friday then")], f=[(0, "Hello")],
                ms=2_100_000)
    p2 = record(n=[(0, "So five thousand on Friday")], f=[(3_000, "Yes")])
    prompt, truncated = CallAnalyzer(FakeAnalysisProvider()).build_prompt(p2, after(p1))
    before, current = prompt.split("Transcript:\n")
    assert "Friday then" in before and "START" not in before
    assert "five thousand" in current and "Friday then" not in current
    assert not truncated and len(prompt) < 12_000


# ------------------------------------------------------------------ the finalizer


class Audio:
    def __init__(self, near_audio, far_audio):
        self.audio = {Channel.NEAR: near_audio, Channel.FAR: far_audio}

    def channel_audio(self, call_id, ch):
        return self.audio[ch]


class Sink:
    def __init__(self):
        self.saved, self.status, self.transcript = None, None, None

    def save_transcript(self, _id, transcript):
        self.transcript = transcript

    def save_analysis(self, *a): pass

    def record_spend(self, *a): pass

    def save_findings(self, _id, version, findings, skipped=(), kept=()):
        self.saved = (findings, skipped)
        self.kept = list(kept)

    def set_status(self, _id, status):
        self.status = status


QUIET, LOUD = b"\x10\x00" * 16_000, b"\x00\x40" * 16_000


class CountingASR(FakeASR):
    asked = 0

    def transcribe(self, *a, **kw):
        self.asked += 1
        return super().transcribe(*a, **kw)


def finalizer(audio, *, text="", analysis=None):
    asr, sink = CountingASR(text=text), Sink()
    analysis = analysis or FakeAnalysisProvider()
    return asr, sink, analysis, Finalizer(
        asr=asr, analyzer=CallAnalyzer(analysis), rules=RuleEngine(load_default_rule_set()),
        judge=ComplianceJudge(FakeJudgeProvider()), segments=audio, sink=sink,
        cost_policy=CostPolicy(pricing={"fake-analysis": ModelPricing("fake-analysis", 1, 1)}))


def test_a_wrong_date_is_not_given_to_the_model_to_work_out_tomorrow_from():
    t = record(n=[(0, "Pay tomorrow")], f=[(0, "Yes")])
    analyzer = CallAnalyzer(FakeAnalysisProvider())
    assert T0.isoformat() in analyzer.build_prompt(t)[0]
    t.context.clock_wrong = True
    prompt = analyzer.build_prompt(t)[0]
    assert T0.isoformat() not in prompt and "started at: unknown" in prompt


def test_a_silent_call_costs_nothing_and_completes():
    asr, sink, model, f = finalizer(Audio(QUIET, QUIET), text="Thank you for watching")
    outcome = f.finalize(record(ms=60_000).context, TenantBudget("t", 1_000))
    assert (asr.asked, model.calls) == (0, 0)
    assert outcome.status == sink.status == "complete"
    findings, skipped = sink.saved
    assert findings == [] and {s.reason for s in skipped} == {"no_speech"}
    assert set(sink.transcript.channels) == {Channel.NEAR, Channel.FAR}


def test_ringing_is_transcribed_but_never_sent_to_a_model():
    asr, sink, model, f = finalizer(Audio(QUIET, LOUD), text="")
    outcome = f.finalize(record(ms=60_000).context, TenantBudget("t", 1_000))
    assert (asr.asked, model.calls, outcome.findings) == (1, 0, [])


def test_an_empty_side_and_an_unreadable_side_is_a_failure_not_a_silent_call():
    asr, sink, _, f = finalizer(Audio(LOUD, QUIET))

    def boom(*a, **kw):
        raise RuntimeError("provider unavailable")
    asr.transcribe = boom
    assert f.finalize(record().context, TenantBudget("t", 1_000)).status == "failed"
    assert sink.saved is None


def test_a_short_closing_part_of_a_long_call_is_analysed():
    text = "yes five thousand tomorrow morning"
    p1 = record(n=[(0, COMPLIANT_OPENING)], f=[(9_000, "Yes")], ms=240_000)
    ctx = record(ms=9_000, at=T0 + timedelta(seconds=270)).context
    _, _, model, f = finalizer(Audio(LOUD, LOUD), text=text)
    f.finalize(ctx, TenantBudget("t", 1_000), after(p1))
    assert model.calls == 1
    _, _, model, f = finalizer(Audio(LOUD, LOUD), text=text)
    f.finalize(replace(ctx), TenantBudget("t", 1_000))
    assert model.calls == 0, "nine seconds on their own are still under the floor"


# ------------------------------------------------------------------- coverage


def part(call_id, link=None, *, at=0, seconds=60, dialer=None):
    return CapturedCall("a1", T0 + timedelta(seconds=at), seconds * 1000, None, dialer,
                        call_id, link)


def cdr(at=0, seconds=300, dialer=None):
    return CdrCall("a1", T0 + timedelta(seconds=at), seconds * 1000, None, dialer)


def test_parts_of_one_dialled_call_are_one_captured_call_with_all_its_minutes():
    r = reconcile("t", T0.date(), [cdr(), cdr(at=600)],
                  [part("a", seconds=50), part("b", "a", at=80, seconds=50),
                   part("c", "b", at=160, seconds=80)])[0]
    assert (r.dialer_calls, r.captured_calls, r.captured_minutes) == (2, 1, 3)


def test_parts_that_share_a_dialer_id_do_not_count_the_call_twice():
    r = reconcile("t", T0.date(), [cdr(dialer="D"), cdr(at=30)],
                  [part("a", dialer="D"), part("b", "a", at=70, dialer="D")])[0]
    # The second dialler row, thirty seconds in, was never captured. Part one is
    # already spoken for and part two started too late to be it.
    assert (r.dialer_calls, r.captured_calls) == (2, 1)


def test_a_link_to_a_record_from_another_day_is_ignored():
    r = reconcile("t", T0.date(), [cdr()], [part("b", "a", seconds=120)])[0]
    assert (r.captured_calls, r.captured_minutes) == (1, 2)


def test_channel_transcripts_without_timings_can_only_excuse_the_agent(engine):
    p1 = record(f=[(0, "Hello")], ms=20_000)
    p1.channels[Channel.NEAR] = ChannelTranscript(Channel.NEAR, COMPLIANT_OPENING, [])
    p2 = record(n=[(0, BLUNT)], f=[(9_000, "Yes")], ms=300_000, at=T0 + timedelta(seconds=30))
    assert not fired(engine.assess(p2, after(p1))) & OPENING_RULES
