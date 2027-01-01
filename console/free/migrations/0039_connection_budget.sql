-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Keep daily counters with the grant so revocation also removes its usage.
ALTER TABLE sql_key ADD COLUMN daily_limit INTEGER CHECK(daily_limit IS NULL OR (daily_limit BETWEEN 1 AND 120 AND branch_name IS NOT NULL));
ALTER TABLE sql_key ADD COLUMN usage_day TEXT;
ALTER TABLE sql_key ADD COLUMN daily_used INTEGER NOT NULL DEFAULT 0;
ALTER TABLE preview_sql_key ADD COLUMN daily_limit INTEGER CHECK(daily_limit IS NULL OR (daily_limit BETWEEN 1 AND 120 AND branch_name IS NOT NULL));
ALTER TABLE preview_sql_key ADD COLUMN usage_day TEXT;
ALTER TABLE preview_sql_key ADD COLUMN daily_used INTEGER NOT NULL DEFAULT 0;

CREATE VIEW metered_sql_key AS
  SELECT k.id,k.digest,k.owner,NULL AS preview,k.writable,w.revision,k.vercel,k.branch_name
  FROM sql_key k JOIN workspace w ON w.owner=k.owner
  WHERE k.expires>unixepoch() AND k.owner NOT IN (SELECT owner FROM integration_pause)
  UNION ALL
  SELECT k.id,k.digest,p.owner,k.preview,k.writable,p.revision,k.vercel,k.branch_name
  FROM preview_sql_key k JOIN live_preview p ON p.id=k.preview
  WHERE k.expires>unixepoch() AND p.owner NOT IN (SELECT owner FROM integration_pause);

-- Earlier gateways cannot enforce daily limits. Expose only uncapped grants.
DROP VIEW authorized_sql_key;
CREATE VIEW authorized_sql_key AS
  SELECT a.* FROM metered_sql_key a WHERE
    (a.preview IS NULL AND EXISTS(SELECT 1 FROM sql_key k WHERE k.id=a.id AND k.daily_limit IS NULL))
    OR (a.preview IS NOT NULL AND EXISTS(SELECT 1 FROM preview_sql_key k WHERE k.id=a.id AND k.daily_limit IS NULL));
