-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Retain the restore category for old gateways. Never log snapshot labels.
ALTER TABLE cloud_activity ADD COLUMN rewind INTEGER NOT NULL DEFAULT 0
  CHECK(rewind IN (0,1) AND (rewind=0 OR operation='restore'));
