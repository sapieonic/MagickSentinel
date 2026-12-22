/**
 * Screen 2 — Compliance queue (spec 13.3): flags by severity, assign / resolve /
 * annotate, reviewer audit trail. The evidence pack of the spec is not built, on the
 * server or here, so there is no button for it.
 */
import { useState } from 'react';
import { Link } from 'react-router-dom';
import { SEVERITIES, SeverityBadge, formatDateTime, formatDuration } from '@sentinel/shared';
import type { Flag, FlagStatus, Severity } from '@sentinel/shared';
import { ApiError } from '@sentinel/shared';
import { flagSourceText } from '../calls/parts.js';
import { startOfDayIso, startOfNextDayIso } from '../calls/query.js';
import { EmptyState, ErrorState, LoadState, Panel } from '../components/Async.js';
import { useAsync } from '../components/useAsync.js';
import { useSession } from '../session.js';

const PAGE_SIZE = 50;
const STATUSES: readonly FlagStatus[] = ['open', 'assigned', 'upheld', 'dismissed'];

export function ComplianceQueue() {
  const { api, session, can } = useSession();
  const [severity, setSeverity] = useState<Severity | ''>('');
  const [status, setStatus] = useState<FlagStatus | ''>('open');
  const [from, setFrom] = useState('');
  const [to, setTo] = useState('');
  /** Where each page so far started; the last one is the page on screen. */
  const [cursors, setCursors] = useState<readonly (string | undefined)[]>([undefined]);
  const [note, setNote] = useState('');
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);

  const cursor = cursors[cursors.length - 1];
  const flags = useAsync(
    async (signal) =>
      api.listFlags(
        {
          severity: severity || undefined,
          status: status || undefined,
          from: from ? startOfDayIso(from) : undefined,
          to: to ? startOfNextDayIso(to) : undefined,
          limit: PAGE_SIZE,
          cursor,
        },
        signal,
      ),
    [api, severity, status, from, to, cursor],
  );

  /** A cursor is a place in one listing and means nothing in another. */
  const filter =
    <T,>(set: (value: T) => void) =>
    (value: T) => {
      set(value);
      setCursors([undefined]);
    };

  const readOnly = !can('resolve_flags');

  // In the server's order, worst severity first: the pages follow on from one another.
  const items = flags.data?.items ?? [];
  const next = flags.data?.next_cursor;

  const act = async (flag: Flag, patch: { status?: FlagStatus; assignToMe?: boolean }) => {
    setBusy(true);
    setMessage(null);
    try {
      await api.updateFlag(flag.id, {
        ...(patch.status ? { status: patch.status } : {}),
        ...(patch.assignToMe && session ? { reviewer_uid: session.user.firebase_uid } : {}),
        ...(note.trim() ? { note: note.trim() } : {}),
      });
      setNote('');
      flags.reload();
    } catch (error) {
      setMessage(error instanceof ApiError ? `Could not update the flag (${error.code}).` : 'Could not update the flag.');
    } finally {
      setBusy(false);
    }
  };

  return (
    <Panel title="Compliance queue">
      <div className="pt-filters">
        <label>
          <span>Severity</span>
          <select value={severity} onChange={(event) => filter(setSeverity)(event.target.value as Severity | '')}>
            <option value="">Any</option>
            {SEVERITIES.map((value) => (
              <option key={value} value={value}>
                {value}
              </option>
            ))}
          </select>
        </label>
        <label>
          <span>Status</span>
          <select value={status} onChange={(event) => filter(setStatus)(event.target.value as FlagStatus | '')}>
            <option value="">Any</option>
            {STATUSES.map((value) => (
              <option key={value} value={value}>
                {value}
              </option>
            ))}
          </select>
        </label>
        <label>
          <span>Raised from</span>
          <input type="date" value={from} onChange={(event) => filter(setFrom)(event.target.value)} />
        </label>
        <label>
          <span>Raised to</span>
          <input type="date" value={to} onChange={(event) => filter(setTo)(event.target.value)} />
        </label>
        <label className="pt-filters__grow">
          <span>Note (applied with the next action)</span>
          <input value={note} onChange={(event) => setNote(event.target.value)} maxLength={2000} disabled={readOnly} />
        </label>
      </div>

      {readOnly ? <p className="pt-notice">Your role can read the queue but not resolve flags.</p> : null}
      {message ? <p className="pt-notice">{message}</p> : null}

      {flags.loading ? (
        <LoadState />
      ) : flags.error ? (
        <ErrorState error={flags.error} onRetry={flags.reload} />
      ) : items.length === 0 ? (
        <EmptyState
          label={cursors.length > 1 ? 'Nothing after the previous page.' : 'Nothing in the queue for these filters.'}
        />
      ) : (
        <table className="pt-table">
          <thead>
            <tr>
              <th>Severity</th>
              <th>Rule</th>
              <th>Raised</th>
              <th>Source</th>
              <th>Span</th>
              <th>Evidence</th>
              <th>Status</th>
              <th>Reviewer</th>
              <th>Actions</th>
            </tr>
          </thead>
          <tbody>
            {items.map((flag) => (
              <tr key={flag.id}>
                <td>
                  <SeverityBadge severity={flag.severity} />
                </td>
                <td className="sx-mono">{flag.rule_id}</td>
                <td>{formatDateTime(flag.created_at)}</td>
                <td>{flagSourceText(flag)}</td>
                <td className="sx-nums">
                  {flag.span_start_ms !== null && flag.span_start_ms !== undefined
                    ? formatDuration(flag.span_start_ms)
                    : '—'}
                </td>
                <td className="pt-evidence">
                  {flag.evidence_text ?? flag.judge_rationale ?? '—'}
                  <Link className="pt-evidence__link" to={`/calls/${encodeURIComponent(flag.call_id)}`}>
                    open call
                  </Link>
                </td>
                <td>{flag.status}</td>
                <td className="sx-mono">{flag.reviewer_uid ?? '—'}</td>
                <td>
                  <div className="pt-actions">
                    <button disabled={readOnly || busy} onClick={() => void act(flag, { status: 'assigned', assignToMe: true })}>
                      Assign me
                    </button>
                    <button disabled={readOnly || busy} onClick={() => void act(flag, { status: 'upheld' })}>
                      Uphold
                    </button>
                    <button disabled={readOnly || busy} onClick={() => void act(flag, { status: 'dismissed' })}>
                      Dismiss
                    </button>
                  </div>
                  {flag.agent_response ? (
                    <p className="pt-agentresp sx-muted">Agent: {flag.agent_response}</p>
                  ) : null}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}

      {cursors.length > 1 || next ? (
        <div className="pt-actions">
          <button disabled={flags.loading || cursors.length === 1} onClick={() => setCursors(cursors.slice(0, -1))}>
            Previous
          </button>
          <span className="sx-muted">Page {cursors.length}</span>
          <button disabled={flags.loading || !next} onClick={() => next && setCursors([...cursors, next])}>
            Next
          </button>
        </div>
      ) : null}
    </Panel>
  );
}
