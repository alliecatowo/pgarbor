-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE cloud_activity (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  owner TEXT NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
  started INTEGER NOT NULL DEFAULT (unixepoch()),
  operation TEXT NOT NULL CHECK(operation IN ('open','run','save','fork','snapshot','restore')),
  outcome TEXT NOT NULL DEFAULT 'pending' CHECK(outcome IN ('pending','ok','failed','conflict','unavailable')),
  elapsed INTEGER,
  rows INTEGER
);
CREATE INDEX activity_by_owner ON cloud_activity(owner,id DESC);
CREATE TRIGGER prune_cloud_activity AFTER INSERT ON cloud_activity
BEGIN
  DELETE FROM cloud_activity WHERE owner=NEW.owner AND id <= (
    SELECT id FROM cloud_activity WHERE owner=NEW.owner ORDER BY id DESC LIMIT 1 OFFSET 240
  );
END;
