-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Only closed UTC days after rollout can contribute to a full comparison.
ALTER TABLE meter_start ADD COLUMN transfer_start TEXT;
UPDATE meter_start SET transfer_start=date('now');
DROP TRIGGER start_meter;
CREATE TRIGGER start_meter AFTER INSERT ON user
BEGIN
 INSERT INTO meter_start(owner,day,report_id,transfer_start)
 VALUES(NEW.id,date('now'),'meter_'||lower(hex(randomblob(16))),date('now'));
END;
CREATE TABLE response_meter (
 owner TEXT NOT NULL REFERENCES user(id) ON DELETE CASCADE,
 day TEXT NOT NULL,
 scope TEXT NOT NULL CHECK(scope IN ('sql','file','backup','monitor','api')),
 bytes INTEGER NOT NULL CHECK(bytes>0),
 PRIMARY KEY(owner,day,scope)
);
CREATE INDEX response_expiry ON response_meter(day);
