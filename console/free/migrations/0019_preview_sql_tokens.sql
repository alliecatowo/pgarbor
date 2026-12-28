-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Older gateways only read sql_key. They cannot treat a preview key as a project grant.
CREATE TABLE preview_sql_key (
  id TEXT PRIMARY KEY NOT NULL,
  preview TEXT NOT NULL REFERENCES cloud_preview(id) ON DELETE CASCADE,
  digest TEXT NOT NULL UNIQUE,
  writable INTEGER NOT NULL CHECK(writable IN (0,1)),
  expires INTEGER NOT NULL,
  last_read INTEGER
);
CREATE INDEX preview_sql_key_by_preview ON preview_sql_key(preview);
CREATE VIEW active_sql_key AS
  SELECT k.id,k.digest,k.owner,NULL AS preview,k.writable,w.revision
  FROM sql_key k JOIN workspace w ON w.owner=k.owner WHERE k.expires>unixepoch()
  UNION ALL
  SELECT k.id,k.digest,p.owner,k.preview,k.writable,p.revision
  FROM preview_sql_key k JOIN live_preview p ON p.id=k.preview WHERE k.expires>unixepoch();
