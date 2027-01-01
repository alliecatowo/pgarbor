-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Every transition advances the version. Work from before a pause must
-- remain invalid even after a rapid resume with the same credential.
ALTER TABLE sql_key ADD COLUMN paused_at INTEGER;
ALTER TABLE sql_key ADD COLUMN access_version INTEGER NOT NULL DEFAULT 0;
ALTER TABLE preview_sql_key ADD COLUMN paused_at INTEGER;
ALTER TABLE preview_sql_key ADD COLUMN access_version INTEGER NOT NULL DEFAULT 0;

-- Keep legacy readers behind the same pause and scope checks.
DROP VIEW enabled_sql_key;
DROP VIEW authorized_sql_key;
DROP VIEW metered_sql_key;
DROP VIEW active_sql_key;

CREATE VIEW metered_sql_key AS
  SELECT k.id,k.digest,k.owner,NULL AS preview,k.writable,w.revision,k.vercel,k.branch_name,k.access_version
  FROM sql_key k JOIN workspace w ON w.owner=k.owner
  WHERE k.paused_at IS NULL AND k.expires>unixepoch() AND k.owner NOT IN (SELECT owner FROM integration_pause)
  UNION ALL
  SELECT k.id,k.digest,p.owner,k.preview,k.writable,p.revision,k.vercel,k.branch_name,k.access_version
  FROM preview_sql_key k JOIN live_preview p ON p.id=k.preview
  WHERE k.paused_at IS NULL AND k.expires>unixepoch() AND p.owner NOT IN (SELECT owner FROM integration_pause);

CREATE VIEW authorized_sql_key AS
  SELECT id,digest,owner,preview,writable,revision,vercel,branch_name FROM metered_sql_key a WHERE
    (a.preview IS NULL AND EXISTS(SELECT 1 FROM sql_key k WHERE k.id=a.id AND k.daily_limit IS NULL))
    OR (a.preview IS NOT NULL AND EXISTS(SELECT 1 FROM preview_sql_key k WHERE k.id=a.id AND k.daily_limit IS NULL));
CREATE VIEW enabled_sql_key AS
  SELECT id,digest,owner,preview,writable,revision,vercel
  FROM authorized_sql_key WHERE branch_name IS NULL;
CREATE VIEW active_sql_key AS SELECT * FROM enabled_sql_key;

CREATE TRIGGER log_sql_key_pause AFTER UPDATE OF paused_at ON sql_key
WHEN NEW.paused_at IS NOT OLD.paused_at
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations','Project SQL connection ' ||
    CASE WHEN NEW.paused_at IS NULL THEN 'resumed' ELSE 'paused' END,
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_preview_sql_key_pause AFTER UPDATE OF paused_at ON preview_sql_key
WHEN NEW.paused_at IS NOT OLD.paused_at
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations','Preview SQL connection ' ||
    CASE WHEN NEW.paused_at IS NULL THEN 'resumed' ELSE 'paused' END,
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=(SELECT owner FROM cloud_preview WHERE id=NEW.preview) AND name NOT GLOB 'work.*';
END;
