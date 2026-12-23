"""One conversation, several call records.

The desktop ends a record after ten seconds of microphone silence, and opens a linked
one when the agent speaks again, or when the call ends after the borrower alone went on
talking (``contracts/wire.md`` §3.1, ``continues_call_id``).
A rule about "the opening of the call" or "the number of contacts" is about the
conversation, not the record, so those rules need the earlier records as well.

:func:`resolve` walks the link and decides what may be joined. A link is a claim made
by a desktop, so nothing is joined unless the earlier record is the same user on the
same device and really is earlier (the tenant is enforced by RLS: another tenant's
call simply is not found). When the earlier part cannot be read, the answer is
:attr:`Conversation.broken` and the rules that needed it are recorded as skipped. They
are never evaluated on the fragment, because the fragment always looks guilty: the
agent identified themselves in the part that is missing.

**The timeline.** Offsets are in captured time relative to the current record, with
the unrecorded pause between two records removed, so earlier records are negative.
A 30-second window for the agent to say who they are should not run out while nobody
is being recorded.
"""

from __future__ import annotations

from dataclasses import dataclass, field, replace
from datetime import datetime, timedelta
from typing import Sequence

from .models import CallContext, Channel, ChannelTranscript, Transcript, Word

#: Reasons a rule was not evaluated. ``contracts/openapi.yaml`` lists the same values.
NO_SPEECH = "no_speech"
NO_AGENT_SPEECH = "no_agent_speech"
NO_BORROWER_SPEECH = "no_borrower_speech"
#: The channel was not captured or not transcribed. Unlike the three above it says
#: nothing about what happened on the call.
AUDIO_UNAVAILABLE = "audio_unavailable"
WINDOW_NOT_REACHED = "window_not_reached"
JUDGED_EARLIER = "judged_on_earlier_record"
PREDECESSOR_UNAVAILABLE = "predecessor_unavailable"
LONG_PAUSE = "long_pause"
#: The records before this one name different borrowers, and one in between names none, so
#: nobody can say where this conversation began.
BORROWER_UNCLEAR = "borrower_unclear"
#: The desktop's clock is known to have been wrong, so nobody knows what time it was.
CLOCK_WRONG = "clock_wrong"
#: The rule reads the model's analysis, and there is none.
NO_ANALYSIS = "no_analysis"
#: Nothing says which borrower account was called, so contacts cannot be counted.
ACCOUNT_UNKNOWN = "account_unknown"

#: A dialer that never releases the microphone makes every call of a shift look like a
#: continuation of the last. After a pause this long nobody can say from the audio
#: whether this is the same conversation, so it is neither joined nor treated as new.
MAX_PAUSE = timedelta(minutes=5)


@dataclass(frozen=True)
class SkippedRule:
    rule_id: str
    reason: str


@dataclass(frozen=True)
class RecordRow:
    """One row of ``calls`` in a chain, as stored."""

    call_id: str
    continues_call_id: str | None
    user_uid: str
    device_id: str
    started_at: datetime
    duration_ms: int
    account_ref: str | None = None
    dialer_call_id: str | None = None
    status: str = "complete"
    interruptions: int | None = None
    clock_wrong: bool = False


@dataclass(frozen=True)
class EarlierRecord:
    call_id: str
    started_at: datetime
    duration_ms: int
    channels: dict[Channel, ChannelTranscript]
    interruptions: int | None = None
    clock_wrong: bool = False


@dataclass
class Conversation:
    """What came before the current record. Empty for an ordinary call."""

    #: Oldest first.
    earlier: list[EarlierRecord] = field(default_factory=list)
    #: Why the chain stops before its first record, or ``None`` if it is whole.
    broken: str | None = None
    #: Calls to the account in the 24 h before the *conversation* began.
    prior_contacts_24h: int | None = None
    #: See :attr:`CallContext.undated_contacts`.
    undated_contacts: int = 0

    @property
    def is_continuation(self) -> bool:
        return bool(self.earlier) or self.broken is not None

    @property
    def earlier_ms(self) -> int:
        return sum(_length_ms(r.duration_ms, r.channels) for r in self.earlier)

    def started_at(self, ctx: CallContext) -> datetime:
        return self.earlier[0].started_at if self.earlier else ctx.started_at

    def clock_wrong(self, ctx: CallContext) -> bool:
        return ctx.clock_wrong or any(r.clock_wrong for r in self.earlier)

    def joined(self, transcript: Transcript) -> Transcript:
        """The whole conversation as one transcript, on the timeline described above.

        A channel absent from *any* record is absent here: "the agent never said it"
        cannot be concluded from a recording with a hole in it.
        """
        parts = [(_length_ms(r.duration_ms, r.channels), r.channels) for r in self.earlier]
        parts.append((record_ms(transcript), transcript.channels))
        out = Transcript(context=transcript.context)
        for channel in Channel:
            if any(channel not in channels for _, channels in parts):
                continue
            offset, words = -self.earlier_ms, []
            for length, channels in parts:
                words += [replace(w, start_ms=w.start_ms + offset, end_ms=w.end_ms + offset)
                          for w in timed_words(channels[channel], length)]
                offset += length
            current = parts[-1][1][channel]
            out.channels[channel] = replace(
                current, words=words, text=" ".join(w.text for w in words))
        return out


