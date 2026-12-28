-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE preview_review (
  id TEXT PRIMARY KEY,
  preview TEXT NOT NULL REFERENCES cloud_preview(id) ON DELETE CASCADE,
  member TEXT NOT NULL REFERENCES team_member(id) ON DELETE CASCADE,
  recipient TEXT NOT NULL REFERENCES user(id) ON DELETE CASCADE,
  revision INTEGER NOT NULL,
  decision TEXT CHECK(decision IN ('approved','changes')),
  note TEXT NOT NULL DEFAULT '' CHECK(length(note)<=500),
  reviewed INTEGER,
  UNIQUE(preview,recipient)
);
CREATE INDEX reviews_by_member ON preview_review(member);
CREATE INDEX reviews_by_recipient ON preview_review(recipient);

CREATE VIEW active_review AS
SELECT r.id,r.member,r.preview,r.revision,r.recipient,p.owner,p.name,p.expires,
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
