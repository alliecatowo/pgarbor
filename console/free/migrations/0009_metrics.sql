-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE metrics_key (
  id TEXT PRIMARY KEY,
  owner TEXT NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
  digest TEXT NOT NULL UNIQUE,
  expires INTEGER NOT NULL DEFAULT (unixepoch()+2592000),
  last_read INTEGER
);
CREATE INDEX metrics_key_owner ON metrics_key(owner);
