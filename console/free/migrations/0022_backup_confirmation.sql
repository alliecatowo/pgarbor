-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
ALTER TABLE github_backup ADD COLUMN run_attempt TEXT;
ALTER TABLE github_backup ADD COLUMN pending_digest TEXT;
ALTER TABLE github_backup ADD COLUMN confirmed INTEGER;
ALTER TABLE github_backup ADD COLUMN confirmed_revision INTEGER;
ALTER TABLE github_backup ADD COLUMN confirmed_run TEXT;
ALTER TABLE github_backup ADD COLUMN artifact TEXT;
ALTER TABLE github_backup ADD COLUMN confirmed_digest TEXT;

-- Backup authorizations have a fixed 30-day lifetime. Include schedules that
-- have never run and preserve the previous receipt through a failed retry.
CREATE VIEW backup_health AS
 SELECT *, unixepoch() AS checked,
   unixepoch()-coalesce(confirmed,expires-2592000)>129600 AS overdue,
   coalesce(attempted>coalesce(confirmed,0) AND attempted<=unixepoch()-900,0) AS stalled
 FROM github_backup;
