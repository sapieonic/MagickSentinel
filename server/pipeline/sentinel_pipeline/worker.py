"""The finalize pipeline: ASR → analysis → compliance, for one call.

Written as a pure orchestration function over injected interfaces rather than a
long-running consumer, so the whole sequence — including the order in which failures
degrade — is testable without NATS, Postgres or a model provider.
:mod:`sentinel_pipeline.consumer` wraps it in the JetStream loop.

The degradation order matters and is the reason this is one function rather than
three independent subscribers:

* ASR failing means there is nothing to analyse or judge; the call is marked failed.
* Analysis failing must **not** stop compliance. Tier-1 rules run off the transcript
  and are the thing the bank is being shown; losing a summary is an inconvenience,
  losing compliance coverage is a breach of what was sold.
* The judge failing leaves the tier-1 findings standing, unreviewed. Those that rest on
  two linked recordings are marked as needing review (:attr:`Finding.needs_review`).

That order is also what the trace tree records. One span per finalize with a child
span per stage, and a stage that degraded is marked ``ERROR`` on its own span while
the finalize span above it still ends ``OK`` — because from the product's point of
view the call *did* complete: it has compliance findings, it just has no summary.
Swallowing that distinction is how "analysis has been broken for three days" becomes
invisible. Concrete implementations of the two interfaces below live in
:mod:`sentinel_pipeline.persistence`; :mod:`sentinel_pipeline.telemetry` is a no-op
unless a collector is configured, so nothing here depends on one.
"""

from __future__ import annotations

import logging
import time
from dataclasses import dataclass, field
from typing import Callable, Collection, Protocol, Sequence

from . import telemetry
from .analysis import CallAnalyzer, SchemaViolation
from .compliance.engine import Assessment, RuleEngine
from .compliance.judge import (
    SAMPLED_RULES,
    ComplianceJudge,
    JudgeVerdict,
    escalate,
    in_sample,
    this_record_only,
)
from .conversation import PREDECESSOR_UNAVAILABLE, Conversation, SkippedRule, word_count
from .cost import CostPolicy, TenantBudget
from .models import (
    Analysis,
    CallContext,
    Channel,
    ChannelTranscript,
    Finding,
    StoredFlag,
    Transcript,
)

log = logging.getLogger(__name__)


#: A transcript shorter than this is an unanswered ring or a "hello?" into silence.
#: There is nothing in it to summarise, and a model asked to anyway will invent it.
MIN_ANALYSABLE_WORDS = 4

#: Peak sample value (of 32767) at or below which a channel holds no sound at all: a
#: muted microphone, or speakers playing nothing. Far below the noise floor of any
#: real call. Such audio is not sent to a transcriber, because several of them answer
#: silence with a fluent sentence nobody said.
SILENCE_PEAK = 64


