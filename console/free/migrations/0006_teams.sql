-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE cloud_org (
  id TEXT PRIMARY KEY,
  owner TEXT NOT NULL UNIQUE REFERENCES user(id) ON DELETE CASCADE,
  name TEXT NOT NULL
);
CREATE TABLE cloud_team (
  id TEXT PRIMARY KEY,
  org TEXT NOT NULL REFERENCES cloud_org(id) ON DELETE CASCADE,
  name TEXT NOT NULL COLLATE NOCASE,
  UNIQUE(org,name)
);
CREATE TABLE invite_code (
  recipient TEXT PRIMARY KEY REFERENCES user(id) ON DELETE CASCADE,
  code TEXT NOT NULL UNIQUE,
  expires INTEGER NOT NULL DEFAULT (unixepoch()+900)
);
CREATE TABLE team_member (
  id TEXT PRIMARY KEY,
  team TEXT NOT NULL REFERENCES cloud_team(id) ON DELETE CASCADE,
  recipient TEXT NOT NULL REFERENCES user(id) ON DELETE CASCADE,
  accepted INTEGER NOT NULL DEFAULT 0,
  revision INTEGER,
  expires INTEGER,
  UNIQUE(team,recipient)
);
CREATE INDEX member_inbox ON team_member(recipient);
CREATE TRIGGER consume_invite AFTER INSERT ON team_member
BEGIN
  DELETE FROM invite_code WHERE recipient=NEW.recipient;
END;
CREATE TRIGGER end_share_on_save AFTER UPDATE ON workspace
BEGIN
  UPDATE team_member SET revision=NULL,expires=NULL WHERE team IN
    (SELECT t.id FROM cloud_team t JOIN cloud_org o ON t.org=o.id WHERE o.owner=OLD.owner);
END;
CREATE TRIGGER end_share_on_delete AFTER DELETE ON workspace
BEGIN
  UPDATE team_member SET revision=NULL,expires=NULL WHERE team IN
    (SELECT t.id FROM cloud_team t JOIN cloud_org o ON t.org=o.id WHERE o.owner=OLD.owner);
END;
