-- Rolling this back loses the judge's share of model spend, and which flags rest on two
-- linked recordings. Resolve those flags first: afterwards they look like any other.
BEGIN;
DROP TABLE IF EXISTS model_spend;
DROP TRIGGER IF EXISTS flags_sync_call ON flags;
ALTER TABLE flags DROP COLUMN IF EXISTS established;
CREATE OR REPLACE FUNCTION calls_sync_has_flags() RETURNS trigger
  LANGUAGE plpgsql SECURITY DEFINER AS $fn$
BEGIN
  UPDATE calls SET has_flags = EXISTS (SELECT 1 FROM flags f WHERE f.call_id = c.id)
  FROM calls c
  WHERE calls.id = c.id AND c.id = COALESCE(NEW.call_id, OLD.call_id);
  RETURN NULL;
END
$fn$;
CREATE TRIGGER flags_sync_call AFTER INSERT OR DELETE ON flags
  FOR EACH ROW EXECUTE FUNCTION calls_sync_has_flags();
ALTER TABLE flags DROP COLUMN IF EXISTS cross_record;
COMMIT;
