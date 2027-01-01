-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0

CREATE TRIGGER log_sql_key_limit AFTER UPDATE OF daily_limit ON sql_key
WHEN NEW.daily_limit IS NOT OLD.daily_limit
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations','Project SQL daily limit changed from '
    || coalesce(OLD.daily_limit,'shared') || ' to ' || coalesce(NEW.daily_limit,'shared'),
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=NEW.owner AND name NOT GLOB 'work.*';
END;

CREATE TRIGGER log_preview_sql_key_limit AFTER UPDATE OF daily_limit ON preview_sql_key
WHEN NEW.daily_limit IS NOT OLD.daily_limit
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  SELECT id,'Integrations','Preview SQL daily limit changed from '
    || coalesce(OLD.daily_limit,'shared') || ' to ' || coalesce(NEW.daily_limit,'shared'),
    CASE WHEN length(NEW.id)=36 AND substr(NEW.id,1,8) NOT GLOB '*[^a-f0-9]*' THEN substr(NEW.id,1,8) END
  FROM user WHERE id=(SELECT owner FROM cloud_preview WHERE id=NEW.preview) AND name NOT GLOB 'work.*';
END;
