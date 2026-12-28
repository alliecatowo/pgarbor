-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Keep grants, review records and database files intact during an incident.
CREATE TABLE integration_pause (
  owner TEXT PRIMARY KEY NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
  id TEXT NOT NULL UNIQUE,
  started INTEGER NOT NULL DEFAULT (unixepoch())
);
CREATE VIEW enabled_sql_key AS
  SELECT * FROM active_sql_key WHERE owner NOT IN (SELECT owner FROM integration_pause);
CREATE VIEW enabled_repository AS
  SELECT * FROM github_access WHERE expires>unixepoch()
    AND owner NOT IN (SELECT owner FROM integration_pause);
CREATE VIEW enabled_backup AS
  SELECT * FROM github_backup WHERE expires>unixepoch()
    AND owner NOT IN (SELECT owner FROM integration_pause);
-- Recheck admission after the GitHub signing keys have been fetched.
CREATE TRIGGER pause_github_delivery BEFORE INSERT ON github_delivery
WHEN NOT EXISTS(SELECT 1 FROM enabled_repository WHERE id=NEW.connection)
BEGIN SELECT RAISE(IGNORE); END;

-- A new grant after review must force a fresh inventory before resuming.
CREATE TRIGGER review_new_project_key AFTER INSERT ON sql_key
BEGIN UPDATE integration_pause SET id=lower(hex(randomblob(16))) WHERE owner=NEW.owner; END;
CREATE TRIGGER review_new_preview_key AFTER INSERT ON preview_sql_key
BEGIN UPDATE integration_pause SET id=lower(hex(randomblob(16))) WHERE owner=(SELECT owner FROM cloud_preview WHERE id=NEW.preview); END;
CREATE TRIGGER review_new_metrics_key AFTER INSERT ON metrics_key
BEGIN UPDATE integration_pause SET id=lower(hex(randomblob(16))) WHERE owner=NEW.owner; END;
CREATE TRIGGER review_new_repository AFTER INSERT ON github_access
BEGIN UPDATE integration_pause SET id=lower(hex(randomblob(16))) WHERE owner=NEW.owner; END;
CREATE TRIGGER review_new_backup AFTER INSERT ON github_backup
BEGIN UPDATE integration_pause SET id=lower(hex(randomblob(16))) WHERE owner=NEW.owner; END;
