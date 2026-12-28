-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- A random, per-admission correlation value crosses the SQL service binding.
-- No account, database, team, repository or SQL identifiers cross in the log.
ALTER TABLE query_budget ADD COLUMN trace TEXT;
ALTER TABLE request_meter ADD COLUMN trace TEXT;
CREATE UNIQUE INDEX admission_trace ON request_meter(trace) WHERE trace IS NOT NULL;
DROP TRIGGER meter_first_request;
DROP TRIGGER meter_next_request;
CREATE TRIGGER meter_first_request AFTER INSERT ON query_budget
WHEN NEW.used>0
BEGIN
  INSERT INTO request_meter(owner,day,scope,units,trace)
    VALUES(NEW.owner,NEW.day,NEW.scope,NEW.used,NEW.trace);
END;
CREATE TRIGGER meter_next_request AFTER UPDATE OF used ON query_budget
WHEN NEW.day<>OLD.day OR NEW.used>OLD.used
BEGIN
  -- Older gateways leave the token unchanged during a rolling deployment.
  INSERT INTO request_meter(owner,day,scope,units,trace)
    VALUES(NEW.owner,NEW.day,NEW.scope,CASE WHEN NEW.day=OLD.day THEN NEW.used-OLD.used ELSE NEW.used END,
      CASE WHEN NEW.trace IS NOT OLD.trace THEN NEW.trace END);
END;

CREATE TABLE sql_timing (
  admission INTEGER PRIMARY KEY REFERENCES request_meter(id) ON DELETE CASCADE,
  cpu_ms INTEGER NOT NULL CHECK(cpu_ms>=0),
  wall_ms INTEGER NOT NULL CHECK(wall_ms>=0)
);

-- A non-secret reporting label lets an operator reject mixed account exports.
ALTER TABLE meter_start ADD COLUMN report_id TEXT;
UPDATE meter_start SET report_id='meter_'||lower(hex(randomblob(16)));
DROP TRIGGER start_meter;
CREATE TRIGGER start_meter AFTER INSERT ON user
BEGIN
  INSERT INTO meter_start(owner,day,report_id) VALUES(NEW.id,date('now'),'meter_'||lower(hex(randomblob(16))));
END;
