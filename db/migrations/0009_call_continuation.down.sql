-- Rolling this back loses which records are continuations. Before re-running the
-- pipeline over calls captured while it was applied, note that the opening-of-call
-- rules would then file findings against them.
BEGIN;
DROP INDEX IF EXISTS calls_continues_idx;
ALTER TABLE calls DROP COLUMN IF EXISTS rules_skipped;
ALTER TABLE calls DROP CONSTRAINT IF EXISTS calls_continues_not_self;
ALTER TABLE calls DROP COLUMN IF EXISTS continues_call_id;
COMMIT;
