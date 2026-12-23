"""The finalize pipeline, and how it degrades.

The ordering assertions here are the point. Losing a summary is an inconvenience;
losing compliance coverage is a breach of what was sold, so the tests below pin the
rule that analysis failure must never stop tier-1 evaluation.
"""

from dataclasses import dataclass, field

import pytest

from conftest import COMPLIANT_OPENING, call, channel
from sentinel_pipeline.analysis import CallAnalyzer
from sentinel_pipeline.compliance.engine import RuleEngine, load_default_rule_set
from sentinel_pipeline.compliance.judge import ComplianceJudge
from sentinel_pipeline.cost import CostPolicy, ModelPricing, TenantBudget
from sentinel_pipeline.models import Analysis, Channel, Finding, Transcript
from sentinel_pipeline.providers import FakeAnalysisProvider, FakeASR, FakeJudgeProvider
from sentinel_pipeline.worker import Finalizer

CLEAN = (
    COMPLIANT_OPENING
    + " Can you pay Rs 15,000 by the fifteenth? Thank you, I have noted that."
)
THREATENING = COMPLIANT_OPENING + " If you do not pay we will file a police case against you."

PRICING = {
    "fake-analysis": ModelPricing("fake-analysis", 25_000, 125_000),
    "fake-judge": ModelPricing("fake-judge", 25_000, 125_000),
}


#: 10 ms of PCM16 with something on it. All zeroes would not reach the transcriber.
LOUD = b"\x00\x40" * 160


@dataclass
class FakeSegments:
    have_far: bool = True
    have_near: bool = True

    def channel_audio(self, call_id: str, channel_: Channel) -> bytes | None:
        if channel_ is Channel.FAR and not self.have_far:
            return None
        if channel_ is Channel.NEAR and not self.have_near:
            return None
        return LOUD


@dataclass
class FakeSink:
    transcripts: dict = field(default_factory=dict)
    analyses: dict = field(default_factory=dict)
    findings: dict = field(default_factory=dict)
    skipped: dict = field(default_factory=dict)
    statuses: list = field(default_factory=list)
    spend: list = field(default_factory=list)

    def save_transcript(self, call_id: str, transcript: Transcript) -> None:
        self.transcripts[call_id] = transcript

    def save_analysis(self, call_id: str, analysis: Analysis, cost_paise: int) -> None:
        self.analyses[call_id] = (analysis, cost_paise)

    def record_spend(self, call_id: str, purpose: str, model: str, input_tokens: int,
                     output_tokens: int, cost_paise: int | None) -> None:
        self.spend.append((purpose, model, input_tokens, output_tokens, cost_paise))

    def save_findings(self, call_id: str, rule_set_version: int, findings: list[Finding],
                      skipped=(), kept=()) -> None:
        self.findings[call_id] = (rule_set_version, findings)
        self.skipped[call_id] = list(skipped)

    def set_status(self, call_id: str, status: str) -> None:
        self.statuses.append(status)


class ExplodingASR:
    name, version = "boom", "1"

    def transcribe(self, audio, *, sample_rate, language_hint=None):
        raise RuntimeError("provider unavailable")


class ExplodingAnalysis:
    name, version = "boom", "1"

    def complete(self, prompt, *, max_output_tokens):
        raise RuntimeError("provider unavailable")


class ExplodingJudge:
    name, version = "fake-judge", "1"

    def judge(self, prompt):
        raise RuntimeError("provider unavailable")


def build(*, asr=None, analysis_provider=None, judge_provider=None, segments=None,
          policy=None) -> tuple[Finalizer, FakeSink]:
    sink = FakeSink()
    rules = RuleEngine(load_default_rule_set())
    analyzer = CallAnalyzer(analysis_provider) if analysis_provider is not None else None
    judge = ComplianceJudge(judge_provider) if judge_provider is not None else None
    return (
        Finalizer(
            asr=asr or FakeASR(text=CLEAN),
            analyzer=analyzer,
            rules=rules,
            judge=judge,
            segments=segments or FakeSegments(),
            sink=sink,
            cost_policy=policy or CostPolicy(pricing=PRICING),
        ),
        sink,
    )


def ctx(duration_ms=300_000):
    return call(duration_ms=duration_ms).context


def test_a_clean_call_completes_with_a_transcript_analysis_and_no_flags():
    f, sink = build(analysis_provider=FakeAnalysisProvider())
    budget = TenantBudget("t", 10_000_000)
    outcome = f.finalize(ctx(), budget)

    assert outcome.status == "complete"
    assert outcome.transcript is not None
    assert outcome.analysis is not None
    assert outcome.findings == []
    assert sink.statuses[-1] == "complete"
    assert budget.spent_paise > 0, "model spend must be recorded per call"


