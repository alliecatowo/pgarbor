-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Preserve the exact decimal identifiers and leave historical events unknown.
ALTER TABLE cloud_activity ADD COLUMN github_run TEXT;
ALTER TABLE cloud_activity ADD COLUMN github_attempt TEXT;
ALTER TABLE cloud_activity ADD COLUMN github_revision INTEGER;
