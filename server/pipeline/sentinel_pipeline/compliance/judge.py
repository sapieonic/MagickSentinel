"""Tier-2 LLM judge.

Runs on calls tier 1 flagged, plus a small random sample of everything else, so
coercive framing and misrepresentation that no term list catches still gets seen. It
also reviews every finding that rests on two linked recordings, whatever the tenant's
rule set says, because the link itself may be wrong.

The judge must return the transcript span it relied on. That is enforced here rather
than trusted: a verdict of ``upheld`` with no span is discarded, because a flag a
reviewer cannot trace to specific words is not usable as evidence with a bank.
"""

from __future__ import annotations

import hashlib
import json
import re
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Protocol

from jsonschema import Draft202012Validator

from ..conversation import PREDECESSOR_UNAVAILABLE, Conversation
from ..models import Finding, Severity, Transcript
from .engine import RuleSet, locate_quote

_SCHEMA_PATH = (
    Path(__file__).resolve().parents[4] / "contracts" / "schemas" / "judge.json"
)


def _validator() -> Draft202012Validator:
    with _SCHEMA_PATH.open(encoding="utf-8") as fh:
        return Draft202012Validator(json.load(fh))


@dataclass(frozen=True)
class JudgeVerdict:
    verdict: str
    rule_id: str
    confidence: float
    rationale: str
    evidence_span_ms: tuple[int, int] | None = None
    evidence_text: str | None = None

    @property
    def upheld(self) -> bool:
        return self.verdict == "upheld"


class JudgeProvider(Protocol):
    """The model call, isolated behind an interface.

    No provider SDK is imported outside :mod:`sentinel_pipeline.providers`; this is
    the seam.
    """

    name: str
    version: str

    def judge(self, prompt: str) -> tuple[dict, int, int]:
        """Return the parsed JSON verdict plus (input_tokens, output_tokens)."""


def in_sample(call_id: str, sample_pct: float) -> bool:
    """Whether a call tier 1 did not flag goes to the judge anyway.

    Sampling is deterministic in the call id rather than random, so a re-run of the
    pipeline over the same call reaches the same decision. A pipeline whose cost and
    output change when you replay it is impossible to reason about, and re-runs
    happen constantly during an ASR evaluation.
    """
    digest = hashlib.sha256(call_id.encode("utf-8")).digest()
    bucket = int.from_bytes(digest[:4], "big") % 10_000
    return bucket < sample_pct * 100


PROMPT_VERSION = "judge-v3"

PROMPT_TEMPLATE = """\
You are reviewing one debt collection call for compliance with RBI fair practices
and recovery agent guidelines in India.

The two speakers are on separate channels, so attribution is exact and not inferred:
- AGENT: the collections agent
- BORROWER: the person called

Rule under review: {rule_id}
Rule description: {rule_description}

Decide whether the AGENT violated this rule. Judge only what was actually said.
Do not infer intent from tone, and do not apply rules other than the one named.

A borrower being rude, angry or abusive is never a violation by the agent.
An agent accurately describing a lawful consequence is not a threat; an agent
asserting a consequence the lender cannot lawfully impose is.
{continuation}
Transcript:
{transcript}

Respond with JSON only, matching this shape:
{{"verdict": "upheld" | "not_a_violation" | "inconclusive",
  "rule_id": "{rule_id}",
  "confidence": 0.0-1.0,
  "rationale": "one paragraph referring to what was actually said",
  "evidence_span_ms": [start_ms, end_ms],
  "evidence_text": "the verbatim words you relied on"}}

If you uphold the violation you MUST supply evidence_span_ms and evidence_text
quoting the agent verbatim. A verdict with no traceable evidence will be discarded.
"""

CONTINUATION_NOTE = """
The recording of this conversation is in several parts. Lines marked [earlier record]
are from before this part began and are context only, for example that the person had
already said they were not the borrower. Judge what the AGENT said in this part, and
take your evidence from this part.
"""

LINK_NOTE = """
IMPORTANT: THE LINK BETWEEN THE PARTS MAY BE WRONG. The automatic check reached this
finding only by combining this part with the earlier one:
  {rationale}
The parts were linked because they were recorded a few minutes apart in the same calling
app. They can be two calls to two different people. Decide that first, from what is said:
greetings, names, amounts, and whether the talk carries on.
- Two different calls: answer "not_a_violation" and say why in the rationale.
- You cannot tell: answer "inconclusive".
- The same call: judge the rule over both parts. Say in the rationale what shows it is
  the same call. Where the violation is something the agent did not say, quote what they
  said instead, from this part.
"""

