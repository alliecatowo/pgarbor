-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
ALTER TABLE github_access ADD COLUMN previews INTEGER NOT NULL DEFAULT 0 CHECK(previews IN (0,1));
ALTER TABLE cloud_activity ADD COLUMN preview TEXT;
CREATE TABLE cloud_preview (
  id TEXT PRIMARY KEY,
  owner TEXT NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
  connection TEXT REFERENCES github_access(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  source_revision INTEGER NOT NULL,
  save_event INTEGER,
  revision INTEGER NOT NULL DEFAULT 1,
  image BLOB NOT NULL CHECK(length(image) BETWEEN 1 AND 1048576),
  expires INTEGER NOT NULL,
  UNIQUE(owner,name)
);
CREATE INDEX preview_expiry ON cloud_preview(expires);
CREATE VIEW live_preview AS
  SELECT p.* FROM cloud_preview p WHERE p.expires>unixepoch()
  AND (p.connection IS NULL OR EXISTS(
    SELECT 1 FROM github_access g WHERE g.owner=p.owner AND g.id=p.connection
      AND g.previews=1 AND g.expires>unixepoch()
  ));

CREATE TRIGGER confirm_preview_save AFTER UPDATE OF save_event ON cloud_preview
WHEN NEW.save_event IS NOT NULL
BEGIN
  UPDATE cloud_activity SET outcome='ok' WHERE owner=NEW.owner AND id=NEW.save_event;
END;
