-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE team_sso (
  org TEXT PRIMARY KEY REFERENCES cloud_org(id) ON DELETE CASCADE,
  id TEXT NOT NULL UNIQUE
);

-- Serialize policy changes with invitation creation, including old gateways.
-- Ignore the entire insert before any code is consumed. Callers return 409.
CREATE TRIGGER require_work_members BEFORE INSERT ON team_sso
WHEN EXISTS (
  SELECT 1 FROM cloud_team t JOIN team_member m ON m.team=t.id
  WHERE t.org=NEW.org AND NOT EXISTS (
    SELECT 1 FROM workplace WHERE principal=m.recipient AND org=t.org
  )
)
BEGIN SELECT RAISE(IGNORE); END;
CREATE TRIGGER require_work_invites BEFORE INSERT ON team_member
WHEN EXISTS (
  SELECT 1 FROM cloud_team t JOIN team_sso s ON s.org=t.org
  WHERE t.id=NEW.team AND NOT EXISTS (
    SELECT 1 FROM workplace WHERE principal=NEW.recipient AND org=t.org
  )
)
BEGIN SELECT RAISE(IGNORE); END;

CREATE TRIGGER log_required_sso AFTER INSERT ON team_sso
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT owner,'Sharing','Team SSO required',substr(NEW.id,1,8)
  FROM cloud_org WHERE id=NEW.org;
END;
CREATE TRIGGER log_optional_sso AFTER DELETE ON team_sso
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT owner,'Sharing','Personal team invitations allowed',substr(OLD.id,1,8)
  FROM cloud_org WHERE id=OLD.org;
END;