def test_a_threatening_call_is_flagged_and_judged():
    f, sink = build(asr=FakeASR(text=THREATENING),
                    analysis_provider=FakeAnalysisProvider(),
                    judge_provider=FakeJudgeProvider())
    outcome = f.finalize(ctx(), TenantBudget("t", 10_000_000))
    rule_ids = {x.rule_id for x in outcome.findings}
    assert "false_legal_threat" in rule_ids
    judged = next(x for x in outcome.findings if x.rule_id == "false_legal_threat")
    assert judged.tier == 2
    assert judged.evidence_text and judged.rationale


def test_analysis_failure_does_not_stop_compliance():
    # The rule that matters most in this file. Tier-1 rules run off the transcript,
    # cost nothing, and are what the customer is actually buying.
    f, sink = build(asr=FakeASR(text=THREATENING), analysis_provider=ExplodingAnalysis())
    outcome = f.finalize(ctx(), TenantBudget("t", 10_000_000))

    assert outcome.analysis is None
    assert "analysis provider failed" in outcome.notes
    assert {x.rule_id for x in outcome.findings} >= {"false_legal_threat"}
    assert outcome.status == "complete"


def test_asr_failure_fails_the_call():
    f, sink = build(asr=ExplodingASR(), analysis_provider=FakeAnalysisProvider())
    outcome = f.finalize(ctx(), TenantBudget("t", 10_000_000))
    assert outcome.status == "failed"
    assert sink.statuses[-1] == "failed"
    assert sink.transcripts == {}


def test_one_missing_channel_is_survivable():
    # A headset unplugged mid-call, or tier B suppression removing the far side.
    f, sink = build(asr=FakeASR(text=THREATENING),
                    analysis_provider=FakeAnalysisProvider(),
                    segments=FakeSegments(have_far=False))
    outcome = f.finalize(ctx(), TenantBudget("t", 10_000_000))
    assert outcome.status == "complete"
    assert Channel.FAR not in outcome.transcript.channels
    assert any("borrower channel" in n for n in outcome.notes)


def test_judge_failure_leaves_the_tier_one_finding_standing():
    # Dropping an unreviewed finding because the judge was unavailable would
    # silently reduce compliance coverage, which is the opposite of the product.
    f, sink = build(asr=FakeASR(text=THREATENING),
                    analysis_provider=FakeAnalysisProvider(),
                    judge_provider=ExplodingJudge())
    outcome = f.finalize(ctx(), TenantBudget("t", 10_000_000))
    kept = next(x for x in outcome.findings if x.rule_id == "false_legal_threat")
    assert kept.tier == 1
    assert outcome.status == "complete"


def test_an_unusable_verdict_leaves_the_finding_and_says_so():
    provider = FakeJudgeProvider(responses=[{
        "verdict": "upheld", "rule_id": "false_legal_threat", "confidence": 0.9,
        "rationale": "The agent asserted a criminal consequence with no lawful basis.",
    }])  # upheld with no evidence: rejected by the schema
    f, sink = build(asr=FakeASR(text=THREATENING),
                    analysis_provider=FakeAnalysisProvider(), judge_provider=provider)
    outcome = f.finalize(ctx(), TenantBudget("t", 10_000_000))
    assert any("unusable verdict" in n for n in outcome.notes)
    assert next(x for x in outcome.findings if x.rule_id == "false_legal_threat").tier == 1


def test_a_short_call_is_not_analysed_but_is_still_evaluated():
    f, sink = build(asr=FakeASR(text=THREATENING), analysis_provider=FakeAnalysisProvider())
    budget = TenantBudget("t", 10_000_000)
    outcome = f.finalize(ctx(duration_ms=9_000), budget)
    assert outcome.analysis is None
    assert any("shorter than" in n for n in outcome.notes)
    assert budget.spent_paise == 0
    assert {x.rule_id for x in outcome.findings} >= {"false_legal_threat"}


def test_the_kill_switch_leaves_compliance_running():
    f, sink = build(asr=FakeASR(text=THREATENING),
                    analysis_provider=FakeAnalysisProvider(),
                    judge_provider=FakeJudgeProvider())
    budget = TenantBudget("t", None, kill_switch=True)
    outcome = f.finalize(ctx(), budget)
    assert outcome.analysis is None
    assert budget.spent_paise == 0
    assert {x.rule_id for x in outcome.findings} >= {"false_legal_threat"}
    assert all(x.tier == 1 for x in outcome.findings)


