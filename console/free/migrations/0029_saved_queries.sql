-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Explicit owner saves only. Kept outside all database images and history.
CREATE TABLE saved_query (
  id TEXT PRIMARY KEY,
  owner TEXT NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
  title TEXT NOT NULL COLLATE NOCASE CHECK(length(title) BETWEEN 1 AND 64),
  statement TEXT NOT NULL CHECK(length(statement) BETWEEN 1 AND 8192),
  version INTEGER NOT NULL DEFAULT 1,
  updated INTEGER NOT NULL DEFAULT (unixepoch()),
  UNIQUE(owner,title)
);
