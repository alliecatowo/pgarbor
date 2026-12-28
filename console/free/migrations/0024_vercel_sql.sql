-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Federated rows use a non-hash digest so older gateways cannot accept
-- them as password credentials. Keep the existing expiry and save guards.
ALTER TABLE sql_key ADD COLUMN vercel TEXT;
ALTER TABLE preview_sql_key ADD COLUMN vercel TEXT;
DROP VIEW active_sql_key;
CREATE VIEW active_sql_key AS
  SELECT k.id,k.digest,k.owner,NULL AS preview,k.writable,w.revision,k.vercel
  FROM sql_key k JOIN workspace w ON w.owner=k.owner WHERE k.expires>unixepoch()
  UNION ALL
  SELECT k.id,k.digest,p.owner,k.preview,k.writable,p.revision,k.vercel
  FROM preview_sql_key k JOIN live_preview p ON p.id=k.preview WHERE k.expires>unixepoch();