def test_the_interruption_count_from_analysis_reaches_the_rules():
    provider = FakeAnalysisProvider()
    payload = provider._derive("Rs 15,000")
    payload["interruptions"] = 40
    provider.responses = [payload]
    f, sink = build(analysis_provider=provider)
    outcome = f.finalize(ctx(), TenantBudget("t", 10_000_000))
    assert "excessive_interruption" in {x.rule_id for x in outcome.findings}


def test_an_unpriced_model_is_reported_rather_than_recorded_as_free():
    f, sink = build(analysis_provider=FakeAnalysisProvider(),
                    policy=CostPolicy(pricing={}))
    budget = TenantBudget("t", 10_000_000)
    outcome = f.finalize(ctx(), budget)
    assert any("no pricing configured" in n for n in outcome.notes)
    assert budget.spent_paise == 0


def test_findings_reach_the_sink_with_the_rule_set_version():
    f, sink = build(asr=FakeASR(text=THREATENING), analysis_provider=FakeAnalysisProvider())
    outcome = f.finalize(ctx(), TenantBudget("t", 10_000_000))
    version, findings = sink.findings[outcome.call_id]
    assert version == 1, "a flag must be traceable to the rule text that raised it"
    assert findings == outcome.findings


# ------------------------------------------------- what the models cost


def test_every_model_call_is_written_down_with_its_cost():
    f, sink = build(asr=FakeASR(text=THREATENING), analysis_provider=FakeAnalysisProvider(),
                    judge_provider=FakeJudgeProvider())
    budget = TenantBudget("t", 10_000_000, spent_paise=500)
    outcome = f.finalize(ctx(), budget)
    assert [s[0] for s in sink.spend] == ["analysis", "judge"]
    costs = [s[4] for s in sink.spend]
    assert all(isinstance(c, int) and c > 0 for c in costs)
    assert outcome.cost_paise == sum(costs), "this call, not the tenant's month"
    assert budget.spent_paise == 500 + sum(costs)


def test_a_rejected_answer_was_still_paid_for():
    f, sink = build(analysis_provider=FakeAnalysisProvider(responses=[{}, {}]))
    outcome = f.finalize(ctx(), TenantBudget("t", 10_000_000))
    assert outcome.analysis is None
    (purpose, _, tokens_in, _, paise), = sink.spend
    prompt = len(f.analyzer.build_prompt(outcome.transcript)[0]) // 4
    assert purpose == "analysis" and paise > 0 and tokens_in > 2 * prompt - 2, "two attempts"


def test_an_unpriced_judge_leaves_its_tokens_and_no_price():
    f, sink = build(asr=FakeASR(text=THREATENING), judge_provider=FakeJudgeProvider(),
                    policy=CostPolicy(pricing={}))
    outcome = f.finalize(ctx(), TenantBudget("t", 10_000_000))
    (_, _, tokens_in, _, paise), = sink.spend
    assert tokens_in > 0 and paise is None
    assert any("no pricing configured" in n for n in outcome.notes)


# ------------------------------------------------- the judge's sample

COERCIVE = CLEAN + " Your neighbours will hear about this if you wait."
QUOTE = "your neighbours will hear about this"


def sampled(judge, *, text=COERCIVE, pct=100.0, budget=None):
    f, sink = build(asr=FakeASR(text=text), judge_provider=judge)
    f.rules.rule_set.judge_sample_pct = pct
    f.segments.have_far = False
    return f.finalize(ctx(), budget or TenantBudget("t", 10_000_000)), sink


def upholding(rule_id, quote):
    """Upholds one rule and clears the others, as a judge reading the call would."""
    class Judge(FakeJudgeProvider):
        def judge(self, prompt):
            hit = f"Rule under review: {rule_id}\n" in prompt
            asked = prompt.split("Rule under review: ")[1].split("\n")[0]
            self.responses = [{
                "verdict": "upheld" if hit else "not_a_violation", "rule_id": asked,
                "confidence": 0.8, "rationale": "What the agent said decides this either way.",
                **({"evidence_span_ms": [0, 1], "evidence_text": quote} if hit else {})}]
            return super().judge(prompt)
    return Judge()


def test_a_sampled_call_is_judged_on_what_no_term_list_caught():
    judge = upholding("abusive_language", QUOTE)
    outcome, sink = sampled(judge)
    found, = outcome.findings
    assert (found.rule_id, found.tier, found.severity.value) == ("abusive_language", 2, "critical")
    said = next(w for w in outcome.transcript.near.words if w.text == "Your")
    assert found.span_start_ms == said.start_ms, "where it was said, not where the model put it"
    # One per rule the tenant judges, except disclosure to a third party: that rests on
    # what the far side said, and this call has no far side to read.
    assert len(judge.prompts) == 4 == len(sink.spend)
    assert not any("review: third_party_disclosure" in p for p in judge.prompts)


