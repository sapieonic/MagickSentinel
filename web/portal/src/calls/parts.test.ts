import { describe, expect, it } from 'vitest';
import type { RuleSkipReason } from '@sentinel/shared';
import { clockOffText, earlierPart, flagSourceText, linkedParts, skippedRuleText, startedText } from './parts.js';

describe('linkedParts', () => {
  it('says nothing about an ordinary call', () => {
    expect(linkedParts({})).toEqual([]);
    expect(linkedParts({ continues_call_id: null, continued_by_call_id: null })).toEqual([]);
  });

  it('links a middle part both ways', () => {
    expect(linkedParts({ continues_call_id: 'a', continued_by_call_id: 'c' }).map((p) => p.callId)).toEqual(['a', 'c']);
  });

  it('does not link to a record nobody can name', () => {
    const [part] = linkedParts({ continues_call_id: '00000000-0000-0000-0000-000000000000' });
    expect(part?.text).toContain('not received');
    expect(part).not.toHaveProperty('callId');
  });
});

describe('skippedRuleText', () => {
  it('shows a reason this build does not know rather than hiding it', () => {
    expect(skippedRuleText({ rule_id: 'x', reason: 'no_speech' })).toBe('x: nobody spoke');
    expect(skippedRuleText({ rule_id: 'x', reason: 'new_reason' as RuleSkipReason })).toBe('x: new_reason');
  });
});

describe('flagSourceText', () => {
  it('never presents an unconfirmed link as a finding', () => {
    expect(flagSourceText({ tier: 1 })).toBe('rule');
    expect(flagSourceText({ tier: 2 })).toBe('judge');
    expect(flagSourceText({ tier: 1, cross_record: true, needs_review: true })).toMatch(/^needs review/);
    expect(flagSourceText({ tier: 2, cross_record: true, needs_review: false })).toBe(
      'judge, over two linked recordings',
    );
  });
});

describe('earlierPart', () => {
  it('names the recording before this one, for a flag that rests on both', () => {
    const middle = { continues_call_id: 'a', continued_by_call_id: 'c' };
    expect(earlierPart(middle, { cross_record: true })).toBe('a');
    expect(earlierPart(middle, { cross_record: false })).toBeNull();
    expect(earlierPart({ continued_by_call_id: 'c' }, { cross_record: true })).toBeNull();
    expect(
      earlierPart({ continues_call_id: '00000000-0000-0000-0000-000000000000' }, { cross_record: true }),
    ).toBeNull();
  });
});

describe('startedText', () => {
  it('does not present a time that is known to be wrong as if it were right', () => {
    const at = '2026-09-01T10:00:00Z';
    expect(startedText({ started_at: at })).not.toContain('wrong');
    expect(startedText({ started_at: at, clock_fault: null })).not.toContain('wrong');
    expect(startedText({ started_at: at, clock_fault: 'future' })).toMatch(/PC clock wrong/);
  });
});

describe('clockOffText', () => {
  it('says which way, and nothing about ordinary drift', () => {
    expect(clockOffText(null)).toBeNull();
    expect(clockOffText(-90_000)).toBeNull();
    expect(clockOffText(-2 * 86_400_000)).toBe('2 d fast');
    expect(clockOffText(3 * 3_600_000)).toBe('3 h slow');
    expect(clockOffText(5 * 60_000)).toBe('5 min slow');
  });
});
