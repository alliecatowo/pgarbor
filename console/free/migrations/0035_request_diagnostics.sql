-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Public correlation IDs stay separate from private compute metering markers.
ALTER TABLE cloud_activity ADD COLUMN request_id TEXT;
ALTER TABLE cloud_activity ADD COLUMN compute_trace TEXT;
CREATE UNIQUE INDEX activity_request_id ON cloud_activity(request_id) WHERE request_id IS NOT NULL;
