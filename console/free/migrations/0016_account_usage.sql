-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Charge attribution belongs to the account whose allowance was reserved.
-- No SQL, project IDs, repository names or collaborator identities here.
ALTER TABLE query_budget ADD COLUMN scope TEXT NOT NULL DEFAULT 'unclassified';
CREATE TABLE request_meter (
  id INTEGER PRIMARY KEY,
  owner TEXT NOT NULL REFERENCES user(id) ON DELETE CASCADE,
  day TEXT NOT NULL,
  scope TEXT NOT NULL,
  units INTEGER NOT NULL CHECK(units BETWEEN 1 AND 120)
);
CREATE INDEX account_requests ON request_meter(owner,day,scope);
CREATE INDEX request_expiry ON request_meter(day);
INSERT INTO request_meter(owner,day,scope,units)
  SELECT owner,day,'unclassified',used FROM query_budget WHERE day=date('now') AND used>0;
CREATE TRIGGER meter_first_request AFTER INSERT ON query_budget
WHEN NEW.used>0
BEGIN
  INSERT INTO request_meter(owner,day,scope,units) VALUES(NEW.owner,NEW.day,NEW.scope,NEW.used);
END;
CREATE TRIGGER meter_next_request AFTER UPDATE OF used ON query_budget
WHEN NEW.day<>OLD.day OR NEW.used>OLD.used
BEGIN
  INSERT INTO request_meter(owner,day,scope,units)
    VALUES(NEW.owner,NEW.day,NEW.scope,CASE WHEN NEW.day=OLD.day THEN NEW.used-OLD.used ELSE NEW.used END);
END;

-- Count logical database images, including expired copies until swept.
CREATE INDEX account_previews ON cloud_preview(owner);
CREATE VIEW image_usage AS
  SELECT w.owner,length(w.image) current_bytes,
    coalesce((SELECT sum(length(h.image)) FROM workspace_history h WHERE h.owner=w.owner),0) history_bytes,
    coalesce((SELECT length(c.image) FROM editor_checkpoint c WHERE c.owner=w.owner),0) checkpoint_bytes,
    coalesce((SELECT sum(length(p.image)) FROM cloud_preview p WHERE p.owner=w.owner),0) preview_bytes,
    coalesce((SELECT length(t.image) FROM preview_plan t WHERE t.owner=w.owner),0) staged_bytes
  FROM workspace w;
CREATE TABLE image_sample (
  owner TEXT NOT NULL REFERENCES user(id) ON DELETE CASCADE,
  hour INTEGER NOT NULL,
  bytes INTEGER NOT NULL,
  PRIMARY KEY(owner,hour)
);
CREATE INDEX sample_expiry ON image_sample(hour);

-- Left edge of coverage for exports, including accounts created later.
CREATE TABLE meter_start (
  owner TEXT PRIMARY KEY REFERENCES user(id) ON DELETE CASCADE,
  day TEXT NOT NULL
);
INSERT INTO meter_start SELECT id,date('now') FROM user;
CREATE TRIGGER start_meter AFTER INSERT ON user
BEGIN
  INSERT INTO meter_start(owner,day) VALUES(NEW.id,date('now'));
END;