def _is_silent(audio: bytes) -> bool:
    samples = memoryview(audio)[: len(audio) // 2 * 2].cast("h")
    # A second at a time, so an ordinary call is settled by its first few.
    for start in range(0, len(samples), 16_000):
        chunk = samples[start:start + 16_000]
        if max(chunk) > SILENCE_PEAK or min(chunk) < -SILENCE_PEAK:
            return False
    return True


def _elapsed_ms(started: float) -> float:
    return (time.perf_counter() - started) * 1000.0


class SegmentSource(Protocol):
    """Fetches a call's stored audio, one channel at a time.

    Segments marked ``foreign`` — tier B loopback captured while the calling
    application was not playing — are stored but MUST NOT be transcribed. Filtering happens
    in the implementation of this interface so there is exactly one place to get it
    wrong.
    """

    def channel_audio(self, call_id: str, channel: Channel) -> bytes | None:
        ...


class Sink(Protocol):
    """Persists the results."""

    def save_transcript(self, call_id: str, transcript: Transcript) -> None: ...
    def save_analysis(self, call_id: str, analysis: Analysis, cost_paise: int) -> None: ...
    def record_spend(self, call_id: str, purpose: str, model: str, input_tokens: int,
                     output_tokens: int, cost_paise: int | None) -> None: ...
    def save_findings(self, call_id: str, rule_set_version: int, findings: list[Finding],
                      skipped: Sequence[SkippedRule] = (),
                      kept: Sequence[Finding] = ()) -> None:
        """Replace what an earlier run found, except ``kept``, which stays as it is."""

    def set_status(self, call_id: str, status: str) -> None: ...


@dataclass
class Outcome:
    call_id: str
    status: str
    transcript: Transcript | None = None
    analysis: Analysis | None = None
    findings: list[Finding] = field(default_factory=list)
    #: Rules that could not be assessed on this record. Not the same as passing them.
    skipped: list[SkippedRule] = field(default_factory=list)
    #: What the models charged for this run over this call.
    cost_paise: int = 0
    #: A channel has audio that the transcriber failed on this time.
    unread: bool = False
    notes: list[str] = field(default_factory=list)


@dataclass
class Finalizer:
    asr: object                 # BatchASR
    analyzer: CallAnalyzer | None
    rules: RuleEngine
    judge: ComplianceJudge | None
    segments: SegmentSource
    sink: Sink
    cost_policy: CostPolicy
    #: What an earlier run over this call saved, if there was one.
    stored: Callable[[CallContext], Transcript | None] = lambda _ctx: None

    def finalize(self, ctx: CallContext, budget: TenantBudget,
                 conversation: Conversation | None = None) -> Outcome:
        """Finalize one call, under one span.

        The span wrapper is separate from the body so the orchestration below stays
        exactly as readable as it was before there was any telemetry: nothing in
        ``_finalize`` branches on whether a collector exists.
        """
        started = time.perf_counter()
        with telemetry.span("finalize", tenant_id=ctx.tenant_id, call_id=ctx.call_id,
                            language=ctx.language) as root:
            outcome = self._finalize(ctx, budget, conversation or Conversation(), root)
            root.set(status=outcome.status, findings=len(outcome.findings))
        telemetry.record_finalize(outcome.status, _elapsed_ms(started),
                                  tenant_id=ctx.tenant_id)
        return outcome

    def reassess(self, transcript: Transcript, budget: TenantBudget,
                 conversation: Conversation, stored: Sequence[StoredFlag] = ()) -> Outcome:
        """Run the rules again over a stored transcript, when more is known about the
        earlier part of the conversation than when its flags in ``stored`` were filed.

        No transcription and no analysis: neither depends on what came before. A finding
        that the fuller conversation no longer supports is withdrawn; :meth:`_stands` has
        the ones that are not the pipeline's to withdraw or to file again.
        """
        outcome = Outcome(call_id=transcript.context.call_id, status="complete",
                          transcript=transcript)
        assessment = self.rules.assess(transcript, conversation)
        fired = {f.rule_id for f in assessment.findings}
        kept = [s.finding for s in stored if self._stands(s, fired, conversation)]
        settled = {f.rule_id for f in kept} | {
            r.rule_id for r in self.rules.rule_set.rules
            if not self.rules.depends_on_conversation(r.rule_id)}
        assessment.findings = [f for f in assessment.findings if f.rule_id not in settled]
        assessment.skipped = [s for s in assessment.skipped
                              if s.rule_id not in {f.rule_id for f in kept}]
        self._apply_rules(transcript, conversation, budget, outcome, assessment, settled, kept)
        outcome.findings = outcome.findings + kept
        return outcome

    def _stands(self, flag: StoredFlag, fired: set[str], conversation: Conversation) -> bool:
        """Whether a flag from an earlier run is left alone, and its rule with it."""
        finding = flag.finding
        if flag.touched or not self.rules.depends_on_conversation(finding.rule_id):
            return True
        if finding.rule_id in fired:
            # The judge has upheld it. Asking again could only lose that to an outage.
            return finding.tier == 2
        if conversation.broken == PREDECESSOR_UNAVAILABLE:
            # Knowing less than before, for now or for good, disproves nothing.
            return True
        # Found by sampling, on this record alone, which has not changed.
        return (finding.tier == 2 and not finding.cross_record
                and finding.rule_id in SAMPLED_RULES)

    def _finalize(self, ctx: CallContext, budget: TenantBudget, conversation: Conversation,
                  root: telemetry.Span) -> Outcome:
        outcome = Outcome(call_id=ctx.call_id, status="transcribing")

        transcript = self._transcribe(ctx, outcome)
        if transcript is None:
            self.sink.set_status(ctx.call_id, "failed")
            outcome.status = "failed"
            # The only failure that stops the call, and therefore the only one that
            # makes the finalize span itself an error.
            root.degraded("no audio could be transcribed")
            return outcome
        outcome.transcript = transcript
        self.sink.save_transcript(ctx.call_id, transcript)

        # The floor is about conversations: twelve seconds that close a four-minute
        # negotiation ("yes, five thousand, tomorrow") are the part that matters.
        decision = self.cost_policy.decide(
            budget, conversation.earlier_ms + ctx.duration_ms, tier1_hit=False
        )
        self.sink.set_status(ctx.call_id, "analyzing")

        if word_count(transcript) < MIN_ANALYSABLE_WORDS:
            outcome.notes.append("analysis skipped: too little speech")
        elif decision.analyse and self.analyzer is not None:
            outcome.analysis = self._analyse(transcript, conversation, outcome, budget)
            if outcome.analysis is not None:
                # The rules need the interruption count, which only the analysis
                # produces, so the context is enriched before tier 1 runs.
                ctx.interruptions = outcome.analysis.interruptions
        else:
            outcome.notes.append(f"analysis skipped: {decision.reason}")

        self._apply_rules(transcript, conversation, budget, outcome,
                          self.rules.assess(transcript, conversation))
        self.sink.set_status(ctx.call_id, "complete")
        outcome.status = "complete"
        return outcome

    # ------------------------------------------------------------------ steps

    def _apply_rules(self, transcript: Transcript, conversation: Conversation,
                     budget: TenantBudget, outcome: Outcome, assessment: Assessment,
                     settled: Collection[str] = (), kept: Sequence[Finding] = ()) -> None:
        """Judge and save. Nothing is asked or filed about the rules in ``settled``."""
        ctx = transcript.context
        findings = outcome.findings = assessment.findings
        outcome.skipped = assessment.skipped

        to_review = escalate(findings, self.rules.rule_set.judge_rules())
        # Re-decide with the tier-1 result in hand: past 90% of budget the flagged
        # calls still get judged even though the random sample does not.
        judge_decision = self.cost_policy.decide(
            budget, conversation.earlier_ms + ctx.duration_ms, tier1_hit=bool(to_review))
        if to_review or in_sample(ctx.call_id, self.rules.rule_set.judge_sample_pct):
            if self.judge is None:
                outcome.notes.append("judge skipped: none configured")
            elif not judge_decision.judge:
                outcome.notes.append(f"judge skipped: {judge_decision.reason}")
            else:
                judged = (self._review(to_review, transcript, conversation, outcome, budget)
                          if to_review
                          else self._sample(transcript, conversation, outcome, budget,
                                            settled))
                untouched = [f for f in findings if f not in to_review]
                outcome.findings = sorted(
                    judged + untouched,
                    key=lambda f: (-f.severity.rank, f.span_start_ms or 0))
        if unproven := [f.rule_id for f in outcome.findings if f.needs_review]:
            outcome.notes.append("needs review, rests on two linked recordings: "
                                 + ", ".join(unproven))

        self.sink.save_findings(ctx.call_id, self.rules.rule_set.version,
                                outcome.findings, outcome.skipped, kept)

    def _transcribe(self, ctx: CallContext, outcome: Outcome) -> Transcript | None:
        transcript = Transcript(context=ctx)
        provider = str(getattr(self.asr, "name", "unknown"))
        failed: set[Channel] = set()
        for channel in (Channel.FAR, Channel.NEAR):
            # A separate span from the transcription itself: object-storage latency
            # and provider latency are different problems with different owners, and
            # a finalize that is slow because S3 is slow looks identical to one that
            # is slow because the model is, until you can see the two apart.
            with telemetry.span("segments.fetch", tenant_id=ctx.tenant_id,
                                call_id=ctx.call_id, channel=int(channel)) as fetch_span:
                fetch_started = time.perf_counter()
                audio = self.segments.channel_audio(ctx.call_id, channel)
                # How much audio came back, as milliseconds rather than bytes:
                # 16 kHz mono PCM16 is 32 bytes per millisecond, and "this channel
                # returned four minutes when the call ran twelve" is a diagnosis
                # where a byte count is a puzzle.
                fetch_span.set(audio_ms=len(audio) // 32 if audio else 0)
                telemetry.record_stage("segments.fetch", _elapsed_ms(fetch_started),
                                       status="ok" if audio else "empty",
                                       tenant_id=ctx.tenant_id, channel=int(channel))
            if not audio:
                # One channel missing is survivable and happens: a headset unplugged
                # mid-call, or tier B suppression removing everything on the far
                # side. Both channels missing is not.
                outcome.notes.append(f"no audio on the {channel.speaker} channel")
                continue
            if _is_silent(audio):
                transcript.channels[channel] = ChannelTranscript(
                    channel=channel, text="", language=ctx.language or "und",
                    provider="none", provider_version="1")
                outcome.notes.append(f"the {channel.speaker} channel is silent")
                continue
            with telemetry.span("asr", tenant_id=ctx.tenant_id, call_id=ctx.call_id,
                                channel=int(channel), provider=provider,
                                language=ctx.language) as asr_span:
                started = time.perf_counter()
                try:
                    # The hint is what routes the call. On a floor whose language the
                    # default provider cannot read, dropping it here would send the audio
                    # to that provider anyway and produce a clean-looking transcript with
                    # no flags on it — the exact failure registry.validate refuses at
                    # startup, reintroduced at run time.
                    result = self.asr.transcribe(audio, sample_rate=16_000,
                                                 language_hint=ctx.language)
                except Exception as exc:  # noqa: BLE001 - provider errors are opaque
                    # No call content in the log line: the exception message could
                    # contain a transcript fragment from a provider that echoes input.
                    # For the same reason the span records the exception *type* and
                    # not the message — see telemetry.Span.degraded.
                    log.error("asr failed", extra={"call_id": ctx.call_id,
                                                   "channel": int(channel),
                                                   "error_type": type(exc).__name__})
                    asr_span.degraded("asr provider failed", exc)
                    telemetry.record_asr(provider, _elapsed_ms(started), ok=False,
                                         tenant_id=ctx.tenant_id, channel=int(channel))
                    outcome.notes.append(f"asr failed on the {channel.speaker} channel")
                    failed.add(channel)
                    continue
                telemetry.record_asr(provider, _elapsed_ms(started), ok=True,
                                     tenant_id=ctx.tenant_id, channel=int(channel))
                # The provider that actually ran, which is not necessarily the one
                # this loop asked: a routed floor hands Tamil to a different adapter.
                asr_span.set(provider=result.provider)
            transcript.channels[channel] = result.to_channel_transcript(channel)
        if failed and (saved := self.stored(ctx)) is not None:
            # A run after the first. Losing a channel that was read before would delete
            # the findings that rest on it.
            transcript.channels = {**saved.channels, **transcript.channels}
            failed -= set(transcript.channels)
        outcome.unread = bool(failed)
        if not transcript.channels or (failed and not word_count(transcript)):
            # The second case: one side is empty and the other could not be read. That
            # is not a call nobody spoke on, and completing it would record it as one.
            return None
        return transcript

    def _analyse(self, transcript: Transcript, conversation: Conversation, outcome: Outcome,
                 budget: TenantBudget) -> Analysis | None:
        ctx = transcript.context
        provider = str(getattr(getattr(self.analyzer, "provider", None), "name", "unknown"))
        with telemetry.span("analysis", tenant_id=ctx.tenant_id, call_id=ctx.call_id,
                            provider=provider) as span_:
            started = time.perf_counter()
            analysis = self._analyse_once(transcript, conversation, outcome, budget, span_)
            telemetry.record_stage("analysis", _elapsed_ms(started),
                                   status="ok" if analysis is not None else "degraded",
                                   tenant_id=ctx.tenant_id)
            if analysis is not None:
                span_.set(model=analysis.model)
            return analysis

    def _analyse_once(self, transcript: Transcript, conversation: Conversation,
                      outcome: Outcome, budget: TenantBudget, span_: telemetry.Span) -> Analysis | None:
        try:
            analysis = self.analyzer.analyse(transcript, conversation)
        except SchemaViolation as exc:
            # Marked failed rather than persisted partially: half an analysis on a
            # compliance record is worse than a visible gap.
            log.error("analysis rejected by schema",
                      extra={"call_id": transcript.context.call_id, "errors": exc.errors[:3]})
            outcome.notes.append("analysis failed schema validation")
            # ERROR on this span, not on the finalize span above it: compliance is
            # still going to run, and marking the whole call failed here would hide
            # the calls that genuinely produced nothing.
            span_.degraded("analysis failed schema validation", exc)
            self._spend("analysis", str(getattr(self.analyzer.provider, "name", "unknown")),
                        exc.input_tokens, exc.output_tokens, outcome, budget,
                        transcript.context, span_)
            return None
        except Exception as exc:  # noqa: BLE001
            log.error("analysis failed", extra={"call_id": transcript.context.call_id,
                                                "error_type": type(exc).__name__})
            outcome.notes.append("analysis provider failed")
            span_.degraded("analysis provider failed", exc)
            return None

        paise = self._spend("analysis", analysis.model, analysis.input_tokens,
                            analysis.output_tokens, outcome, budget, transcript.context, span_)
        self.sink.save_analysis(transcript.context.call_id, analysis, paise)
        return analysis

    def _spend(self, purpose: str, model: str, in_tokens: int, out_tokens: int,
               outcome: Outcome, budget: TenantBudget, ctx: CallContext,
               span_: telemetry.Span) -> int:
        """Price model use and write it down where the budget reads it from."""
        if not (in_tokens or out_tokens):
            return 0
        try:
            paise = self.cost_policy.cost_paise(model, in_tokens, out_tokens)
        except KeyError:
            # An unpriced model must be loud: silently recording zero spend is how a
            # budget gets blown by a model nobody added to the pricing table. The
            # tokens are still stored, with no price, so it can be worked out later.
            log.error("no pricing configured", extra={"model": model})
            outcome.notes.append(f"model {model} has no pricing configured")
            span_.degraded("model has no pricing configured")
            self.sink.record_spend(ctx.call_id, purpose, model, in_tokens, out_tokens, None)
            return 0
        budget.record(paise)
        outcome.cost_paise += paise
        # Per-tenant spend, per model, as it happens. Without this the only record of
        # model spend is the provider's monthly invoice, which arrives a month after
        # the budget it blew (cost.py's alerts at 70% and 90% are what this feeds).
        telemetry.record_model_spend(paise, model=model, tenant_id=ctx.tenant_id)
        self.sink.record_spend(ctx.call_id, purpose, model, in_tokens, out_tokens, paise)
        return paise

    def _review(self, to_review: list[Finding], transcript: Transcript,
                conversation: Conversation, outcome: Outcome,
                budget: TenantBudget) -> list[Finding]:
        """Put tier-1 findings to the judge. Whatever it does not settle stays tier 1."""
        reviewed: list[Finding] = []
        ctx = transcript.context
        model = str(getattr(self.judge.provider, "name", "unknown"))

        # Escalation rate is escalations over reviews, computed by whatever reads the
        # metrics rather than here: a rate computed in-process goes wrong the moment a
        # worker restarts mid-call, and a rate above 1 in a compliance dashboard costs
        # more credibility than the number is worth.
        telemetry.record_judge_escalation(len(to_review), tenant_id=ctx.tenant_id,
                                          model=model)
        started = time.perf_counter()
        with telemetry.span("judge", tenant_id=ctx.tenant_id, call_id=ctx.call_id,
                            provider=model, findings=len(to_review)) as span_:
            for finding in to_review:
                # An unreviewed tier-1 finding still stands. Dropping it because the
                # judge was unavailable would silently reduce compliance coverage.
                verdict = self._ask(finding, transcript, conversation, outcome, budget,
                                    model, span_)
                applied = (finding if verdict is None
                           else self.judge.apply(finding, verdict, transcript))
                if applied is not None:
                    reviewed.append(applied)
        telemetry.record_stage("judge", _elapsed_ms(started), status="ok",
                               tenant_id=ctx.tenant_id)
        return reviewed

    def _sample(self, transcript: Transcript, conversation: Conversation, outcome: Outcome,
                budget: TenantBudget, settled: Collection[str]) -> list[Finding]:
        """Ask the judge about a call tier 1 had nothing to send it."""
        ctx = transcript.context
        questions = self.judge.sample_questions(
            self.rules.rule_set, transcript,
            {s.rule_id for s in outcome.skipped}.union(settled))
        if not questions:
            return []
        model = str(getattr(self.judge.provider, "name", "unknown"))
        found: list[Finding] = []
        started = time.perf_counter()
        with telemetry.span("judge", tenant_id=ctx.tenant_id, call_id=ctx.call_id,
                            provider=model, findings=0) as span_:
            for question in questions:
                verdict = self._ask(question, transcript, this_record_only(conversation),
                                    outcome, budget, model, span_)
                if verdict is None:
                    continue
                finding = self.judge.apply_sample(question, verdict, transcript)
                if finding is not None:
                    found.append(finding)
                elif verdict.upheld:
                    outcome.notes.append("judge quoted words the agent did not say, about "
                                         f"{question.rule_id}")
        outcome.notes.append("sampled for the judge")
        telemetry.record_stage("judge", _elapsed_ms(started), status="ok",
                               tenant_id=ctx.tenant_id)
        return found

    def _ask(self, finding: Finding, transcript: Transcript, conversation: Conversation,
             outcome: Outcome, budget: TenantBudget, model: str,
             span_: telemetry.Span) -> JudgeVerdict | None:
        """One question to the judge. ``None`` when there is no usable answer."""
        ctx = transcript.context
        try:
            verdict, in_tokens, out_tokens = self.judge.review(
                finding, transcript, conversation)
        except Exception as exc:  # noqa: BLE001
            log.error("judge failed", extra={"call_id": ctx.call_id,
                                             "rule_id": finding.rule_id,
                                             "error_type": type(exc).__name__})
            # An error on the judge span and not on the finalize span: any flag tier 1
            # raised survives, unreviewed.
            span_.degraded("judge provider failed", exc)
            telemetry.record_judge_review("failed", tenant_id=ctx.tenant_id,
                                          model=model, rule_id=finding.rule_id)
            return None
        self._spend("judge", model, in_tokens, out_tokens, outcome, budget, ctx, span_)
        if verdict is None:
            outcome.notes.append(f"judge returned an unusable verdict for {finding.rule_id}")
            label = "unusable"
        else:
            label = "dismissed" if verdict.verdict == "not_a_violation" else verdict.verdict
        telemetry.record_judge_review(label, tenant_id=ctx.tenant_id, model=model,
                                      rule_id=finding.rule_id)
        return verdict
