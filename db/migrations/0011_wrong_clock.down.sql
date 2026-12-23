-- Rolling this back forgets which calls carry a wrong start time.
BEGIN;
DROP INDEX IF EXISTS calls_clock_fault_idx;
ALTER TABLE devices DROP COLUMN IF EXISTS enrolled_at;
ALTER TABLE devices DROP COLUMN IF EXISTS clock_checked_at;
ALTER TABLE devices DROP COLUMN IF EXISTS clock_offset_ms;
ALTER TABLE calls DROP COLUMN IF EXISTS clock_fault;
COMMIT;
