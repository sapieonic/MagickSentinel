-- Which address a person signs in with, so that an administrator can change them by it.
BEGIN;

-- Somebody invited by address has the placeholder key `email:<address>` until their first
-- sign-in puts the identity provider's id there. The address was then gone, so a second
-- `gateway admin add-user --email` could not find them: it made a new invitation, said ok,
-- and left the person's role as it was.
--
-- The address itself and not a hash of it. Addresses are guessable, so a plain hash hides
-- nothing from whoever holds the table; a keyed one would only add a key that the command
-- line has to hold as well; and an operator has to be able to look up who a row is. It
-- stands beside the person's name, under the same row-level security, and is not in the
-- API, the logs or the audit log.
--
-- Not unique: two accounts at the provider can have verified the same address. Changing
-- somebody by address is refused then.
ALTER TABLE users ADD COLUMN sign_in_email text;

COMMENT ON COLUMN users.sign_in_email IS
  'Verified address, lower case, as of the last sign-in. NULL = not known: signed in only '
  'before migration 0013, or never. Empty = given up, because the address now belongs to '
  'another account (gateway admin add-user --new-account).';

COMMIT;
