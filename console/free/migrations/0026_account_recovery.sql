-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE account_recovery (
  owner TEXT PRIMARY KEY REFERENCES user(id) ON DELETE CASCADE,
  digest TEXT NOT NULL UNIQUE CHECK(length(digest)=64),
  expires INTEGER NOT NULL
);
-- Ordinary password changes and successful resets invalidate any saved code.
CREATE TRIGGER clear_account_recovery AFTER UPDATE OF password ON account
WHEN NEW.providerId='credential'
BEGIN
  DELETE FROM account_recovery WHERE owner=NEW.userId;
END;
