-- Calls whose start time cannot be trusted, because the desktop's clock was wrong.
BEGIN;

-- `calls.started_at` is the desktop's own clock. A PC that is hours or days off puts a
-- call made at noon at 21:00 or the reverse, so the time-of-day and contact-frequency
-- rules would invent a finding or hide one. The gateway sets this when what it knows
-- proves the clock wrong, and the pipeline then does not judge those rules.
--
-- An old start is not proof: a desktop that was offline for days uploads calls that
-- really are days old.
ALTER TABLE calls ADD COLUMN clock_fault text CHECK (clock_fault IN (
  'future',             -- it starts, or its audio was captured, after it arrived here
  'device_clock',       -- the desktop's clock read wrong when it sent this call
  'before_enrolment',   -- it starts before the desktop had ever been enrolled
  'inconsistent'));     -- its start and its end cannot both be right

COMMENT ON COLUMN calls.clock_fault IS
  'Set when started_at is known to be wrong. NULL is not proof that it is right.';

-- The desktop's clock as last measured by a heartbeat: ours minus theirs.
ALTER TABLE devices ADD COLUMN clock_offset_ms bigint;
ALTER TABLE devices ADD COLUMN clock_checked_at timestamptz;

-- NULL for desktops enrolled before this migration: nobody wrote it down.
ALTER TABLE devices ADD COLUMN enrolled_at timestamptz;
ALTER TABLE devices ALTER COLUMN enrolled_at SET DEFAULT now();

CREATE INDEX calls_clock_fault_idx ON calls (tenant_id, account_ref, created_at)
  WHERE clock_fault IS NOT NULL;

COMMIT;
