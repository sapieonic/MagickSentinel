-- Nothing is lost that does not come back: the next sign-ins fill the column again.
BEGIN;
ALTER TABLE users DROP COLUMN IF EXISTS sign_in_email;
COMMIT;