RULE_DESCRIPTIONS = {
    "abusive_language": "The agent used abusive, humiliating or demeaning language.",
    "threat_of_violence": "The agent threatened physical harm, or implied it.",
    "false_legal_threat": (
        "The agent claimed arrest, a police complaint, a criminal case or a warrant "
        "when a defaulted unsecured debt is a civil matter."
    ),
    "false_seizure_threat": (
        "The agent claimed property or a vehicle would be seized without describing a "
        "lawful process."
    ),
    "third_party_disclosure": (
        "The agent disclosed debt details to someone who had said they were not the "
        "borrower."
    ),
    "outside_call_hours": "The call was made outside the hours in which calling is allowed.",
    "missing_identification": (
        "The agent did not say their own name and the agency or lender they represent "
        "in the opening of the call."
    ),
    "no_purpose_disclosure": (
        "The agent did not say why they were calling in the opening of the call."
    ),
    "excessive_interruption": (
        "The agent kept speaking over the other party throughout the call."
    ),
}

#: What a sampled call is reviewed for. Only rules about words the agent said: the judge
#: can quote those, and they do not depend on the clock or on an earlier recording.
SAMPLED_RULES = ("abusive_language", "threat_of_violence", "false_legal_threat",
                 "false_seizure_threat", "third_party_disclosure")


