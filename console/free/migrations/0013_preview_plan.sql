-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE preview_plan (
  owner TEXT PRIMARY KEY REFERENCES workspace(owner) ON DELETE CASCADE,
  id TEXT NOT NULL UNIQUE,
  preview TEXT NOT NULL REFERENCES cloud_preview(id) ON DELETE CASCADE,
  revision INTEGER NOT NULL,
  branch TEXT NOT NULL,
  expires INTEGER NOT NULL,
  image BLOB NOT NULL CHECK(length(image) BETWEEN 1 AND 1048576)
);
CREATE INDEX plan_preview ON preview_plan(preview);
CREATE INDEX plan_expiry ON preview_plan(expires);

CREATE TRIGGER retire_preview_plan AFTER UPDATE OF revision ON cloud_preview
WHEN NEW.revision<>OLD.revision
BEGIN
  -- Regular saves supply their own activity event. A plan promotion has none.
  INSERT INTO cloud_activity(owner,operation,source,preview,branch,repository,outcome)
    SELECT OLD.owner,'save','console',OLD.name,p.branch,g.repository,'ok'
    FROM preview_plan p LEFT JOIN github_access g ON g.id=OLD.connection
    WHERE p.preview=OLD.id AND NEW.save_event IS NULL;
  DELETE FROM preview_plan WHERE preview=OLD.id;
END;
