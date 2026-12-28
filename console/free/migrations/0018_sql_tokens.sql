-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE sql_key (
  id TEXT PRIMARY KEY,
  owner TEXT NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
  digest TEXT NOT NULL UNIQUE,
  writable INTEGER NOT NULL CHECK(writable IN (0,1)),
  expires INTEGER NOT NULL DEFAULT (unixepoch()+86400),
  last_read INTEGER
);
CREATE INDEX sql_key_owner ON sql_key(owner);
ALTER TABLE cloud_activity ADD COLUMN client_id TEXT;
