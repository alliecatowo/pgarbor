-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
ALTER TABLE preview_plan ADD COLUMN receipt TEXT;
ALTER TABLE cloud_preview ADD COLUMN receipt TEXT;
ALTER TABLE preview_review ADD COLUMN share_receipt INTEGER NOT NULL DEFAULT 0 CHECK(share_receipt IN (0,1));

-- Also protect writes made by older gateway versions during deployment.
CREATE TRIGGER invalidate_migration_receipt AFTER UPDATE OF revision ON cloud_preview
WHEN NEW.receipt IS NOT NULL AND json_extract(NEW.receipt,'$.revision') IS NOT NEW.revision
BEGIN
  UPDATE cloud_preview SET receipt=NULL WHERE id=NEW.id;
END;
