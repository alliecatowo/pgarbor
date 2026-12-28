-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
ALTER TABLE github_access ADD COLUMN preview_checks INTEGER NOT NULL DEFAULT 0
  CHECK(preview_checks IN (0,1) AND (preview_checks=0 OR previews=1));
