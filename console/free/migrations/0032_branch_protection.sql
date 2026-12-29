-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Project access policy lives outside images, previews and restore history.
CREATE TABLE branch_protection (
  owner TEXT NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
  branch TEXT NOT NULL CHECK(length(branch) BETWEEN 1 AND 64),
  id TEXT NOT NULL UNIQUE,
  PRIMARY KEY(owner,branch)
);
CREATE TRIGGER log_branch_protection AFTER INSERT ON branch_protection
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  VALUES(NEW.owner,'Project','Owner-only branch saves enabled',substr(NEW.id,1,8));
END;
CREATE TRIGGER log_branch_unprotected AFTER DELETE ON branch_protection
WHEN EXISTS(SELECT 1 FROM workspace WHERE owner=OLD.owner)
BEGIN
  INSERT INTO security_event(owner,area,action,ref)
  VALUES(OLD.owner,'Project','Owner-only branch saves removed',substr(OLD.id,1,8));
END;
