-- 1. Findings that only exist because two recordings were linked.
-- 2. Every use of a model, with its cost, so that spend totals are right.
BEGIN;

-- `calls.continues_call_id` is a desktop's guess. An app that holds the microphone and
-- plays audio all shift can link two borrowers' calls made minutes apart, and then
-- "denied being the borrower" from one call and "your outstanding is" from the next
-- look like a disclosure to a third party. The pipeline marks every finding that would
-- not exist without the link. While such a flag is tier 1 it is a suspicion: no judge
-- has looked at whether the two recordings are the same call, so it needs a person.
ALTER TABLE flags ADD COLUMN cross_record boolean NOT NULL DEFAULT false;

COMMENT ON COLUMN flags.cross_record IS
  'Holds only if two linked recordings are one call. With tier = 1 nobody has checked '
  'that yet: needs review, and must not be counted or shown as an established finding.';

-- The one definition of "counts against somebody". A suspicion that a reviewer dismissed
-- never did; one that they upheld does from then on.
ALTER TABLE flags ADD COLUMN established boolean NOT NULL
  GENERATED ALWAYS AS (NOT (cross_record AND tier = 1 AND status <> 'upheld')) STORED;

-- `calls.has_flags` is what lets the bank's own login see a call (0002, `client`), so a
-- suspicion must not set it. Reviewers find those in the compliance queue.
CREATE OR REPLACE FUNCTION calls_sync_has_flags() RETURNS trigger
  LANGUAGE plpgsql SECURITY DEFINER AS $fn$
BEGIN
  UPDATE calls SET has_flags = EXISTS (SELECT 1 FROM flags f
                                        WHERE f.call_id = c.id AND f.established)
  FROM calls c
  WHERE calls.id = c.id AND c.id = COALESCE(NEW.call_id, OLD.call_id);
  RETURN NULL;
END
$fn$;
DROP TRIGGER flags_sync_call ON flags;
CREATE TRIGGER flags_sync_call AFTER INSERT OR DELETE OR UPDATE OF status, tier, cross_record
  ON flags FOR EACH ROW EXECUTE FUNCTION calls_sync_has_flags();

-- One row per use of a model, appended and never updated. `analyses.cost_paise` holds
-- one figure per call, is written before the judge runs, and is overwritten by a
-- re-run, so a budget read from it was always too low.
CREATE TABLE model_spend (
  id             bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  tenant_id      uuid NOT NULL REFERENCES tenants(id),
  -- The money was spent whether or not the call is still kept.
  call_id        uuid REFERENCES calls(id) ON DELETE SET NULL,
  purpose        text NOT NULL CHECK (purpose IN ('analysis','judge')),
  model          text NOT NULL,
  input_tokens   integer NOT NULL,
  output_tokens  integer NOT NULL,
  -- NULL means the model had no configured price, which is not the same as free.
  cost_paise     bigint CHECK (cost_paise >= 0),
  created_at     timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX model_spend_month_idx ON model_spend (tenant_id, created_at);
CREATE INDEX model_spend_call_idx ON model_spend (call_id);

-- What was already known. Judge spend from before this migration was never written
-- anywhere, so the month in which it is applied stays low by that much.
INSERT INTO model_spend (tenant_id, call_id, purpose, model, input_tokens, output_tokens,
                         cost_paise, created_at)
SELECT tenant_id, call_id, 'analysis', model, COALESCE(input_tokens, 0),
       COALESCE(output_tokens, 0), cost_paise, created_at
  FROM analyses;

ALTER TABLE model_spend ENABLE ROW LEVEL SECURITY;
ALTER TABLE model_spend FORCE ROW LEVEL SECURITY;
CREATE POLICY model_spend_scope ON model_spend
  USING (tenant_id = sentinel_tenant() AND sentinel_role() = 'admin')
  WITH CHECK (tenant_id = sentinel_tenant());

-- The default privileges in 0003 are wider than this table needs. The pipeline adds
-- rows and sums them; the gateway does not use it.
DO $$
BEGIN
  IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sentinel_app') THEN
    REVOKE ALL ON model_spend FROM sentinel_app;
  END IF;
  IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'sentinel_pipeline') THEN
    REVOKE ALL ON model_spend FROM sentinel_pipeline;
    GRANT SELECT, INSERT ON model_spend TO sentinel_pipeline;
  END IF;
END $$;

COMMIT;
