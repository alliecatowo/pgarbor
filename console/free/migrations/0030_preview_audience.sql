-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- No credentials or permissions. Only an authorized insert creates a grant.
CREATE TABLE preview_audience (
  preview TEXT PRIMARY KEY NOT NULL REFERENCES cloud_preview(id) ON DELETE CASCADE,
  id TEXT NOT NULL UNIQUE
);
CREATE TRIGGER consume_preview_audience AFTER INSERT ON preview_sql_key
BEGIN
  DELETE FROM preview_audience WHERE preview=NEW.preview AND id=NEW.id;
END;
