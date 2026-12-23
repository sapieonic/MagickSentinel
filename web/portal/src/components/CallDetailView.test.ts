import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { StaticRouter } from 'react-router-dom/server.js';
import { describe, expect, it } from 'vitest';
import type { CallDetail } from '@sentinel/shared';
import { CallDetailView } from './CallDetailView.js';

const second = (crossRecord: boolean): CallDetail => ({
  id: 'part-2',
  continues_call_id: 'part-1',
  started_at: '2026-09-01T10:00:00Z',
  user_uid: 'agent',
  capture_tier: 'A',
  status: 'complete',
  flag_count: 0,
  flags: [
    {
      id: 'f',
      call_id: 'part-2',
      rule_id: 'missing_identification',
      severity: 'high',
      tier: 1,
      span_start_ms: 0,
      evidence_text: 'You owe money.',
      judge_rationale: 'In the earlier recording the agent said: "Hello sir"',
      cross_record: crossRecord,
      status: 'open',
    },
  ],
});

const render = (call: CallDetail, callHref?: (id: string) => string) =>
  renderToStaticMarkup(
    createElement(
      StaticRouter,
      { location: '/calls/part-2' },
      createElement(CallDetailView, { call, audioAllowed: false, ...(callHref ? { callHref } : {}) }),
    ),
  );

const LINK = '<a href="/calls/part-1">Open the earlier recording this also rests on</a>';

describe('CallDetailView', () => {
  it('sends the reviewer of a flag that rests on two recordings to the other one', () => {
    const href = (id: string) => `/calls/${id}`;
    expect(render(second(true), href)).toContain(LINK);
    expect(render(second(false), href)).not.toContain('also rests on');
    expect(render(second(true)), 'a screen that cannot open another call').not.toContain('also rests on');
  });
});