def has_speech(channels: dict[Channel, ChannelTranscript]) -> bool:
    return any(ct.words or ct.text.strip() for ct in channels.values())


def word_count(transcript: Transcript) -> int:
    return sum(len(ct.words) or len(ct.text.split()) for ct in transcript.channels.values())


def record_ms(transcript: Transcript) -> int:
    return _length_ms(transcript.context.duration_ms, transcript.channels)


def _length_ms(duration_ms: int, channels: dict[Channel, ChannelTranscript]) -> int:
    """A record's length. The stored duration is 0 for a call whose end never arrived."""
    return max([duration_ms] + [w.end_ms for ct in channels.values() for w in ct.words])


def timed_words(ct: ChannelTranscript, length_ms: int) -> list[Word]:
    """The words, or for a provider without timings every token spanning the record.

    Spanning rather than guessing: a token that could have been said at any moment
    counts as inside every window, which can only ever excuse the agent.
    """
    return ct.words or [Word(t, 0, length_ms) for t in ct.text.split()]


def resolve(rows: Sequence[RecordRow]) -> tuple[list[RecordRow], str | None]:
    """Decide which earlier records join the current one.

    ``rows`` is the current record followed by whatever the link led to, nearest
    first, unchecked. Returns the accepted earlier rows (nearest first) and the reason
    the chain is incomplete, if it is.
    """
    accepted: list[RecordRow] = []
    for i, row in enumerate(rows):
        if row.continues_call_id is None:
            return accepted, None
        earlier = rows[i + 1] if i + 1 < len(rows) else None
        if (earlier is None or earlier.user_uid != row.user_uid
                or earlier.device_id != row.device_id
                or earlier.started_at >= row.started_at):
            return accepted, PREDECESSOR_UNAVAILABLE
        # Compared with every record joined so far, not only the next one: a record that
        # names no borrower fits between two different ones and would join them.
        sure = _before_another_call([rows[0], *accepted], earlier)
        if sure is not None:
            # The dialer says these are two different calls. Believe the dialer. A record in
            # between that names neither may belong to either, so it is not joined.
            return accepted[:sure], None if sure == len(accepted) else BORROWER_UNCLEAR
        ended = earlier.started_at + timedelta(milliseconds=earlier.duration_ms)
        if row.started_at - ended > MAX_PAUSE:
            return accepted, LONG_PAUSE
        if earlier.status != "complete":
            # Not transcribed yet, or never will be. service.py re-runs the rules on
            # this record when the earlier one completes.
            return accepted, PREDECESSOR_UNAVAILABLE
        accepted.append(earlier)
    return accepted, PREDECESSOR_UNAVAILABLE


def _before_another_call(chain: Sequence[RecordRow], earlier: RecordRow) -> int | None:
    """``None`` unless ``earlier`` is another call than ``chain`` (the current record, then
    the joined ones, nearest first). If it is: how many joined records certainly are not."""
    theirs = _ids(earlier)
    known = [i for i, record in enumerate(chain)
             if any(a and b and a != b for a, b in zip(_ids(record), theirs))]
    if not known:
        return None
    sure = known[-1]
    for i in range(sure + 1, len(chain)):
        if any(a and a == b for nearer in chain[:sure + 1]
               for a, b in zip(_ids(chain[i]), _ids(nearer))):
            sure = i
    return sure


def _ids(record: RecordRow) -> tuple[str | None, str | None]:
    return record.dialer_call_id, record.account_ref
