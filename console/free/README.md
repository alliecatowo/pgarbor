# Personal cloud preview

`PUT /previews/backup` accepts a decrypted database from the project owner. An external backup uses `cloud_preview.source_revision = 0`. Saved revisions start at one. The gateway checks size and superblock magic only. The console opens each branch locally before upload and compares the downloaded SHA-256 afterward. Backup previews share the existing two slots, expiry and deletion rules.

The Next.js console at /console opens personal projects only on the configured production host. The playground and /console?local=1 use local data. Public PR previews have no gateway credentials. The private workforce directory, organization roles and team SQL runners remain independent.

## Timed team grants

Deploy the Worker before publishing the console. Timed download and editor grants use the existing expiry columns. Older Workers reject the new actions and continue to enforce deadlines already stored. No migration is needed.

## Connection limits

Apply D1 migrations through 0041 before deploying the Worker, then publish the console. Keep 0041 in place on rollback. The SQL views hide paused connections from older readers. Restore the current Worker before resuming connections so requests admitted before a pause cannot commit after a quick resume.

Migration 0040 records changes to SQL request limits in security history. The legacy authorization view excludes capped connections so a Worker rollback denies those requests. Restore the metering Worker to resume them. Existing connections continue to share account limits. Owners can adjust single-branch limits in Integrations without replacing the credential.

## GitHub run history

