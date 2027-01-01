# Daily limits for Cloud SQL connections

Project and preview app issuance accepts optional `access.daily_limit` alongside `branch` and `writable` for a single named branch. Supply a JSON integer from 1 through 120 or omit it for account limits alone. Invalid limits return 400. Static and Vercel grants follow the same rules. App lists include nullable `daily_limit` and integer `used_today` for the current UTC date.

One admitted SQL batch spends one account request and one connection request atomically. Rejected admission spends neither. Execution errors count. The last admitted save can complete. Reaching either limit returns 429 on subsequent eligible requests until midnight UTC. SQL response usage remains account-wide. Revocation deletes the grant counter and leaves account usage intact.

## Change an existing connection

GET `/api/free/integrations` includes nullable `daily_limit` and integer `used_today` for each app, including paused grants. POST to this route with `action: "limit"`, owner password in `password`, grant UUID in `id`, `preview` (preview UUID or explicit null for the project), `previous` and `limit`. Supply the current project revision in `x-revision`. Both limits must be explicit and different. Null means shared allowance and a number must be an integer from 1 through 120.

The owner session, current revision, single-branch scope, grant identity, target, expiry and previous limit guard one update. Success returns 204. Stale or unavailable grants return 409. The existing credential, usage counter, pause state and expiry remain unchanged. Requests already admitted can finish. Changes record a security event. Access review rows include the configured limit in the access label and exclude volatile usage.

## Monitoring connection capacity

Authenticated Cloud metrics expose two unlabeled Prometheus gauges. `pgarbor_cloud_capped_apps` counts current project and live preview SQL grants with a non-null daily limit. `pgarbor_cloud_exhausted_apps` counts those whose UTC usage day is today and whose admitted request count meets or exceeds that limit. Expired grants are excluded. Removing or raising a cap can reduce the exhausted count before midnight. Both gauges return zero for an empty set. Integration pauses still deny the scrape. No grant identifiers, SQL, branch names or repository names are added to the metrics.
