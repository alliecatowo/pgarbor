-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Personal sign-in addresses never replace the internal Better Auth email.
CREATE TABLE login_address (
  owner TEXT PRIMARY KEY REFERENCES user(id) ON DELETE CASCADE,
  address TEXT NOT NULL,
  verified INTEGER,
  sent INTEGER NOT NULL,
  digest TEXT UNIQUE,
  enrollment_session TEXT,
  CHECK(verified IS NULL OR enrollment_session IS NULL)
);
CREATE UNIQUE INDEX verified_address ON login_address(address) WHERE verified IS NOT NULL;
CREATE TRIGGER personal_address BEFORE INSERT ON login_address
WHEN EXISTS(SELECT 1 FROM user WHERE id=NEW.owner AND name GLOB 'work.*')
BEGIN SELECT RAISE(ABORT,'Use workplace login'); END;
CREATE TRIGGER cancel_enrollment AFTER DELETE ON session
BEGIN
  DELETE FROM login_address WHERE owner=OLD.userId AND enrollment_session=OLD.id;
END;
CREATE TRIGGER cancel_email_links AFTER UPDATE OF password ON account
WHEN NEW.providerId='credential'
BEGIN
  DELETE FROM login_address WHERE owner=NEW.userId AND verified IS NULL;
  UPDATE login_address SET digest=NULL WHERE owner=NEW.userId;
END;
-- Keep the delivery cap across address changes and remove it with the account.
CREATE TABLE login_mail_budget (
  owner TEXT PRIMARY KEY REFERENCES user(id) ON DELETE CASCADE,
  day TEXT NOT NULL,
  attempts INTEGER NOT NULL CHECK(attempts BETWEEN 1 AND 10)
);
