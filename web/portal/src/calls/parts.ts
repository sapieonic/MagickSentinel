import type { CallDetail, Flag, RuleSkipReason, SkippedRule } from '@sentinel/shared';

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

/** A full page means flags are waiting that this screen does not show. */
export function queueTruncatedText(shown: number, limit: number): string | null {
  if (shown < limit) return null;
  return `Showing the first ${shown} flags only, worst severity first. More are waiting: decide these, or filter by severity.`;
}