def test_a_call_outside_the_sample_is_not_judged():
    judge = FakeJudgeProvider()
    outcome, _ = sampled(judge, pct=0.0)
    assert outcome.findings == [] and judge.prompts == []


def test_a_sampled_verdict_that_quotes_words_nobody_said_is_dropped():
    # The default fake upholds everything and quotes a threat. On a clean call that is a
    # model inventing evidence, with no tier-1 hit to have pointed at the words.
    outcome, _ = sampled(FakeJudgeProvider(), text=CLEAN)
    assert outcome.findings == []
    assert any("did not say" in n for n in outcome.notes)


def test_the_sample_stops_first_when_the_budget_runs_low():
    judge = FakeJudgeProvider()
    outcome, _ = sampled(judge, budget=TenantBudget("t", 1_000, spent_paise=950))
    assert judge.prompts == [] and any("judging flagged calls only" in n for n in outcome.notes)


def test_a_judge_that_is_down_adds_nothing_to_a_sampled_call():
    outcome, _ = sampled(ExplodingJudge())
    assert outcome.findings == [] and outcome.status == "complete"


# ------------------------------------------------- coverage reconciliation

from datetime import date, datetime, timedelta, timezone  # noqa: E402

from sentinel_pipeline.coverage import CapturedCall, CdrCall, reconcile  # noqa: E402

DAY = date(2026, 9, 1)


def _at(minute: int) -> datetime:
    return datetime(2026, 9, 1, 10, minute, tzinfo=timezone.utc)


def test_full_coverage_matches_every_call():
    cdr = [CdrCall("a1", _at(0), 300_000), CdrCall("a1", _at(10), 120_000)]
    captured = [CapturedCall("a1", _at(0), 300_000), CapturedCall("a1", _at(10), 120_000)]
    rows = reconcile("t", DAY, cdr, captured)
    assert len(rows) == 1
    assert rows[0].pct == 100.0
    assert rows[0].gap_reason is None


def test_ring_time_does_not_break_the_match():
    # The dialer stamps when it dials; we stamp when speech is confirmed, after
    # ringing. Without a tolerance every single call would read as uncaptured.
    cdr = [CdrCall("a1", _at(0), 300_000)]
    captured = [CapturedCall("a1", _at(0) + timedelta(seconds=18), 282_000)]
    assert reconcile("t", DAY, cdr, captured)[0].captured_calls == 1


def test_a_call_far_outside_the_window_is_not_matched():
    cdr = [CdrCall("a1", _at(0), 300_000)]
    captured = [CapturedCall("a1", _at(5), 300_000)]
    assert reconcile("t", DAY, cdr, captured)[0].captured_calls == 0


def test_a_dialer_call_id_matches_even_when_the_clocks_disagree():
    cdr = [CdrCall("a1", _at(0), 300_000, dialer_call_id="D-1")]
    captured = [CapturedCall("a1", _at(45), 300_000, dialer_call_id="D-1")]
    assert reconcile("t", DAY, cdr, captured)[0].captured_calls == 1


def test_an_agent_who_captured_nothing_gets_an_actionable_reason():
    cdr = [CdrCall("a1", _at(i), 60_000) for i in range(0, 40, 10)]
    rows = reconcile("t", DAY, cdr, [])
    assert rows[0].pct == 0.0
    assert "signed in" in rows[0].gap_reason


def test_partial_coverage_points_at_the_device_events():
    cdr = [CdrCall("a1", _at(i * 5), 60_000) for i in range(10)]
    captured = [CapturedCall("a1", _at(i * 5), 60_000) for i in range(5)]
    rows = reconcile("t", DAY, cdr, captured)
    assert rows[0].pct == 50.0
    assert "device events" in rows[0].gap_reason


def test_agents_are_reported_separately():
    # agent_for maps the dialer's agent id to the Firebase uid our own rows carry;
    # the two identifier spaces are different and the mapping only goes one way.
    cdr = [CdrCall("a1", _at(0), 60_000), CdrCall("a2", _at(0), 60_000)]
    captured = [CapturedCall("uid-1", _at(0), 60_000)]
    rows = reconcile("t", DAY, cdr, captured, agent_for={"a1": "uid-1", "a2": "uid-2"})
    assert [r.user_uid for r in rows] == ["uid-1", "uid-2"]
    assert rows[0].pct == 100.0 and rows[1].pct == 0.0


def test_one_captured_call_cannot_satisfy_two_cdr_rows():
    cdr = [CdrCall("a1", _at(0), 60_000), CdrCall("a1", _at(0), 60_000)]
    captured = [CapturedCall("a1", _at(0), 60_000)]
    assert reconcile("t", DAY, cdr, captured)[0].captured_calls == 1
