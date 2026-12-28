-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Personal history survives workspace replacement. Account deletion erases it.
-- Keep the ordering key private and issue an opaque event ID for export deduplication.
CREATE TABLE security_event (
  seq INTEGER PRIMARY KEY,
  event TEXT NOT NULL UNIQUE DEFAULT (lower(hex(randomblob(16)))),
  owner TEXT NOT NULL REFERENCES user(id) ON DELETE CASCADE,
  occurred INTEGER NOT NULL DEFAULT (unixepoch()),
  area TEXT NOT NULL CHECK(area IN ('Identity','Sessions','Integrations','Sharing','Project')),
  action TEXT NOT NULL,
  ref TEXT CHECK(ref IS NULL OR (length(ref)=8 AND ref NOT GLOB '*[^a-f0-9]*'))
);
CREATE INDEX security_event_owner ON security_event(owner,seq DESC);
CREATE TRIGGER cap_security_event AFTER INSERT ON security_event
BEGIN
  DELETE FROM security_event WHERE owner=NEW.owner AND seq<=(
    SELECT seq FROM security_event WHERE owner=NEW.owner ORDER BY seq DESC LIMIT 1 OFFSET 200
  );
END;

CREATE TRIGGER log_session_added AFTER INSERT ON session
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Sessions','Session started'
  FROM user WHERE id=NEW.userId AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_passkey_added AFTER INSERT ON passkey
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Identity','Passkey added'
  FROM user WHERE id=NEW.userId AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_github_added AFTER INSERT ON account
WHEN NEW.providerId='github'
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Identity','GitHub sign-in added'
  FROM user WHERE id=NEW.userId AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_recovery_added AFTER INSERT ON account_recovery
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Identity','Recovery code added'
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_session_removed AFTER DELETE ON session
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Sessions','Session removed'
  FROM user WHERE id=OLD.userId AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_passkey_removed AFTER DELETE ON passkey
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Identity','Passkey removed'
  FROM user WHERE id=OLD.userId AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_github_removed AFTER DELETE ON account
WHEN OLD.providerId='github'
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Identity','GitHub sign-in removed'
  FROM user WHERE id=OLD.userId AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_recovery_removed AFTER DELETE ON account_recovery
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Identity','Recovery code removed'
  FROM user WHERE id=OLD.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_recovery_replaced AFTER UPDATE OF digest ON account_recovery
WHEN OLD.digest<>NEW.digest
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Identity','Recovery code replaced'
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_password_set AFTER INSERT ON account
WHEN NEW.providerId='credential' AND NEW.password IS NOT NULL
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Identity','Password set'
  FROM user WHERE id=NEW.userId AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_password_changed AFTER UPDATE OF password ON account
WHEN NEW.providerId='credential' AND NEW.password IS NOT OLD.password
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Identity','Password changed'
  FROM user WHERE id=NEW.userId AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_mail_verified AFTER UPDATE OF verified ON login_address
WHEN OLD.verified IS NULL AND NEW.verified IS NOT NULL
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Identity','Sign-in address verified'
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_mail_removed AFTER DELETE ON login_address
WHEN OLD.verified IS NOT NULL
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Identity','Sign-in address removed'
  FROM user WHERE id=OLD.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_project_added AFTER INSERT ON workspace
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Project','Project added'
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_pause_added AFTER INSERT ON integration_pause
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Integrations','Integrations paused'
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_metrics_key_added AFTER INSERT ON metrics_key
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations','Monitoring token added',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_github_access_added AFTER INSERT ON github_access
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations','GitHub workflow added',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_github_backup_added AFTER INSERT ON github_backup
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations','Backup connection added',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_sql_key_added AFTER INSERT ON sql_key
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations',CASE WHEN NEW.vercel IS NULL THEN 'Project SQL token' ELSE 'Project Vercel grant' END
    || CASE WHEN NEW.writable=1 THEN ' (read and save)' ELSE ' (read only)' END || ' added',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_preview_sql_key_added AFTER INSERT ON preview_sql_key
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations',CASE WHEN NEW.vercel IS NULL THEN 'Preview SQL token' ELSE 'Preview Vercel grant' END
    || CASE WHEN NEW.writable=1 THEN ' (read and save)' ELSE ' (read only)' END || ' added',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=(SELECT owner FROM cloud_preview WHERE id=NEW.preview) AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_editor_added AFTER INSERT ON cloud_editor
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Sharing','Editor access added',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_membership_added AFTER INSERT ON team_member
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Sharing','Team invitation created',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=(SELECT o.owner FROM cloud_org o JOIN cloud_team t ON t.org=o.id WHERE t.id=NEW.team) AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_team_added AFTER INSERT ON cloud_team
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Sharing','Team added',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=(SELECT owner FROM cloud_org WHERE id=NEW.org) AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_org_added AFTER INSERT ON cloud_org
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Sharing','Organization added',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_project_removed AFTER DELETE ON workspace
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Project','Project removed'
  FROM user WHERE id=OLD.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_pause_removed AFTER DELETE ON integration_pause
WHEN EXISTS(SELECT 1 FROM workspace WHERE owner=OLD.owner)
BEGIN
  INSERT INTO security_event(owner,area,action)
  SELECT id,'Integrations','Integrations resumed'
  FROM user WHERE id=OLD.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_metrics_key_removed AFTER DELETE ON metrics_key
