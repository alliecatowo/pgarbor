# Personal cloud preview

The Next.js console at /console opens personal projects only on the configured production host. The playground and /console?local=1 use local data. Public PR previews have no gateway credentials. The private workforce directory, organization roles and team SQL runners remain independent.

## Runtime

Deploy the Worker separately from Next.js with the pinned Better Auth dependencies in the console lockfile. Use a dedicated D1 database. Apply schema.sql once to an empty database. For both new and existing databases, review pending migrations with `mise exec -- wrangler d1 migrations list pgarbor-free --remote` from console/free. Apply reviewed changes with `mise exec -- wrangler d1 migrations apply pgarbor-free --remote` before deploying the Worker and then Next.js. The auth tables come from Better Auth 1.7.32 with passkeys and database rate limiting. Review schema changes before upgrading. The pilot cap is enforced by a database trigger. Each account holds at most 1 MiB of current data plus two prior images and one editor checkpoint, up to 400 MiB across the pilot before metadata and storage overhead. Migration 0001 starts history on the next changed save. The trigger runs within the update. A failed archive aborts the write. Leave the migration in place if rolling back the Worker. The authenticated user ID scopes every operation and a conditional revision check prevents stale replacement.

Set independent random Worker secrets AUTH_SECRET and GATEWAY. Set PGARBOR_FREE_GATEWAY to the same gateway credential in Vercel production and PGARBOR_FREE_WORKER to the Worker HTTPS origin without a trailing slash. Never put either variable in a client bundle or preview. The gateway restricts host, path, body size, origin and forwarded cookies. The Worker checks the gateway credential, limits traffic and checks the Better Auth session. Direct calls without the gateway receive 404.

Usernames are mapped to internal addresses under users.pgarbor.invalid. Never deliver email to those addresses or auto-link another identity by username. Real email sign-in needs a verified sender, email ownership checks and explicit linking from an authenticated session. Existing workplace OIDC is configured in the [tenant guide](../README.md). Issuing Login with PGArbor tokens to third-party apps still requires client registration, consent, revocation and a separate issuer.

## Cloud SQL

Run `mise run wasm` from the root followed by `mise exec -- node console/free/prepare-sql.mjs`. This wraps the generated bindings in a factory so only compiled code is shared. From console/free deploy `mise exec -- wrangler deploy --config compute/wrangler.jsonc` first. Keep this service private with no routes, secrets or database bindings. Apply the reviewed D1 migrations and deploy the gateway with `mise exec -- wrangler deploy --keep-vars` before releasing the Next.js app. The gateway reserves a daily request before calling the private service. Each request receives one owner's image. Only an explicit save with a matching revision can replace that image. Removing the COMPUTE binding disables queries while preserving ordinary file saves.

Run `mise exec -- node console/scripts/cloud-sql-check.mjs` from the root against the local pair. This uses disposable accounts and blocks browser WASM to verify server execution. Use `mise run test platform` for engine isolation and quota checks without remote credentials.

## Hosted teams

Apply migrations 0006 and 0007 before deploying the gateway. The signed-in account owns at most one organization. The database consumes invitation codes on membership insertion and clears access on workspace update or deletion. The read and copy statements check the same recipient, membership, head and expiry. Sharing requires password confirmation. Reviewers receive the whole file and cannot modify the source. They keep any independent copies. Private deployment OIDC roles remain separate.

Run `mise exec -- node console/scripts/team-policy-check.mjs` for SQLite policy checks. Against the local pair run `mise exec -- node console/scripts/cloud-teams-check.mjs` for two Chrome sessions covering the invitation, review and revocation flow. The latter creates and deletes two test accounts.

A team editor uses the separate /teams/query endpoint with an authenticated recipient, membership-bound grant ID and expected revision. Active editor access spans saves, expires in 24 hours and charges the recipient’s own daily budget. The owner can revoke a grant without removing membership. A new grant gets a new ID. The conditional write rechecks the grant in the database. A trigger preserves the original file on the first changed editor save. Restoring this checkpoint revokes all editors and replaces the image in the same transaction. Removing an organization leaves its owner’s checkpoint intact.

