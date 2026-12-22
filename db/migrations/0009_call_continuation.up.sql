-- One conversation can now arrive as several call records.
--
-- The desktop ends a record after ten seconds of microphone silence. When the same
-- conversation picks up again it opens a new record that names the one it carries on
-- from (contracts/wire.md section 3.1, `continues_call_id`). Everything downstream
-- that treats "a call record" and "a conversation" as the same thing is wrong for
-- those records: the agent already identified themselves in part one, and part two is
-- not a second contact attempt.
BEGIN;

-- Deliberately NOT a foreign key, for three reasons that each stand alone:
--
--   * Ingest order is not capture order. Calls are spooled independently, and after an
--     outage part two can reach the gateway before part one. A foreign key would make
--     that insert fail, and the failure mode of a failed insert here is that borrower
--     audio is refused.
--   * Part one may never arrive (spool evicted, desktop replaced). The record that did
--     arrive must still say it is a continuation, because that is what stops the
--     opening-of-call rules filing "the agent never identified themselves" against it.
--   * Retention deletes calls. ON DELETE SET NULL would silently turn a continuation
--     back into an ordinary call and make those same rules applicable on a re-run.
--
-- The all-zero UUID means "a continuation, of a record we cannot name": the client sent
-- a link that is not a ULID, or a link to the record itself. It is stored rather than
-- dropped for the second reason above.
--
-- Nothing may assume the named row exists, is visible, or is the same agent's.
-- sentinel_pipeline/conversation.py checks all three before joining anything.
ALTER TABLE calls ADD COLUMN continues_call_id uuid;
ALTER TABLE calls ADD CONSTRAINT calls_continues_not_self CHECK (continues_call_id <> id);

COMMENT ON COLUMN calls.continues_call_id IS
  'Earlier record of the same conversation. Not a foreign key: it may arrive later, or '
  'never. All zeroes = continuation of an unidentifiable record.';

-- Two lookups: the parts that carry on from this one (call detail, late-arriving
-- predecessors), and nothing else, so the many ordinary calls stay out of the index.
CREATE INDEX calls_continues_idx ON calls (tenant_id, continues_call_id)
  WHERE continues_call_id IS NOT NULL;

-- Rules that were NOT evaluated on this record, and why:
--   [{"rule_id": "missing_identification", "reason": "predecessor_unavailable"}]
--
-- "No finding" and "not assessed" look identical in the flags table, and an auditor has
-- to be able to tell them apart. Written by the pipeline with the findings.
ALTER TABLE calls ADD COLUMN rules_skipped jsonb NOT NULL DEFAULT '[]'::jsonb;

-- Row-level security is unaffected: policies are per row on `calls` and both columns
-- are plain data. Reading the *linked* row still goes through the same policy, so an
-- agent following a link to a colleague's call sees nothing.

COMMIT;
