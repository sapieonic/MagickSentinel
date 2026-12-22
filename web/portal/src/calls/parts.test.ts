import { describe, expect, it } from 'vitest';
import type { RuleSkipReason } from '@sentinel/shared';
import { flagSourceText, linkedParts, queueTruncatedText, skippedRuleText } from './parts.js';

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

describe('queueTruncatedText', () => {
  it('says when flags are waiting out of sight', () => {
    expect(queueTruncatedText(199, 200)).toBeNull();
    expect(queueTruncatedText(200, 200)).toMatch(/More are waiting/);
  });
});