Use `mise exec -- node console/scripts/cloud-teams-check.mjs http://localhost:8149 --editing` for the two-session editor, recovery and revocation check. Allow a minute between browser suites for the request limiter.

## Hosted organization SSO

Apply migration 0008 and deploy the Worker and site first. Confirm the organization ID and authorization to configure its issuer with the organization owner. Restrict the confidential OIDC client to intended employees at the provider. Require verified email, MFA and authorization code flow with S256 PKCE and client_secret_post. The provider must publish its discovery document under the issuer and use HTTPS endpoints on the same origin. The ID token must include a stable subject, email and boolean `email_verified: true`. Register a distinct client per organization with the exact redirect URI, for example `https://pgarbor.vercel.app/api/free/callback/sso-orchard`.

Keep the complete JSON array in the operator’s secret manager. The sign-in code is the slug, 3–32 lowercase letters and internal hyphens. Each organization and slug may appear once. This example uses placeholders.

```json
[
  {
    "slug": "orchard",
    "org": "00000000-0000-4000-8000-000000000000",
    "issuer": "https://identity.example.org/realms/orchard",
    "clientId": "pgarbor-orchard",
    "clientSecret": "<secret manager value>"
  }
]
```

Pipe the registry from a trusted secret manager into `mise run workplace-sso`. The command checks discovery and prints callback addresses. It cannot verify credentials or redirect registration without signing in. To install, pipe the same array into `mise run workplace-sso -- --apply`. This checks the organization IDs against production D1 and sets only WORKPLACE_OIDC on pgarbor-free. Use `--replace` for an existing registry. Include every active provider. Omitted providers lose access on their next project request. To disable the last provider remove the Worker secret. Keep a recovery copy in the secret manager. Never pass credentials as command arguments, commit them or put them in a preview.

Verify an assigned user can sign in and an unverified identity cannot. SSO identities are scoped by organization, provider, issuer, client and subject. Changing a binding creates a distinct identity. Client secret rotation alone preserves membership. Remove old memberships during migrations. Provider tokens and actual email addresses stay out of the account tables. Work profiles count toward the global pilot limit. They can accept team invitations only in the bound organization. Roles still require explicit grants. An existing session can last up to one hour after the provider disables a user. Remove their team memberships immediately. Deleting the organization also removes its work profiles.

Run `mise exec -- node console/scripts/cloud-sso-check.mjs` with Docker, OpenSSL and Chrome for the Worker, SQLite and two isolated Keycloak realms. After installing the console dependencies and building the site, run `cd console && mise exec -- node scripts/cloud-sso-check.mjs --console` to exercise the mobile Next.js flow. This uses ports 8149 and 8792, a disposable SQLite adapter and a local Keycloak container.

## GitHub sign-in

Apply migration 0005 and deploy the gateway and site first. From a trusted checkout on the operator’s Mac, run `mise run github-login`. Confirm **PGArbor Login** as **alliecatowo** in the same browser within an hour. Leave the process running through the return to loopback. No repository installation is needed.