Apply migration 0038 to pgarbor-free before publishing the Worker, then publish the console. Activity records the verified run and attempt as decimal strings alongside the database revision at admission. Existing rows stay null. The columns can stay in place on rollback. [Find a GitHub Actions run](../../site/content/docs/platform.md#find-a-github-actions-run) covers links, filters and export visibility.

## Paid pilot interest

Apply migration 0037 to pgarbor-free before deploying the gateway and then Next.js. On the production [pricing page](https://pgarbor.vercel.app/pricing/#pilot), **Manage pilot interest** checks the personal session. The estimator stays separate. Nothing is saved until the signed-in user submits a plan, term and workflow. The gateway checks the displayed amount against the same proposed catalog and stores the selected term price in USD cents. Workplace profiles are excluded.

The session owner and a random revision guard each change. A stale tab must reload before updating or withdrawing. Withdrawal removes the current row. Account deletion cascades. Project deletion leaves the account preference in place. No provider-side customer, checkout, notification or entitlement is created. A preference is not consent to contact anyone.

Run `mise run pilot-interest` to read aggregate counts from the remote D1 database. The output groups current responses by plan, term, cents and workflow. Keep small cohorts private. A former catalog price stays in its own group until the owner changes the selection. Do not sum repeated reports as new responses. Run `mise exec -- node console/scripts/pilot-interest-check.mjs` for the isolated owner, version, deletion and catalog checks.

## Preview workload identity

Apply migration 0030 before deploying the gateway and console. Each live preview can reserve one audience before the deployment ID exists. A reservation has no access and never enters the SQL key views. The owner confirms the password and deployment ID to create a grant. A trigger consumes the reservation on successful insertion. Removing a preview cascades to any unused reservation. See [Connect Vercel](../../site/content/docs/platform.md#connect-vercel-without-a-stored-token).

## Runtime

Deploy the Worker separately from Next.js with the pinned Better Auth dependencies in the console lockfile. Use a dedicated D1 database. Apply schema.sql once to an empty database. For both new and existing databases, review pending migrations with `mise exec -- wrangler d1 migrations list pgarbor-free --remote` from console/free. Apply reviewed changes with `mise exec -- wrangler d1 migrations apply pgarbor-free --remote` before deploying the Worker and then Next.js. The auth tables come from Better Auth 1.7.32 with passkeys and database rate limiting. Review schema changes before upgrading. The pilot cap is enforced by a database trigger. Each account holds at most 1 MiB of current data plus two prior images and one editor checkpoint, up to 400 MiB across the pilot before metadata and storage overhead. Migration 0001 starts history on the next changed save. The trigger runs within the update. A failed archive aborts the write. Leave the migration in place if rolling back the Worker. The authenticated user ID scopes every operation and a conditional revision check prevents stale replacement.

Set independent random Worker secrets AUTH_SECRET and GATEWAY. Set PGARBOR_FREE_GATEWAY to the same gateway credential in Vercel production and PGARBOR_FREE_WORKER to the Worker HTTPS origin without a trailing slash. Never put either variable in a client bundle or preview. The gateway restricts host, path, body size, origin and forwarded cookies. The Worker checks the gateway credential, limits traffic and checks the Better Auth session. Direct calls without the gateway receive 404.

Usernames are mapped to internal addresses under users.pgarbor.invalid. Never deliver email to those addresses or auto-link another identity by username. Optional email sign-in keeps a separate, explicitly verified address on personal accounts. Existing workplace OIDC is configured in the [tenant guide](../README.md). Issuing Login with PGArbor tokens to third-party apps still requires client registration, consent, revocation and a separate issuer.

## Private saved queries

Apply migration 0029 before deploying the gateway and console. The personal session and project revision scope the library to the current owner. Updates and deletes additionally require a matching query version. SQL execution, preview grants, activity and database exports stay independent. Explicit saves can contain sensitive SQL. Treat the D1 rows as private project data. See [Save and reuse SQL](../../site/content/docs/platform.md#save-and-reuse-sql).

Run `mise exec -- node console/scripts/saved-queries-check.mjs` for quota, isolation, stale revisions, two writers and cascading cleanup. The Cloud onboarding browser test covers the editor, including a canceled replacement and a SQL download. See the [encrypted archive contract](../../contracts/amendments/cloud-query-library-restore.md) for owner-only bulk restore. The mobile test also checks local decryption, title conflicts and selective uploads.

## Account removal review

Deploy the gateway before the console. Older tabs must reload before deleting an account. See the [review protocol](../../contracts/amendments/cloud-account-removal.md) for the owner, password and concurrency checks. The review includes the project revision and retained resources even when an organization has no active project.

Run `mise exec -- node console/scripts/account-recovery-check.mjs` and `mise exec -- node console/scripts/security-history-check.mjs` for isolated owner and stale review checks. The browser flow in `free-check.mjs` also exercises a second session changing the reviewed project.

## Personal security history

Apply migration 0028 before deploying the gateway and console. Database triggers record changes in the source transaction and retain 200 rows per personal owner. The account owns the history across project deletion. The session-scoped GET at `/api/free/security/events` also requires the workspace owner header. Its public projection omits global sequence numbers and owner IDs. Keep action labels fixed. Never copy credential values, names or untrusted content into them.

Run `mise exec -- node console/scripts/security-history-check.mjs` to check storage, authorization, isolation, cascade handling and pruning. Run the mobile export test with the local gateway through `mise exec -- node console/scripts/email-login-browser.mjs` after `mise run site`. A gateway rollback leaves recording active. This history has no independent retention or tamper evidence.

## Integration incident response

Apply migration 0027 before deploying the gateway and site. The [owner workflow](../../site/content/docs/platform.md#pause-integrations-during-an-incident) blocks external SQL, monitoring, GitHub workflow access and backup delivery. A pause belongs to the saved workspace. Its review ID changes on every new grant. Deleting the workspace clears the pause along with its credentials. Browser and team authorization remain separate.

Run `mise exec -- node console/scripts/integration-pause-check.mjs`, `mise exec -- node console/scripts/cloud-history-check.mjs` and `mise exec -- node console/scripts/preview-policy-check.mjs` before rollout. The mobile drill in `console/scripts/cloud-metrics-check.mjs` uses two disposable accounts. Check both deletion results. During rollback keep a gateway that enforces the pause or disable integration routes first. Pre-0027 gateways do not enforce every hold.

## Personal password recovery

Apply migration 0026 before deploying the gateway, then deploy the console. The gateway uses Better Auth's configured password verifier and hasher. The database stores one SHA-256 digest of a random 32-byte recovery secret per owner. A conditional credential update checks the digest and expiry again after hashing. The update trigger deletes the recovery row on any password update. The existing email trigger cancels pending links. The same D1 batch removes sessions only when the account holds the freshly generated salted hash. Account deletion cascades to the recovery row. Leave the migration installed during rollback.

Run `mise exec -- node console/scripts/account-recovery-check.mjs` for the Worker lifecycle, including simultaneous attempts. After `mise run site`, run `mise exec -- node console/scripts/email-login-browser.mjs` for the local mobile flow. A production check with `mise exec -- node console/scripts/account-recovery-browser.mjs https://pgarbor.vercel.app` creates a disposable account, resets its password, signs back in and requests deletion. Verify the deletion response. Never collect a user's recovery code in support tickets.

## Email sign-in

Apply migration 0025 before deploying the gateway. The default deployment has no sending binding or sender. It hides email enrollment and sign-in. Revocation stays available to a user who enrolled before delivery was disabled.

Run `mise exec -- node console/scripts/email-login-check.mjs` for the gateway checks. After `mise run site`, run `mise exec -- node console/scripts/email-login-browser.mjs` with ports 8149 and 8792 available. Both tests use a local in-memory mailbox and synthetic accounts. Never configure a real sender for the tests.

To activate delivery, first verify a dedicated sending subdomain in [Cloudflare Email Service](https://developers.cloudflare.com/email-service/api/send-emails/workers-api/). Check `mise exec -- wrangler email sending list` from this directory. Configure a [sender-restricted binding](https://developers.cloudflare.com/email-service/configuration/send-bindings/) named `EMAIL` and add its full sender address as `LOGIN_FROM` under `vars`. Keep `ORIGIN` fixed to the production site. Check Wrangler types and a dry-run bundle before deployment. Confirm the provider flag at `/api/free/providers`. Only test live delivery with an authorized recipient. Remove the binding and sender to stop new requests and redemption.

The account password and current session authorize enrollment. The same session must confirm the address. A separate Better Auth plugin creates sessions after a one-time database update matches the link and requesting browser cookie. Only the digest is stored. Links expire after ten minutes. The scheduled job removes expired pending addresses and clears expired proofs. Password changes invalidate outstanding links. Removing the address cancels outstanding links but leaves existing sessions in place. Use **Sign out other sessions** to revoke them.

The gateway limits sends to ten attempts per personal account per UTC day across enrollment and login. Enrollment and login each have a one-minute cooldown. Delivery failures count toward the cap. Watch for `pgarbor:login-mail:delivery-failed` and `pgarbor:login-mail:request-failed` without capturing addresses, request bodies or URLs with fragments. The request response intentionally does not disclose whether a sign-in address exists. Workplace access always requires its own provider.

## Cloud SQL

Run `mise run wasm` from the root followed by `mise exec -- node console/free/prepare-sql.mjs`. This wraps the generated bindings in a factory so only compiled code is shared. From console/free apply migrations through 0017, then deploy `mise exec -- wrangler deploy --config meter/wrangler.jsonc` followed by `mise exec -- wrangler deploy --config compute/wrangler.jsonc`. Keep the SQL service private with no routes, secrets or database bindings. Deploy the gateway with `mise exec -- wrangler deploy --keep-vars` before releasing the Next.js app. The gateway reserves a daily request before calling the private service. Each request receives one owner's image. Only an explicit save with a matching revision can replace that image. Removing the COMPUTE binding disables queries while preserving ordinary file saves.

Run `mise exec -- node console/scripts/cloud-onboarding.mjs` with the local stack to create a disposable account through the mobile form, open the festival starter directly in Cloud SQL and check the request counter against the detailed report. The project branch picker downloads the current file on demand and reads its directory in a disposable browser worker. The recovery test checks that both editors open the selected branch and that listing branches consumes no SQL requests.

Run `mise exec -- node console/scripts/cloud-sql-check.mjs` from the root against the local pair. This uses disposable accounts and blocks browser WASM to verify server execution. Use `mise run test platform` for engine isolation and quota checks without remote credentials.

## Hosted teams

Apply migrations 0006 and 0007 before deploying the gateway. The signed-in account owns at most one organization. The database consumes invitation codes on membership insertion and clears access on workspace update or deletion. The read and copy statements check the same recipient, membership, head and expiry. Sharing requires password confirmation. Reviewers receive the whole file and cannot modify the source. They keep any independent copies. Private deployment OIDC roles remain separate.

Run `mise exec -- node console/scripts/team-policy-check.mjs` for SQLite policy checks. Against the local pair run `mise exec -- node console/scripts/cloud-teams-check.mjs` for two Chrome sessions covering the invitation, review and revocation flow. The latter creates and deletes two test accounts.

A team editor uses the separate /teams/query endpoint with an authenticated recipient, membership-bound grant ID and expected revision. Active editor access spans saves, expires in 24 hours and charges the recipient’s own daily budget. The owner can revoke a grant without removing membership. A new grant gets a new ID. The conditional write rechecks the grant in the database. A trigger preserves the original file on the first changed editor save. Restoring this checkpoint revokes all editors and replaces the image in the same transaction. Removing an organization leaves its owner’s checkpoint intact.

Use `mise exec -- node console/scripts/cloud-teams-check.mjs http://localhost:8149 --editing` for the two-session editor, recovery and revocation check. Allow a minute between browser suites for the request limiter.

## Hosted organization SSO

Apply migration 0033 before the gateway and console. Existing organizations continue accepting personal invitations until their owner [requires SSO for teams](../../site/content/docs/platform.md#require-sso-for-teams). The database serializes policy activation with invitation creation. All accepted and pending members must have an organization-bound work profile. The owner retains a separate personal account. Keep the migration on rollback so the database continues rejecting personal invitations even on older gateways. Restore the current gateway before changing a policy.

Provider configuration is independent of this rule. Removing a provider prevents work sessions from passing the gateway check and leaves the rule active. Restoring the original binding can restore access to retained memberships. Remove memberships when deprovisioning a user.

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
mise exec -- wrangler dev --local -c wrangler.jsonc -c compute/wrangler.jsonc -c meter/wrangler.jsonc --port 8792
```

From the repository root set PGARBOR_FREE_WORKER=http://127.0.0.1:8792 and PGARBOR_FREE_GATEWAY to the local GATEWAY, then run `mise run site dev`. Open localhost, not the numeric address. In a third terminal run `mise exec -- node console/scripts/free-check.mjs`. The browser test creates two disposable accounts and tests password and passkey login, private branch persistence, isolation, conflicting saves and deletion. Never use real customer accounts for this test.

### Hosted metrics

Apply D1 migration 0009 before deploying the gateway and Next.js routes. Keep the scrape endpoint behind the gateway and disable caching. Only token digests are persisted. Treat metrics as private account data. The [collector pack](../ops/hosted) targets one project per stack. The owner can issue two read-only tokens for rotation.

Run `mise exec -- node console/scripts/metrics-policy-check.mjs` from the repository root. The browser check `mise exec -- node console/scripts/cloud-metrics-check.mjs http://localhost:8149` needs the local gateway, site and Chrome. Use https://pgarbor.vercel.app with `--stack` to also test production with an isolated Docker Compose project and Grafana on loopback port 3039. This creates and deletes two disposable accounts.

### Private database previews

Apply migration 0010 before deploying the gateway. The live_preview view rejects expired copies even if garbage collection is delayed. The scheduled handler runs every ten minutes and deletes up to 100 expired rows per invocation. Project deletion cascades to previews and revoking a workflow removes its PR copies. D1 recovery retention is independent of application deletion. A job summary link contains a preview UUID and no credentials.

Run `mise exec -- node console/scripts/preview-policy-check.mjs` for workflow authentication and lifecycle checks. With the local Worker and site running, `mise exec -- node console/scripts/cloud-previews-check.mjs` verifies two accounts, private links, persistent edits, source isolation and download portability in Chrome. Pass https://pgarbor.vercel.app to run against production with disposable accounts.

### Team review of database previews

The optional approved migration check requires the receipt fields from migration 0015. The GitHub check audience appends `/approved/<commit>` when the request includes `approvedHead`. The Worker checks the current receipt and active decisions at admission and after execution. GitHub verifies the open same-repository PR head on both sides of the request. Keep the workflow protected on main. Test the signed requests and extracted workflow script with `mise exec -- node console/scripts/preview-policy-check.mjs`. The ordinary SQL check still works without an approval.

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

### Measure hosted SQL CPU

Deploy migration 0017, the private meter, SQL compute and then the gateway. Only pgarbor-sql sends [Tail events](https://developers.cloudflare.com/workers/observability/logs/tail-workers/) to pgarbor-meter. The SQL Worker emits an opaque random token before execution. The meter has no HTTP route. It accepts a single marker per invocation and stores the [provider CPU and wall times](https://developers.cloudflare.com/changelog/post/2025-04-09-workers-timing/) in integer milliseconds against the original admission. It never persists the trace payload. Do not attach the gateway to this consumer or log SQL, parameters, account data or credentials.

Missing events remain unmeasured. A retry cannot count twice or recreate a deleted entry. An SQL failure can have timing even when no changes were saved. These totals exclude gateway, database, transfer and meter overhead. The hosted service can receive late measurements. Run `mise exec -- node console/scripts/cloud-previews-check.mjs http://localhost:8149 --migrations --cpu` against the local stack. Wrangler can return zero durations locally.

### Measure gateway responses

Migration 0023 starts a 31-day account ledger of prepared response bytes. The gateway counts authenticated 2xx and 422 bodies after authorization, excluding auth routes. Background writes aggregate by UTC date and category. A missed write logs `pgarbor:response-meter:missed` without identifying data. Investigate these warnings before reconciliation. Account deletion prevents recreation by a late write. Prometheus exposes `pgarbor_cloud_response_bytes_today` for the account, including previous scrapes. A usage read or scrape excludes its own response.

### Collect usage for a hosted study

An operator with Wrangler access to the PGArbor D1 database can collect the same 31-day CSV as **Projects → Usage** for a list of participating accounts. Use an approved private machine and obtain consent for the study, storage location and retention period before adding participants. The command does not record consent. It accepts a private JSON list of one to 100 aliases and [reporting IDs](../../site/content/docs/platform.md#track-account-usage). Use lowercase aliases starting with a letter, up to 48 characters with digits, hyphens and underscores allowed.

```json
[
  { "alias": "pilot-a", "report_id": "meter_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" },
  { "alias": "pilot-b", "report_id": "meter_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" }
]
```

Use separate directories for a local D1 fixture and the remote service. These example IDs need corresponding records. The operator command uses the existing Wrangler login. The report ID alone cannot authorize a database read.

```sh
mise run hosted-usage "$HOME/private/local.json" "$HOME/private/local-usage" --local
mise run hosted-usage "$HOME/private/study.json" "$HOME/private/study-usage" --remote
```

- Schedule the remote command weekly on a trusted runner and once after month-end. Allow for late SQL timing records. Avoid midnight UTC. Each query reads up to ten listed accounts, so a batch can span several reads. A date change across reads stops the export.
- Use a collection only after the command succeeds and the dated UTC directory contains `complete.json`. That file records the date, source and count. The directory is created with mode 0700 and the files with 0600. Missing accounts, duplicate IDs, duplicate aliases or an existing dated directory stop the run. Inspect a partial directory after an interruption and use a new output root for a retry.
- Pass paths such as `study-usage/2026-02-01/pilot-a.csv` to the [monthly report](#reconcile-a-hosted-month). Include overlapping exports. A month with 31 days needs at least two. Today's partial row never counts toward a closed month. Missing storage hours or timings still block settlement.
- The query reads metering records only. The reporting IDs appear in the Wrangler query and can appear in process listings and query logs. Keep diagnostics and CSVs private. No new customer endpoint or monitoring permission is required. Remove withdrawn participants from the list and manage deletion of collected files separately from account deletion.

### Compare hosted usage with costs

The operator command reads local files only. It produces a **non-billable shadow invoice** for one account and one calendar month at the proposed Builder or Team price, or at zero revenue with `"plan": "free", "term": null`. No Stripe key, database access or network call is needed. Use the [private pilot ledger](../README.md#compare-a-month-against-provider-costs) separately for the organization deployment.

1. Use the [operator collection](#collect-usage-for-a-hosted-study) or **Projects → Usage → Export 31 days** at least weekly and once after the month closes. Store exports privately. The report ID is an opaque label for an account. The export date is partial and excluded, so a 31-day month requires at least two exports. Allow time for late measurements. Identical overlaps count once. Conflicting dates require investigation and a corrected set of exports.
2. Record the account's report ID, UTC month, plan and term in a private JSON file. Supply independent admission counts, SQL CPU milliseconds and prepared response body bytes on the same UTC boundary. Match the gateway scope above. Actual provider egress can differ due to compression, retries, cancellation and protocol overhead. Reconcile provider costs separately. Allocate actual monthly costs before credits, including operating and support costs. Use whole USD cents as decimal strings. The Cloudflare allocation is a subset of gross costs. Include only applied credit. Never assign a shared account's entire statement to one project.
3. Run the comparison. This example is synthetic. Replace the ID and all measurements with your evidence.

```json
{
  "reference": "example-allocation",
  "month": "2026-01",
  "report_id": "meter_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "plan": "builder",
  "term": "month",
  "observed": { "requests": "62", "sql_cpu_ms": "310", "response_bytes": "465" },
  "cost_cents": { "compute": "75", "storage": "36", "transfer": "16", "shared": "35", "support": "50" },
  "cloudflare": {
    "cost_cents": { "compute": "75", "storage": "36", "transfer": "0", "shared": "0" },
    "applied_credit_cents": "30"
  }
}
```

```sh
mise run hosted-shadow "$HOME/private/allocation.json" "$HOME/private/january/"*.csv
```

Exit 2 means invalid input. Exit 1 reports missing independent transfer evidence, incomplete transfer days (including legacy CSVs), an open period, missing dates, missing SQL timings, fewer than 24 storage samples on a day or nonzero variance. A day without a cloud project may legitimately have no samples and will need review. Exit 0 means these checks passed. Check both margin targets independently. The report applies [the same pricing assumptions](../../docs/COMMERCIAL.md#will-it-make-money) as the private pilot. Credits reduce cash outlay only. A clean report cannot prove the authenticity of a CSV, provider allocation, plan eligibility, support time or complete infrastructure cost. It always leaves zero due.

### Reconcile a hosted month

Use `mise run hosted-portfolio` to answer two questions. Do all account allocations add up to the settled costs? Would the proposed paid mix support the free tier? This reads local evidence only. No subscription, entitlement or payment changes.

Prepare one allocation file per account using the format above. Use a unique allocation reference and reporting ID for each. Give every free account its actual costs and set `"plan": "free", "term": null`. Use proposed paid plans only for explicit scenarios. Collect current 22-column Usage CSVs covering the full closed UTC month for each account. Missing data blocks reconciliation, including days with no project samples. Investigate incomplete accounts separately before drawing conclusions about the whole service.

Store a private manifest alongside the evidence. Paths inside the manifest resolve relative to it. This synthetic example uses the cost allocation above three times, once for each account. Replace all amounts with independently reconciled totals in whole USD cents. Include shared costs and support once. The Cloudflare subtotal is part of the total. Apply only credits actually used for this service in that month.

```json
{
  "reference": "example-batch",
  "month": "2026-01",
  "cost_cents": { "compute": "225", "storage": "108", "transfer": "48", "shared": "105", "support": "150" },
  "cloudflare": {
    "cost_cents": { "compute": "225", "storage": "108", "transfer": "0", "shared": "0" },
    "applied_credit_cents": "90"
  },
  "accounts": [
    { "evidence": "builder.json", "usage": ["a1.csv", "a2.csv"] },
    { "evidence": "team.json", "usage": ["b1.csv", "b2.csv"] },
    { "evidence": "free.json", "usage": ["c1.csv", "c2.csv"] }
  ]
}
```

```sh
month="$HOME/private/january"
mise run hosted-portfolio "$month/statement.json"
mise run hosted-portfolio "$month/statement.json" gate
mise run hosted-portfolio "$month/statement.json" close "$month/closed.json"
mise run hosted-portfolio "$month/statement.json" verify "$month/closed.json"
```

- **Report** shows counts, costs and projected contribution by plan and across all accounts. The summary includes the statement reference. Keep it generic. No account IDs, allocation references or paths appear in the summary.
- **Gate** also exits 1 if either the 70% base or 50% double-cost target fails. A free-only month has no revenue, undefined margins and a failing gate. Positive `monthly_cost_headroom_cents` gives additional monthly spend allowed before either target fails. A negative value gives the required savings. Credits only affect cash outlay.
- **Close** creates a private, create-only baseline containing reporting IDs, allocation evidence, daily usage and the results. Record poor margins too. Keep this file outside the repository with restricted access and an independent protected copy.
- **Verify** recalculates the month against that baseline. Reordering accounts is harmless. Changes to daily values, pricing, allocations or the statement require investigation.

All modes exit 1 on missing coverage, unexplained variance or settlement mismatch, and 2 on malformed input or file errors. Verification drift exits 1. The checks cannot establish whether the operator supplied every account or an authentic provider statement. Even a passing gate leaves zero due.

#### Allocate a settled statement by usage

Choose this method when you have one gross monthly statement for a cohort and independent account measurements. Keep the manual method for negotiated prices, provider line items tied to specific accounts or costs that do not follow these weights.

Add `"allocation_policy": "usage-v1"` to the top level of the [monthly manifest](#reconcile-a-hosted-month). Keep its `reference`, `month`, `cost_cents` and `cloudflare` totals. Replace each account entry with an inline record like this synthetic Builder example. Include every free account in the same cost pool. The independent counters must come from a separate source. Copying the CSV totals into `observed` defeats the comparison.

```json
{
  "reference": "pilot-a",
  "report_id": "meter_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "plan": "builder",
  "term": "month",
  "usage": ["a1.csv", "a2.csv"],
  "observed": { "requests": "62", "sql_cpu_ms": "310", "response_bytes": "465" },
  "support_cents": "50"
}
```

Use the same `mise run hosted-portfolio` commands for report, gate, close and verify. Review the weights in the private baseline before relying on the per-plan category totals.

| Cost pool | How each account is weighted |
| --- | --- |
| Compute | Recorded Cloud SQL CPU milliseconds |
| Storage | Sum of daily mean retained image bytes multiplied by hourly sample count |
| Transfer | Prepared response bytes before compression |
| Shared | Equal weight per account |
| Support | Directly assigned whole cents, checked against total support cost |

Enter gross costs before credits. Cloudflare is a subset of the statement. The command splits Cloudflare and remaining costs separately, then divides applied credits in proportion to allocated Cloudflare costs. It assigns leftover cents to the largest fractional shares, breaking ties by reporting ID. A positive charge with no measured basis stops the report. Investigate missing measurements or classify a documented fixed fee as shared. Logical image bytes and prepared responses approximate usage. They cannot establish physical storage or provider egress.

The `sensitivity` section estimates two limits using the proposed prices, processing assumptions and both margin tests.

- `additional_free_at_mean_cost` counts whole additional free accounts at the observed mean free cost. It is null without revenue or a positive measured free cost. Use this as a sensitivity test. Fixed costs, per-account rounding, support load and provider price tiers can change the actual limit.
- `conversions_at_fixed_cost` gives the smallest number of existing free accounts that would have to switch to each plan and term independently. Zero means both tests already pass. Null means even converting every free account to that option would fall short. The calculation holds all measured costs fixed, including support. Reprice increased usage and support separately before offering a plan.

These estimates do not change subscriptions, relax the margin gate or authorize charges.


### Check acquisition costs and break-even scale

Use this after [closing a hosted month](#reconcile-a-hosted-month). The operator command replays the statement, daily CSVs, costs and catalog against the private baseline. If any of them drift, it stops before projecting results. It reads local files and has no payment or entitlement operations.

Save a scenario outside the checkout as `scenario.json`. Use unsigned decimal strings for all fields. These synthetic assumptions model 200 copies of the entire measured mix, $5,000 of fixed expense per month, $30 to acquire each replacement, 3% monthly churn on monthly contracts and 24% nonrenewal at the end of an annual contract.

```json
{
  "cohort_copies": "200",
  "monthly_fixed_cents": "500000",
  "acquisition_cents": "3000",
  "monthly_churn_bps": "300",
  "annual_nonrenewal_bps": "2400"
}
```

```sh
month="$HOME/private/january"
mise run hosted-economics -- "$month/statement.json" "$month/closed.json" "$month/scenario.json"
mise run hosted-economics -- "$month/statement.json" "$month/closed.json" "$month/scenario.json" gate
```

Start with one copy for the measured account count. Each additional copy adds the same mix of free and paid accounts, including every direct cost. Keep only overhead outside those allocations in `monthly_fixed_cents`. Avoid counting operations or support twice. Keep the scenario and results alongside the baseline for review. The baseline protects the inputs to the portfolio comparison only. The scenario remains editable.

- **Replacement spending** assumes constant enrollment, immediate replacement and evenly staggered annual renewals. Multiply monthly accounts by monthly churn, add annual accounts times annual nonrenewal divided by 12, then multiply by acquisition cost. Rates run from 0 to 10,000 basis points.
- **Monthly surplus** subtracts processor fees, allocated costs, replacement spending and fixed expense from recognized catalog revenue. The stress case doubles allocated costs including support. It holds churn, fixed expense and acquisition cost constant. Both cases ignore promotional credits.
- **Break-even** rounds up to the first whole mix covering fixed expense after replacements, with at least one copy. A null result means the mix has no paid accounts or produces no positive contribution after replacements. More copies of that mix cannot fund overhead.
- **Acquisition ceilings** are whole cents rounded down. `max_replacement_cac_cents` is the limit per replacement after funding overhead at the selected scale. It is null with zero attrition or when direct contribution cannot cover overhead. `simple_three_month_cac_cents` is three months of blended direct contribution per paid account before overhead and attrition. It is null without positive contribution and paid accounts. This simple screen does not predict individual customer lifetime or retention.

Report mode exits 0 for a verified run even when the economics miss a target. Gate mode exits 1 for any blocker. It requires paid accounts, both existing direct margin targets, cost coverage in both cases, and acquisition cost within the base three-month ceiling. The check uses unrounded values, so a displayed zero can hide a fractional shortfall. Both modes exit 2 for invalid assumptions, unreadable files or failed verification. Run `hosted-portfolio` in verify mode to investigate baseline failures.

The report excludes customer IDs and paths. It discloses the month, assumptions, mix counts and commercial results. Keep it private. Use separate budgets for initial customer acquisition, growth, step changes in capacity, tax and refunds. A passing model does not establish realized profit, authorize charging or prove customer demand.

### Drill recovery after project deletion

With the local gateway, SQL Worker and site running on localhost (site port 8149), run `mise run cloud-recovery`. The test uses the built browser WASM package, Chrome and mise-managed age 1.4.0. It compares CLI-decrypted bytes with the raw export and checks that a wrong key and a truncated file fail before restoring the encrypted download. Pass `https://pgarbor.vercel.app` explicitly to test the live pilot. Each run creates a temporary account, exports a two-branch database, checks its snapshot count, deletes the project and tests a competing creation before restoring from the download. It queries distinct values on both branches and requests account deletion in cleanup. Verify deletion returned 200. The elapsed time includes negative tests and two Cloud SQL requests. This measures one user-driven recovery exercise. It provides no guarantee of automatic recovery or provider continuity.

### Server-side SQL tokens

Apply migration 0018 before deploying the gateway, then publish the Next app. The owner manages two 24-hour keys through `/api/free/sql/access`. SQL and metrics credentials have separate prefixes, tables and permissions. The app route accepts bearer credentials only, binds requests to the project, shares the owner's daily budget and checks for a valid grant again before returning compute results and in the guarded write. Activity records the nonsecret key ID and branch. Revoke keys before restoring sensitive content.

Apply migration 0031 before deploying the gateway and console. A single-branch grant uses `"access": {"branch":"review","writable":false}` in place of the legacy top-level `writable` field. Both project and preview grants support this shape, including Vercel identity. The console reads branch names locally. Issuance checks the project or preview revision and validates name syntax. SQL compute checks that the branch exists on each request. Scopes follow names across restores. The legacy payload and existing grants retain all-branch access.

The gateway uses `authorized_sql_key` to exclude paused and expired grants. The previous gateway uses `enabled_sql_key`, which excludes restricted credentials after migration. Keep the migration in place during a rollback. Revoke scoped credentials before considering a downgrade to a gateway predating integration pauses.

Run `mise run cloud-recovery http://localhost:8149 --app` to exercise both modes with a disposable project. Substitute the public origin only when checking the live deployment. Wait a minute after other signup drills to allow the signup rate limit to reset.

### Preview app access

Apply migration 0019 before deploying the gateway. Each preview has two independent token slots. The owner manages these through `/api/free/previews/access?id=UUID` with the preview revision. Project management stays on `/api/free/sql/access`. Both kinds use the same client-facing SQL endpoint. Credentials live in separate tables so rolling back the gateway makes preview tokens unusable. The active key view joins through live previews, including repository expiry. Deleting the copy cascades to its credentials.

Run the app drill above to verify a preview write leaves the project unchanged and both preview keys stop working on deletion. The policy tests exercise same-number PRs in different repositories, invalid owners and revocation during compute.

### Test encrypted GitHub delivery

After migration 0021, deploy the gateway and site and merge the backup workflow to main. Run `mise run cloud-recovery https://pgarbor.vercel.app --archive` as a repository operator. This dispatches one real run in alliecatowo/pgarbor with a synthetic account, downloads and verifies its artifact, deletes that artifact, revokes the connection and restores the downloaded database. It does not set a recurring repository variable. If interrupted, inspect the specific run printed by the drill and check account cleanup. Production users should use a private repository and the [setup guide](https://pgarbor.vercel.app/docs/platform/#schedule-daily-backups).

### Monitor backup confirmations

Apply migration 0022 before deploying the gateway. Refresh the backup workflow on main. A second OIDC audience authorizes one upload receipt matching the run, attempt and SHA-256 of the encrypted file within 15 minutes of export. A trusted workflow reports the artifact ID. This cannot prove current availability or recoverability. Test restores independently.

Prometheus reports `pgarbor_cloud_backup_configured`, `pgarbor_cloud_backup_stalled` and `pgarbor_cloud_backup_overdue` for every project. The optional gauges `pgarbor_cloud_backup_expiry_seconds` and `pgarbor_cloud_backup_confirmed_seconds` are Unix timestamps. A grant has 36 hours from creation to report its first upload. After that, each confirmation resets the 36-hour clock. Deleting the grant clears these alerts, so check that monitoring still covers the intended projects.

### Vercel SQL workload identity

Apply migration 0024 before the gateway rollout. Vercel grants share the existing app authorization, revision, expiry and quota checks. A non-hash digest prevents static tokens from matching a federated row. The unverified JWT audience is only a database lookup hint. The verifier chooses the team JWKS using the stored slug, then requires an exact issuer, audience, subject, stable team and project IDs, environment and deployment policy. No JWT is stored. Run `mise exec -- node console/scripts/sql-token-check.mjs` and `mise run cloud-recovery http://localhost:8149 --app` against the local site. The latter may wait one minute for the credential creation limit. See [deployment setup](https://pgarbor.vercel.app/docs/platform/#connect-vercel-without-a-stored-token).

### Owner-only branch saves

Apply migration 0032 before deploying the gateway, then deploy the console. The
gateway checks the destination branch at admission and again at commit. The
policy follows names across image replacements and disappears on project deletion.
The security log records each rule change by short ID. Readers can still copy data.
Before rolling back to a gateway without enforcement, revoke team editors and
pause integrations for protected projects. Keep the migration and leave writes
disabled until a gateway enforcing the rules is serving all requests.

### Rewind a development branch

Apply migration 0034, regenerate the private engine wrapper with
`mise exec -- node console/free/prepare-sql.mjs` from the repository root and
deploy compute before the gateway and console. The gateway records a rewind as
a restore with a discriminator so older activity readers can still read the log.
Leave the column installed on rollback.

Only a project owner can rewind. Compute validates the source branch, snapshot
label and commit against the supplied revision before calling branch_undo.
This matters because the engine can also resolve branch names and time targets.
The gateway chooses a fresh backup name and saves both heads in a single
revision-checked write. Existing grants covering all branches include the backup.
Run the cloud SQL browser drill to verify both heads after reopening the file.

### Request diagnostics

Apply 0035 before the gateway and console. Each Cloud SQL admission gets a
random request ID independent of the SQL worker’s private metering trace.
The gateway returns it in X-PGArbor-Request-ID and the owner can match it in
Activity. CPU receipts join on both the private trace and the account. Editor
and reviewer requests omit the trace. Missing or expired receipts return null.
Existing activity remains readable without IDs. Keep both nullable columns on
rollback. Run the usage check and browser suite to verify receipt isolation
and header forwarding through Next.

## Public service checks

Apply migration 0036, deploy compute with the fixed arithmetic probe, then deploy the gateway and site. The existing ten-minute schedule requests the console HTML and provider flags without cookies and calls the private compute binding. No account or user database participates. One D1 batch prunes samples older than seven days and replaces a single public report row. A failed batch leaves the previous timestamp intact.

Check /api/free/status after the next ten-minute boundary and compare the newest UTC timestamp with /status/. A failed check is one observation. If all samples are stale, inspect scheduled Worker executions and D1 first. If the gateway check fails, verify the public providers route through Vercel. For compute failures check the service binding and run the engine checks before redeploying. On rollback remove the gateway caller before removing the compute method. Keep the tables for recovery. Run `mise exec -- node console/scripts/service-status-check.mjs` for access, failure and retention tests.

## External health and recovery

[External checks](https://github.com/alliecatowo/pgarbor/actions/workflows/public-health.yml) run from GitHub on main with read-only repository access. On a manual run, select the browser option to test the deployed site, SQL playground and offline recovery against the current main fixtures. This job has no deployment credentials. The hourly job uses Node and the public endpoints. It checks both the remote clock and age of the latest scheduled sample. A second run at 06:43 UTC includes a Chrome recovery drill. GitHub scheduling may lag or skip runs. A skipped recovery job on an hourly run is expected. Check the most recent completed daily run separately. These tests do not measure a contractual recovery time or verify customer backups.

Run `mise run public-health` to repeat the public checks. To test restore, install the frozen console dependencies and Chrome, then run `mise run public-health recovery`. This creates one real disposable pilot account, uses synthetic starter data and consumes that account’s SQL allowance. The drill uses a clean browser context, compares decrypted bytes before removal, checks the uploaded image and queries two branches after restore. It never needs a team account, repository secret or billing access.

On failure, compare the GitHub step summary and /api/free/status timestamps. If the report stops advancing while the public URLs work, inspect the gateway schedule and D1. If only recovery fails, check the failing step and confirm the final test account deletion in logs. A lost signup response or terminated runner can leave an account. Pause the schedule and reconcile any unconfirmed creation against restricted operator records before retrying. Never delete accounts based on username patterns. Keep traces, downloaded images, key files and credentials out of artifacts and issues.
