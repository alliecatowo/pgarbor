-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Replace the single-owner key and the project-wide preview name key together.
-- Keep both FK trees intact until all four copies have succeeded.
CREATE TABLE github_access_new (
  owner TEXT NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
  id TEXT PRIMARY KEY NOT NULL,
  repository TEXT NOT NULL COLLATE NOCASE,
  repository_id TEXT NOT NULL,
  repository_owner_id TEXT NOT NULL,
  expires INTEGER NOT NULL DEFAULT (unixepoch()+2592000),
  previews INTEGER NOT NULL DEFAULT 0 CHECK(previews IN (0,1)),
  queries INTEGER NOT NULL DEFAULT 1 CHECK(queries IN (0,1)),
  CHECK(queries OR previews),
  UNIQUE(owner,id),
  UNIQUE(owner,repository),
  UNIQUE(owner,repository_id)
);
INSERT INTO github_access_new
 SELECT owner,id,repository,repository_id,repository_owner_id,expires,previews,1 FROM github_access;

CREATE TABLE github_delivery_new (
  connection TEXT NOT NULL REFERENCES github_access_new(id) ON DELETE CASCADE,
  token_id TEXT NOT NULL,
  expires INTEGER NOT NULL,
  PRIMARY KEY(connection,token_id)
);
INSERT INTO github_delivery_new SELECT connection,token_id,expires FROM github_delivery;

CREATE TABLE cloud_preview_new (
  id TEXT PRIMARY KEY,
  owner TEXT NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
  connection TEXT,
  name TEXT NOT NULL,
  source_revision INTEGER NOT NULL,
  save_event INTEGER,
  revision INTEGER NOT NULL DEFAULT 1,
  image BLOB NOT NULL CHECK(length(image) BETWEEN 1 AND 1048576),
  expires INTEGER NOT NULL,
  FOREIGN KEY(owner,connection) REFERENCES github_access_new(owner,id) ON DELETE CASCADE,
  UNIQUE(owner,connection,name)
);
INSERT INTO cloud_preview_new
 SELECT id,owner,connection,name,source_revision,save_event,revision,image,expires FROM cloud_preview;

CREATE TABLE preview_review_new (
  id TEXT PRIMARY KEY,
  preview TEXT NOT NULL REFERENCES cloud_preview_new(id) ON DELETE CASCADE,
  member TEXT NOT NULL REFERENCES team_member(id) ON DELETE CASCADE,
  recipient TEXT NOT NULL REFERENCES user(id) ON DELETE CASCADE,
  revision INTEGER NOT NULL,
  decision TEXT CHECK(decision IN ('approved','changes')),
  note TEXT NOT NULL DEFAULT '' CHECK(length(note)<=500),
  reviewed INTEGER,
  UNIQUE(preview,recipient)
);
INSERT INTO preview_review_new
 SELECT id,preview,member,recipient,revision,decision,note,reviewed FROM preview_review;

DROP VIEW active_review;
DROP VIEW live_preview;
DROP TABLE preview_review;
DROP TABLE cloud_preview;
DROP TABLE github_delivery;
DROP TABLE github_access;
ALTER TABLE github_access_new RENAME TO github_access;
ALTER TABLE github_delivery_new RENAME TO github_delivery;
ALTER TABLE cloud_preview_new RENAME TO cloud_preview;
ALTER TABLE preview_review_new RENAME TO preview_review;
CREATE UNIQUE INDEX manual_preview_name ON cloud_preview(owner,name) WHERE connection IS NULL;
CREATE INDEX preview_expiry ON cloud_preview(expires);
CREATE INDEX reviews_by_member ON preview_review(member);
CREATE INDEX reviews_by_recipient ON preview_review(recipient);

CREATE VIEW live_preview AS
  SELECT p.*,g.repository FROM cloud_preview p
  LEFT JOIN github_access g ON g.owner=p.owner AND g.id=p.connection
  WHERE p.expires>unixepoch() AND (p.connection IS NULL OR (g.previews=1 AND g.expires>unixepoch()));

CREATE TRIGGER confirm_preview_save AFTER UPDATE OF save_event ON cloud_preview
WHEN NEW.save_event IS NOT NULL
BEGIN
  UPDATE cloud_activity SET outcome='ok' WHERE owner=NEW.owner AND id=NEW.save_event;
END;

CREATE VIEW active_review AS
SELECT r.id,r.member,r.preview,r.revision,r.recipient,p.owner,
       coalesce(p.repository || ' · ','') || p.name AS name,p.expires,
       r.decision,r.note,r.reviewed,t.name team,u.name reviewer
FROM preview_review r JOIN live_preview p ON p.id=r.preview AND p.revision=r.revision
JOIN team_member m ON m.id=r.member AND m.recipient=r.recipient AND m.accepted=1
JOIN cloud_team t ON t.id=m.team JOIN cloud_org o ON o.id=t.org AND o.owner=p.owner
JOIN user u ON u.id=r.recipient;

CREATE TRIGGER retire_preview_reviews AFTER UPDATE OF revision ON cloud_preview
WHEN OLD.revision<>NEW.revision
BEGIN
  DELETE FROM preview_review WHERE preview=OLD.id;
END;
ALTER TABLE cloud_activity ADD COLUMN repository TEXT;