The [GitHub App manifest](https://docs.github.com/en/apps/sharing-github-apps/registering-a-github-app-from-a-manifest) sets the callback to `https://pgarbor.vercel.app/api/free/callback/github`. The helper passes only GITHUB_CLIENT_ID and GITHUB_CLIENT_SECRET to Wrangler over stdin for pgarbor-free. It discards the generated private key and webhook secret. Remove the unused key in GitHub App settings. If setup fails after registration, inspect the app and Worker secret names before creating another registration. The task refuses to overwrite either existing login secret. For rotation use Wrangler secret put with a new client secret from the same app, verify sign-in, then revoke the old secret.

Verify `/api/free/providers` includes `"github":true`. Test a sign-in and a password-confirmed link and unlink. GitHub accounts use the numeric user ID under the reserved gh. prefix. No mailbox matching, repository scopes or persisted GitHub tokens are required. Keep sign-in separate from workflow authorization.

## GitHub workload identity

Apply through migration 0012 before deploying the gateway. The migration replaces the connection and preview uniqueness constraints while preserving delivery receipts, files, revision IDs, permissions and reviews. Keep the gateway on a build that enforces the queries flag after issuing preview-only grants. Earlier builds implicitly allowed queries. Revoking a connection cascades to its copies and reviews. The API returns an array in `connections` plus the first active connection in `connection` for older clients. Run `scripts/cloud-history-check.mjs` for a populated migration test and `scripts/preview-policy-check.mjs` for signed cross-repository tests.

The browser management route requires a session, an owner match and password verification for connection creation. The separate GitHub query route rejects cookies and browser origins. It uses the fixed GitHub issuer and key set, an exact connection audience, immutable repository and owner IDs, the workflow path, main ref, manual event and environment. Each accepted token ID is consumed once in D1. Tokens, passwords and SQL stay out of activity records. See the [operator workflow](../../site/content/docs/platform.md#connect-github-actions). This connection does not sign people in to PGArbor.

## Activity retention

Migration 0003 adds a bounded event table tied to the current workspace. The gateway starts an event and reserves one account request in a D1 batch with the same revision and UTC day. A successful write and its outcome share a second batch. If execution stops before finalization, the pending entry remains unconfirmed. This is operational history, unsuitable for billing or compliance audits. Keep exports private. Event records omit SQL, results, error messages and credentials. Team editor events include the username, team and source branch.

## Local verification

From console/free create an ignored .dev.vars file with ORIGIN=http://localhost:8149, a random AUTH_SECRET and a different random GATEWAY. Use local-only credentials. Run these commands in separate terminals after installing console dependencies.

```sh
mise exec -- wrangler d1 execute pgarbor-free --local --file schema.sql
mise exec -- wrangler d1 migrations apply pgarbor-free --local
mise exec -- wrangler dev --local -c wrangler.jsonc -c compute/wrangler.jsonc --port 8792
```

From the repository root set PGARBOR_FREE_WORKER=http://127.0.0.1:8792 and PGARBOR_FREE_GATEWAY to the local GATEWAY, then run `mise run site dev`. Open localhost, not the numeric address. In a third terminal run `mise exec -- node console/scripts/free-check.mjs`. The browser test creates two disposable accounts and tests password and passkey login, private branch persistence, isolation, conflicting saves and deletion. Never use real customer accounts for this test.

### Hosted metrics

Apply D1 migration 0009 before deploying the gateway and Next.js routes. Keep the scrape endpoint behind the gateway and disable caching. Only token digests are persisted. Treat metrics as private account data. The [collector pack](../ops/hosted) targets one project per stack. The owner can issue two read-only tokens for rotation.

Run `mise exec -- node console/scripts/metrics-policy-check.mjs` from the repository root. The browser check `mise exec -- node console/scripts/cloud-metrics-check.mjs http://localhost:8149` needs the local gateway, site and Chrome. Use https://pgarbor.vercel.app with `--stack` to also test production with an isolated Docker Compose project and Grafana on loopback port 3039. This creates and deletes two disposable accounts.

### Private database previews

Apply migration 0010 before deploying the gateway. The live_preview view rejects expired copies even if garbage collection is delayed. The scheduled handler runs every ten minutes and deletes up to 100 expired rows per invocation. Project deletion cascades to previews and revoking a workflow removes its PR copies. D1 recovery retention is independent of application deletion. A job summary link contains a preview UUID and no credentials.

Run `mise exec -- node console/scripts/preview-policy-check.mjs` for workflow authentication and lifecycle checks. With the local Worker and site running, `mise exec -- node console/scripts/cloud-previews-check.mjs` verifies two accounts, private links, persistent edits, source isolation and download portability in Chrome. Pass https://pgarbor.vercel.app to run against production with disposable accounts.

### Team review of database previews

Apply migration 0011 before deploying the gateway. Each grant identifies a single accepted membership and preview revision. The reviewer can query all branches with disposable writes and submit a decision. The gateway checks the grant during admission and after compute. Saving the preview deletes the prior grants and feedback. Account activity retains the reviewer, team, preview and branch while the event remains in history.

Run `mise exec -- node console/scripts/team-policy-check.mjs` and `mise exec -- node console/scripts/cloud-sso-check.mjs` from the root for authorization and workplace isolation. With the site and gateway running, use `mise exec -- node console/scripts/cloud-teams-check.mjs http://localhost:8149 --reviews` for the mobile browser flow. Space consecutive browser runs at least a minute apart to stay within the IP request limit.

### Preview migration tests

Deploy the private SQL worker with the migrate method, apply 0013 and deploy the gateway before enabling the console UI. The owner-only POST to /api/free/previews/migrate takes the preview ID, branch and an ordered files array. It uses the existing revision header and one query allowance. Successful tests replace the owner's single temporary database image. SQL text and file names have no dedicated storage. SQL can of course write data into that image.

Send the returned candidate ID in place of files to save without executing SQL again. The update checks owner, branch, live preview, revision and deadline in one statement. Revision changes delete the image and end existing reviews. Expired candidates are inaccessible immediately and swept with previews. Exercise the mobile flow with `mise exec -- node console/scripts/cloud-previews-check.mjs http://localhost:8149 --migrations` from the repository root against a configured local site.

### GitHub migration imports

Apply migration 0014 before deploying the gateway. Only a manual run of pgarbor-import.yml on main with the configured preview connection can send the import action. The workflow reads specific changed files at the supplied PR head. The gateway authenticates the workflow and trusts its source checks. It cannot independently attest file provenance against a modified workflow. Protect main and the pgarbor-cloud environment, and verify the PGARBOR_PREVIEWS destination before dispatch.

The owner can fetch current imports across both previews at GET /api/free/previews/imports. The response contains SQL. Keep it private and uncached. Replacing a batch leaves existing editor copies and tested candidates intact. Preview deletion cascades to its import. The policy suite runs the workflow script with simulated GitHub responses and tests signed delivery against SQLite.

### Migration receipts

Apply 0015 before deploying the gateway. Each candidate stores a JSON receipt alongside its exact output image. Promotion copies both in the guarded revision update. A subsequent ordinary save clears the receipt. The owner sees it in the preview list and can opt in to sharing it independently per review. Reviewer responses omit receipt data unless that grant requested it.

The gateway resolves each linked file against an active owner import at test time. A stale path, changed SQL or different commit returns HTTP 412. Receipts contain no raw SQL or local file names. Repository metadata and digests may still be sensitive. They can survive source import deletion on a different target preview, or indefinitely in an exported JSON file. Receipts are unsigned. They rely on the trusted import workflow and do not enforce merge decisions.

### Account usage

Apply 0016 before deploying the gateway. Request reservations append to request_meter in the same transaction as the account budget update. The migration carries today's existing allowance usage forward as unclassified. Per-account coverage begins on rollout or account creation. A rejected reservation creates no entry. Owners, GitHub jobs, editors and reviewers use their own account counters. Account deletion cascades through all meter tables.

The ten-minute cleanup job samples retained database images once per UTC hour. Repeated sweeps skip existing samples. At the 100-account capacity this adds at most 2,400 samples and 12,000 ordinary admission entries per day before index writes. Retain today and 30 prior UTC dates. The sweep deletes up to 500 aged request rows per pass and clears expired samples. GET /api/free/usage scopes the report to the active session and workspace-owner header. Hourly samples survive project removal until account erasure or retention cleanup.

Prometheus exposes pgarbor_cloud_retained_image_bytes, pgarbor_cloud_preview_bytes and pgarbor_cloud_staged_bytes alongside file_bytes. The logical byte total includes every retained database image, including expired copies awaiting removal. It excludes import text, receipts, indexes, provider retention and storage overhead. Use the account report for product limits. Provider cost reconciliation and payment collection remain separate work.
