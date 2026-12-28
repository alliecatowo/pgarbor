-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE UNIQUE INDEX workplace_subject ON account(providerId,accountId) WHERE providerId GLOB 'sso-*';
CREATE TABLE workplace (
  principal TEXT PRIMARY KEY REFERENCES user(id) ON DELETE CASCADE,
  org TEXT NOT NULL REFERENCES cloud_org(id) ON DELETE CASCADE,
  provider TEXT NOT NULL,
  issuer TEXT NOT NULL,
  client TEXT NOT NULL
);
CREATE TRIGGER register_workplace AFTER INSERT ON account
WHEN NEW.providerId GLOB 'sso-*'
BEGIN
  INSERT INTO workplace(principal,org,provider,issuer,client)
    VALUES(NEW.userId,json_extract(NEW.accountId,'$[0]'),NEW.providerId,
           json_extract(NEW.accountId,'$[1]'),json_extract(NEW.accountId,'$[2]'));
END;
CREATE TRIGGER remove_workplace_users BEFORE DELETE ON cloud_org
BEGIN
  DELETE FROM user WHERE id IN (SELECT principal FROM workplace WHERE org=OLD.id);
END;
CREATE TRIGGER workplace_login_only BEFORE INSERT ON account
WHEN (NEW.providerId GLOB 'sso-*') <> EXISTS(SELECT 1 FROM user WHERE id=NEW.userId AND name GLOB 'work.*')
BEGIN SELECT RAISE(ABORT,'Incompatible identity'); END;
CREATE TRIGGER workplace_no_passkey BEFORE INSERT ON passkey
WHEN EXISTS(SELECT 1 FROM user WHERE id=NEW.userId AND name GLOB 'work.*')
BEGIN SELECT RAISE(ABORT,'Use workplace login'); END;
CREATE TRIGGER workplace_team_boundary BEFORE INSERT ON team_member
WHEN EXISTS(SELECT 1 FROM workplace w JOIN cloud_team t ON t.id=NEW.team
            WHERE w.principal=NEW.recipient AND w.org<>t.org)
BEGIN SELECT RAISE(ABORT,'Wrong workplace'); END;
