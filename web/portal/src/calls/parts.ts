import { formatDateTime } from '@sentinel/shared';
import type { CallDetail, CallSummary, Flag, RuleSkipReason, SkippedRule } from '@sentinel/shared';

/** The server's "a continuation, of a record nobody can name". */
const UNKNOWN_CALL = '00000000-0000-0000-0000-000000000000';

export interface LinkedPart {
  text: string;
  /** Absent when there is a neighbouring part but no way to name it. */
  callId?: string;
}

/** The records either side of this one in the same conversation. */
export function linkedParts(call: Pick<CallDetail, 'continues_call_id' | 'continued_by_call_id'>): LinkedPart[] {
  const parts: LinkedPart[] = [];
  if (call.continues_call_id === UNKNOWN_CALL) {
    parts.push({ text: 'Continues an earlier recording that was not received' });
  } else if (call.continues_call_id) {
    parts.push({ text: 'Continues the previous recording', callId: call.continues_call_id });
  }
  if (call.continued_by_call_id) {
    parts.push({ text: 'Continued in the next recording', callId: call.continued_by_call_id });
  }
  return parts;
}

const REASONS: Record<RuleSkipReason, string> = {
  no_speech: 'nobody spoke',
  no_agent_speech: 'the agent did not speak',
  no_borrower_speech: 'nobody answered',
  audio_unavailable: 'one side of the call has no usable recording',
  window_not_reached: 'the recording ended too early to tell',
  judged_on_earlier_record: 'assessed on the earlier recording',
  predecessor_unavailable: 'the earlier recording is not available',
  long_pause: 'recorded after a long pause; it may be a new call',
  clock_wrong: "the PC's clock was wrong, so the time of the call is unknown",
  no_analysis: 'the call was not analysed',
  account_unknown: 'the account that was called is not known',
  borrower_unclear: 'it is not clear which borrower the earlier recording belongs to',
};

/** "missing_identification" + reason, as a line for a reviewer. */
export function skippedRuleText(rule: SkippedRule): string {
  // A reason added on the server after this build still has to be shown, not hidden.
  return `${rule.rule_id}: ${REASONS[rule.reason] ?? rule.reason}`;
}

/** Who raised a flag, and whether it is established yet. */
export function flagSourceText(flag: Pick<Flag, 'tier' | 'cross_record' | 'needs_review'>): string {
  if (flag.needs_review) return 'needs review: two linked recordings, may be different calls';
  const source = flag.tier === 1 ? 'rule' : 'judge';
  return flag.cross_record ? `${source}, over two linked recordings` : source;
}

/** The other recording a flag rests on. Its own span and evidence are about this one. */
export function earlierPart(call: Parameters<typeof linkedParts>[0], flag: Pick<Flag, 'cross_record'>): string | null {
  if (!flag.cross_record) return null;
  const earlier = linkedParts(call).find((part) => part.callId && part.callId === call.continues_call_id);
  return earlier?.callId ?? null;
}

/** When the call began, or what the PC said and that it is wrong. */
export function startedText(call: Pick<CallSummary, 'started_at' | 'clock_fault'>): string {
  const said = formatDateTime(call.started_at);
  return call.clock_fault ? `${said} (PC clock wrong)` : said;
}

/** The server's own limit, past which a PC's calls are marked. */
const CLOCK_SKEW_MS = 2 * 60_000;

/** "2 d fast", or null for a clock that is right or was never measured. */
export function clockOffText(offsetMs: number | null | undefined): string | null {
  if (offsetMs === null || offsetMs === undefined || Math.abs(offsetMs) <= CLOCK_SKEW_MS) return null;
  const minutes = Math.round(Math.abs(offsetMs) / 60_000);
  const size =
    minutes < 120 ? `${minutes} min` : minutes < 2 * 1440 ? `${Math.round(minutes / 60)} h` : `${Math.round(minutes / 1440)} d`;
  // The offset is the server's time minus the PC's.
  return `${size} ${offsetMs < 0 ? 'fast' : 'slow'}`;
}
