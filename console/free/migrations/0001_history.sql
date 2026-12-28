-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE workspace_history (
  owner TEXT NOT NULL REFERENCES workspace(owner) ON DELETE CASCADE,
  revision INTEGER NOT NULL,
  updated TEXT NOT NULL,
  image BLOB NOT NULL CHECK(length(image) BETWEEN 1 AND 1048576),
  PRIMARY KEY (owner, revision)
);

-- Preserve the old image and prune within the same write that advances the head.
CREATE TRIGGER workspace_save_history AFTER UPDATE OF image ON workspace
WHEN OLD.image <> NEW.image
BEGIN
  INSERT INTO workspace_history(owner,revision,updated,image)
    VALUES(OLD.owner, OLD.revision, OLD.updated, OLD.image);
  DELETE FROM workspace_history WHERE owner=OLD.owner AND revision NOT IN (
    SELECT revision FROM workspace_history WHERE owner=OLD.owner
    ORDER BY revision DESC LIMIT 2
  );
END;