WHEN EXISTS(SELECT 1 FROM workspace WHERE owner=OLD.owner)
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations','Monitoring token removed',
    CASE WHEN length(OLD.id)=36 AND substr(OLD.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(OLD.id,1,8) END
  FROM user WHERE id=OLD.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_github_access_removed AFTER DELETE ON github_access
WHEN EXISTS(SELECT 1 FROM workspace WHERE owner=OLD.owner)
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations','GitHub workflow removed',
    CASE WHEN length(OLD.id)=36 AND substr(OLD.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(OLD.id,1,8) END
  FROM user WHERE id=OLD.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_github_backup_removed AFTER DELETE ON github_backup
WHEN EXISTS(SELECT 1 FROM workspace WHERE owner=OLD.owner)
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations','Backup connection removed',
    CASE WHEN length(OLD.id)=36 AND substr(OLD.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(OLD.id,1,8) END
  FROM user WHERE id=OLD.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_sql_key_removed AFTER DELETE ON sql_key
WHEN EXISTS(SELECT 1 FROM workspace WHERE owner=OLD.owner)
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations',CASE WHEN OLD.vercel IS NULL THEN 'Project SQL token' ELSE 'Project Vercel grant' END
    || CASE WHEN OLD.writable=1 THEN ' (read and save)' ELSE ' (read only)' END || ' removed',
    CASE WHEN length(OLD.id)=36 AND substr(OLD.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(OLD.id,1,8) END
  FROM user WHERE id=OLD.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_preview_sql_key_removed AFTER DELETE ON preview_sql_key
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations',CASE WHEN OLD.vercel IS NULL THEN 'Preview SQL token' ELSE 'Preview Vercel grant' END
    || CASE WHEN OLD.writable=1 THEN ' (read and save)' ELSE ' (read only)' END || ' removed',
    CASE WHEN length(OLD.id)=36 AND substr(OLD.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(OLD.id,1,8) END
  FROM user WHERE id=(SELECT owner FROM cloud_preview WHERE id=OLD.preview) AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_editor_removed AFTER DELETE ON cloud_editor
WHEN EXISTS(SELECT 1 FROM workspace WHERE owner=OLD.owner)
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Sharing','Editor access removed',
    CASE WHEN length(OLD.id)=36 AND substr(OLD.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(OLD.id,1,8) END
  FROM user WHERE id=OLD.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_membership_removed AFTER DELETE ON team_member
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Sharing','Team membership or invitation removed',
    CASE WHEN length(OLD.id)=36 AND substr(OLD.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(OLD.id,1,8) END
  FROM user WHERE id=(SELECT o.owner FROM cloud_org o JOIN cloud_team t ON t.org=o.id WHERE t.id=OLD.team) AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_team_removed AFTER DELETE ON cloud_team
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Sharing','Team removed',
    CASE WHEN length(OLD.id)=36 AND substr(OLD.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(OLD.id,1,8) END
  FROM user WHERE id=(SELECT owner FROM cloud_org WHERE id=OLD.org) AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_org_removed AFTER DELETE ON cloud_org
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Sharing','Organization removed',
    CASE WHEN length(OLD.id)=36 AND substr(OLD.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(OLD.id,1,8) END
  FROM user WHERE id=OLD.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_invite_accepted AFTER UPDATE OF accepted ON team_member
WHEN NEW.accepted=1 AND OLD.accepted=0
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Sharing','Team invitation accepted',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=(SELECT o.owner FROM cloud_org o JOIN cloud_team t ON t.org=o.id WHERE t.id=NEW.team) AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_share_changed AFTER UPDATE OF revision,expires ON team_member
WHEN NEW.revision IS NOT OLD.revision OR NEW.expires IS NOT OLD.expires
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Sharing',CASE WHEN NEW.revision IS NULL THEN 'Shared save cleared' ELSE 'Save shared' END,
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=(SELECT o.owner FROM cloud_org o JOIN cloud_team t ON t.org=o.id WHERE t.id=NEW.team) AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_editor_renewed AFTER UPDATE OF id,expires ON cloud_editor
WHEN NEW.id<>OLD.id OR NEW.expires<>OLD.expires
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Sharing','Editor access renewed',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

-- The parent preview is no longer visible to cascaded key deletes.
CREATE TRIGGER log_preview_key_cleanup BEFORE DELETE ON cloud_preview
WHEN EXISTS(SELECT 1 FROM workspace WHERE owner=OLD.owner)
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT OLD.owner,'Integrations','Preview access removed with preview',
    CASE WHEN length(id)=36 AND substr(id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(id,1,8) END
  FROM preview_sql_key WHERE preview=OLD.id;
END;

CREATE TRIGGER log_review_added AFTER INSERT ON preview_review
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT owner,'Sharing','Preview review access added',
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM cloud_preview WHERE id=NEW.preview;
END;

CREATE TRIGGER log_review_removed AFTER DELETE ON preview_review
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT owner,'Sharing','Preview review access removed',
    CASE WHEN length(OLD.id)=36 AND substr(OLD.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(OLD.id,1,8) END
  FROM cloud_preview WHERE id=OLD.preview AND owner IN (SELECT id FROM user);
END;
