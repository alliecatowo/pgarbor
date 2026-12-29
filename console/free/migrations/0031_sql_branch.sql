-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Null preserves the existing all-branch grants. A rollback to an older
-- gateway must make newly restricted credentials unusable, never broader.
ALTER TABLE sql_key ADD COLUMN branch_name TEXT;
ALTER TABLE preview_sql_key ADD COLUMN branch_name TEXT;
CREATE VIEW authorized_sql_key AS
  SELECT k.id,k.digest,k.owner,NULL AS preview,k.writable,w.revision,k.vercel,k.branch_name
  FROM sql_key k JOIN workspace w ON w.owner=k.owner
  WHERE k.expires>unixepoch() AND k.owner NOT IN (SELECT owner FROM integration_pause)
  UNION ALL
  SELECT k.id,k.digest,p.owner,k.preview,k.writable,p.revision,k.vercel,k.branch_name
  FROM preview_sql_key k JOIN live_preview p ON p.id=k.preview
  WHERE k.expires>unixepoch() AND p.owner NOT IN (SELECT owner FROM integration_pause);
DROP VIEW enabled_sql_key;
CREATE VIEW enabled_sql_key AS
  SELECT id,digest,owner,preview,writable,revision,vercel
  FROM authorized_sql_key WHERE branch_name IS NULL;