class ComplianceJudge:
    """Runs the tier-2 review over one finding."""

    def __init__(self, provider: JudgeProvider, max_transcript_chars: int = 24_000):
        self.provider = provider
        self.max_transcript_chars = max_transcript_chars
        self._validator = _validator()

    def render_transcript(self, transcript: Transcript, around_ms: int | None = None) -> str:
        """Interleave the two channels into a readable, attributed script.

        When a span is known the transcript is centred on it, because sending the
        whole of a 20-minute call to judge one sentence costs tokens without
        improving the verdict.
        """
        turns: list[tuple[int, str, str]] = []
        for channel, ct in transcript.channels.items():
            speaker = "AGENT" if channel.speaker == "agent" else "BORROWER"
            if ct.words:
                for w in ct.words:
                    turns.append((w.start_ms, speaker, w.text))
            elif ct.text:
                turns.append((0, speaker, ct.text))
        turns.sort(key=lambda t: t[0])

        if around_ms is not None:
            # Further back than forward: the third-party rule fires up to 120 s after
            # the denial it depends on, and a judge who cannot see the denial will
            # overturn a correct finding.
            lo, hi = around_ms - 150_000, around_ms + 90_000
            windowed = [t for t in turns if lo <= t[0] <= hi]
            if windowed:
                turns = windowed

        lines: list[str] = []
        current: tuple[str, bool] | None = None
        buffer: list[str] = []
        start = 0

        def flush() -> None:
            if buffer:
                stamp = "[earlier record]" if start < 0 else f"[{start} ms]"
                lines.append(f"{stamp} {current[0]}: {' '.join(buffer)}")

        for t_ms, speaker, text in turns:
            if (speaker, t_ms < 0) != current:
                flush()
                current, buffer, start = (speaker, t_ms < 0), [], t_ms
            buffer.append(text)
        flush()

        rendered = "\n".join(lines)
        if len(rendered) > self.max_transcript_chars:
            # Truncate with a marker rather than dropping the call: a partial review
            # of a long call is still worth having, and the marker tells a reviewer
            # the judge did not see everything.
            rendered = rendered[: self.max_transcript_chars] + "\n[transcript truncated]"
        return rendered

    def build_prompt(self, finding: Finding, transcript: Transcript,
                     conversation: Conversation | None = None) -> str:
        continuation = ""
        around_ms = finding.span_start_ms
        if conversation is not None and conversation.is_continuation:
            continuation = CONTINUATION_NOTE
            if finding.cross_record:
                continuation += LINK_NOTE.format(rationale=finding.rationale)
                # With no span of its own, the join is what has to be looked at.
                around_ms = around_ms or 0
            if conversation.earlier:
                joined = conversation.joined(transcript)
                # A channel missing from an earlier record is missing from the join;
                # what this record holds of it still has to be in front of the judge.
                transcript = Transcript(transcript.context,
                                        {**transcript.channels, **joined.channels})
        return PROMPT_TEMPLATE.format(
            continuation=continuation,
            rule_id=finding.rule_id,
            rule_description=RULE_DESCRIPTIONS.get(finding.rule_id, finding.rule_id),
            transcript=self.render_transcript(transcript, around_ms),
        )

    def review(self, finding: Finding, transcript: Transcript,
               conversation: Conversation | None = None,
               ) -> tuple[JudgeVerdict | None, int, int]:
        """Judge one finding.

        Returns ``(verdict, input_tokens, output_tokens)``. The verdict is ``None``
        when the model's output does not satisfy the schema — which includes the
        case of upholding a violation without citing the words — so a malformed
        response can never become a flag on someone's record.
        """
        prompt = self.build_prompt(finding, transcript, conversation)
        if finding.cross_record and not _shows_both_parts(prompt):
            # Asking about a link the judge cannot see gets an answer about something
            # else. A person has to look.
            return None, 0, 0
        raw, in_tokens, out_tokens = self.provider.judge(prompt)

        errors = sorted(self._validator.iter_errors(raw), key=lambda e: e.path)
        if errors:
            return None, in_tokens, out_tokens
        if raw.get("rule_id") != finding.rule_id:
            # The judge answered about a different rule; that verdict cannot be
            # attached to this finding.
            return None, in_tokens, out_tokens

        span = raw.get("evidence_span_ms")
        return (
            JudgeVerdict(
                verdict=raw["verdict"],
                rule_id=raw["rule_id"],
                confidence=float(raw["confidence"]),
                rationale=raw["rationale"],
                evidence_span_ms=(int(span[0]), int(span[1])) if span else None,
                evidence_text=raw.get("evidence_text"),
            ),
            in_tokens,
            out_tokens,
        )

    def apply(self, finding: Finding, verdict: JudgeVerdict,
              transcript: Transcript) -> Finding | None:
        """Turn an upheld verdict into a tier-2 finding.

        A ``not_a_violation`` verdict removes the finding entirely: the point of the
        judge is to keep the queue defensible, and a tier-1 hit the judge overturned
        would waste a reviewer's time. ``inconclusive`` keeps the tier-1 finding as
        it was, for a human to settle.
        """
        if verdict.verdict == "not_a_violation":
            return None
        if verdict.verdict == "inconclusive":
            return finding  # still marked if it rests on a link nobody could confirm
        span = verdict.evidence_span_ms or (finding.span_start_ms, finding.span_end_ms)
        quote = verdict.evidence_text or finding.evidence_text
        if finding.cross_record and locate_quote(transcript.near, quote or "") is None:
            # The judge read both recordings. A quote that is not on this one must not be
            # filed as if it were.
            span = finding.span_start_ms, finding.span_end_ms
            quote = finding.evidence_text
        return Finding(
            rule_id=finding.rule_id,
            severity=finding.severity,
            tier=2,
            span_start_ms=span[0] if span else None,
            span_end_ms=span[1] if span else None,
            evidence_text=quote,
            rationale=verdict.rationale,
            confidence=verdict.confidence,
            cross_record=finding.cross_record,
        )

    def sample_questions(self, rule_set: RuleSet, transcript: Transcript,
                         skipped: set[str]) -> list[Finding]:
        """What to ask about a sampled call: one question per rule the tenant judges.

        These are questions, not findings. Only :meth:`apply_sample` can turn one into
        something that is stored.
        """
        near = transcript.near
        if near is None or not (near.words or near.text.strip()):
            return []
        return [Finding(rule_id=r.rule_id, severity=r.severity, tier=2)
                for r in rule_set.rules
                if r.enabled and r.judge and r.rule_id in SAMPLED_RULES
                and r.rule_id not in skipped]

    def apply_sample(self, question: Finding, verdict: JudgeVerdict,
                     transcript: Transcript) -> Finding | None:
        """A tier-2 finding, if the judge upheld it and the agent said the words quoted.

        No rule pointed at this call, so the quote is the only thing tying the verdict
        to it. It is looked up rather than trusted, and the span is where it was found.
        """
        if not verdict.upheld:
            return None
        span = locate_quote(transcript.near, verdict.evidence_text or "")
        if span is None:
            return None
        return replace(self.apply(question, verdict, transcript),
                       span_start_ms=span[0], span_end_ms=span[1])


def this_record_only(conversation: Conversation) -> Conversation:
    """For a sampled call: say that it carries on another one, without joining them, so
    that a verdict cannot rest on a link."""
    return Conversation(
        broken=PREDECESSOR_UNAVAILABLE if conversation.is_continuation else None)


def _shows_both_parts(prompt: str) -> bool:
    shown = prompt.split("\nTranscript:\n", 1)[1]
    return "[earlier record]" in shown and re.search(r"^\[\d+ ms\]", shown, re.M) is not None


def escalate(findings: list[Finding], judge_rules: set[str]) -> list[Finding]:
    """The tier-1 findings a judge must review: those on rules the tenant marked for it,
    and any that rests on more than one record."""
    return [f for f in findings if f.cross_record or f.rule_id in judge_rules]


def severity_of(findings: list[Finding]) -> Severity | None:
    if not findings:
        return None
    return max((f.severity for f in findings), key=lambda s: s.rank)
