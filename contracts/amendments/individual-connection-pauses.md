# Pause one Cloud SQL connection

The owner inventory at GET /api/free/integrations adds nullable Unix seconds `paused_at` and integer `access_version` to each app. POST to the same route with the current X-Revision, session and JSON fields `action` (pause-app or resume-app), `password`, `id` (grant UUID), `preview` (UUID or null for project) and `version` (observed access_version).

A successful transition returns 204, records a security event and increments the version. A stale version, wrong scope, expired grant, duplicate transition or individual resume during a global pause returns 409. Existing password, throttle and session requirements apply. A global resume preserves individual pauses.

Paused grants cannot inspect connections or execute SQL (401). Admission, result and save checks use the version observed at authentication, including for Vercel grants. Already committed writes stand. Pausing does not refund usage, extend expiry or change scope. Individual pauses are reflected in access reviews and excluded from capped and exhausted connection metrics. Migration 0041 precedes Worker rollout.
