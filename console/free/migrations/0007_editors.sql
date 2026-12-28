-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE cloud_editor (
  id TEXT PRIMARY KEY,
  member TEXT NOT NULL UNIQUE REFERENCES team_member(id) ON DELETE CASCADE,
  owner TEXT NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
  recipient TEXT NOT NULL REFERENCES user(id) ON DELETE CASCADE,
  expires INTEGER NOT NULL DEFAULT (unixepoch()+86400),
  UNIQUE(owner,recipient),
  CHECK(owner<>recipient)
);
CREATE VIEW active_editor AS
  SELECT e.id,e.member,e.owner,e.recipient,e.expires,t.name team,r.name actor
  FROM cloud_editor e JOIN team_member m ON m.id=e.member
  JOIN cloud_team t ON t.id=m.team JOIN cloud_org o ON o.id=t.org
  JOIN user r ON r.id=m.recipient
  WHERE e.owner=o.owner AND e.recipient=m.recipient AND m.accepted=1
    AND e.expires>unixepoch();
ALTER TABLE cloud_activity ADD COLUMN editor TEXT;
ALTER TABLE cloud_activity ADD COLUMN team TEXT;
ALTER TABLE cloud_activity ADD COLUMN branch TEXT;

-- A teammate cannot roll the owner's last protected copy out of normal history.
ALTER TABLE workspace ADD COLUMN editor_event INTEGER;
CREATE TABLE editor_checkpoint (
  owner TEXT PRIMARY KEY REFERENCES workspace(owner) ON DELETE CASCADE,
  id INTEGER NOT NULL,
  created INTEGER NOT NULL DEFAULT (unixepoch()),
  image BLOB NOT NULL,
  restore INTEGER NOT NULL DEFAULT 0
);
CREATE TRIGGER capture_editor_save AFTER UPDATE OF editor_event ON workspace
WHEN NEW.editor_event IS NOT NULL AND OLD.image<>NEW.image
BEGIN
  INSERT INTO editor_checkpoint(owner,id,image)
    VALUES(OLD.owner,NEW.editor_event,OLD.image) ON CONFLICT(owner) DO NOTHING;
END;
CREATE TRIGGER restore_editor_checkpoint AFTER UPDATE OF restore ON editor_checkpoint
WHEN NEW.restore=1
BEGIN
  DELETE FROM cloud_editor WHERE owner=NEW.owner;
  UPDATE workspace SET image=NEW.image,revision=revision+1,updated=CURRENT_TIMESTAMP
    WHERE owner=NEW.owner;
  DELETE FROM editor_checkpoint WHERE owner=NEW.owner;
END;
-- Mark success only when the write actually landed, including unchanged images.
CREATE TRIGGER confirm_editor_save AFTER UPDATE OF editor_event ON workspace
WHEN NEW.editor_event IS NOT NULL
BEGIN
  UPDATE cloud_activity SET outcome='ok' WHERE owner=NEW.owner AND id=NEW.editor_event;
END;
