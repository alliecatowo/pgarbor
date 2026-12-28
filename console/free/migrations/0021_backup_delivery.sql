-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE github_backup (
 owner TEXT PRIMARY KEY NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
 id TEXT NOT NULL UNIQUE,
 repository TEXT NOT NULL,
 repository_id TEXT NOT NULL,
 repository_owner_id TEXT NOT NULL,
 recipient TEXT NOT NULL,
 expires INTEGER NOT NULL DEFAULT (unixepoch()+2592000),
 attempted INTEGER,
 exported INTEGER,
 revision INTEGER,
 run_id TEXT
);
