-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE github_access (
  owner TEXT PRIMARY KEY REFERENCES workspace(owner) ON DELETE CASCADE,
  id TEXT NOT NULL UNIQUE,
  repository TEXT NOT NULL,
  repository_id TEXT NOT NULL,
  repository_owner_id TEXT NOT NULL,
  expires INTEGER NOT NULL DEFAULT (unixepoch()+2592000)
);
CREATE TABLE github_delivery (
  connection TEXT NOT NULL REFERENCES github_access(id) ON DELETE CASCADE,
  token_id TEXT NOT NULL,
  expires INTEGER NOT NULL,
  PRIMARY KEY(connection,token_id)
);
ALTER TABLE cloud_activity ADD COLUMN source TEXT NOT NULL DEFAULT 'console' CHECK(source IN ('console','github'));
