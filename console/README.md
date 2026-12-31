# PGArbor Console

[Open the console](https://pgarbor.vercel.app/console) · [Platform plan](../docs/PLATFORM.md) · [Private worker tools](../cloud/)

[Free cloud preview](free/README.md) · [Account and storage guide](../site/content/docs/platform.md#create-a-free-cloud-project)

The Next.js app uses shadcn/ui, CodeMirror and PGArbor compiled to WebAssembly. The sandbox runs SQL locally in a dedicated worker. Each tab starts with a fresh festival database. Refreshing or resetting the page discards it. Results show up to 100 rows per statement. Comparisons cover tables of up to 500 rows each.

[Run a private team workspace](STACK.md) with `mise run stack`. Test sign-in, project creation and restart with `mise run stack check`.

For a ready team project, [run SQL on the private server](STACK.md#run-sql-on-the-private-server) to test a script against a disposable native copy. Choose **Open in SQL** to work with a longer-lived browser branch instead.

### Explore the festival

The [playground link](https://pgarbor.vercel.app/demo) starts on a private `preview` branch and runs **Sales by stage**. Select **Examples → Raise ticket prices** and run it to compare changes against `main`. Cmd/Ctrl + Enter runs the selection or the entire query when no text is selected. The [local editor](https://pgarbor.vercel.app/console?local=1) starts on `main` with revenue by artist. The launcher accepts only the named festival preset. The examples come from [the shared catalog](runtime/festival.js), copied alongside the engine by `mise run platform`.

To verify the handoff from a running site, run `cd console && mise exec -- node scripts/playground.mjs http://127.0.0.1:3000 http://127.0.0.1:8149` with both apps running and the CLI built. The test downloads a file, checks both branches in the CLI and compares them in the console.

Run the opening query, switch to **Chart** and choose **tickets** as the value to compare attendance with revenue. Filter by artist or genre to narrow the bars. The same filter follows you back to **Table**. Charts use numeric values in query order, with negative values to the left of zero. NULL has no bar. Filters and charts use only loaded rows. Downloading JSON includes all loaded rows for the selected statement, including any hidden by the filter.

## Preview a migration

In the [SQL editor](https://pgarbor.vercel.app/console), select **Preview SQL**. The preview starts with your current editor text. Paste a script or select **Open .sql** to read a UTF-8 file up to 256 KiB. Use the download icon to save the script for source control. Here is a change to try on the festival data.

```sql
CREATE TABLE price_changes (show_id int, new_price int);
INSERT INTO price_changes VALUES (1, 25);
UPDATE shows SET price = 25 WHERE id = 1;
SELECT id, price FROM shows WHERE id = 1;
```

**Test on copy** or Cmd/Ctrl+Enter tests the entire script in a separate browser worker, even when text is selected. Inspect returned rows, statement tags and the [schema review](https://pgarbor.vercel.app/docs/platform#review-a-migration-before-sharing). Filter by table or object name and switch between columns, indexes and constraints. A rename appears as removal and addition. **Edit SQL** starts again from the original snapshot. A failed statement, open transaction or 30-second timeout discards that attempt.

**Save report** produces local JSON with the full comparison, compatibility version, source and preview branch names, and SHA-256 digests of the source workspace image and tested UTF-8 SQL. The source digest covers the complete serialized image, including other branches. Check the SQL digest against the downloaded SQL file. The report contains no result rows or full script. Object names, default expressions and index or constraint definitions can still disclose private data. It is unsigned and cannot establish reviewer approval or a match to a PR head.

For a linked review, **Include original review sources** adds an optional `reviewOrigin` to the v1 report. It lists the original PR pins (repository, number, commit and optional migration path and digest), downloaded snapshot SHA-256 and attachment SHA-256. Treat these fields as private. `testedSqlMatchesAttachment` compares the tested SQL digest to the attachment digest, including for unverified uploads. Both the attachment digest and comparison are null without SQL. Opening a branch changes the workspace digest even before editing. The pins describe the review when opened and are not refreshed on export. Editing after a test resets sharing.

The comparison inspects public columns, their formatted types, defaults, nullability, identity and generated expressions, plus constraint and index definitions exposed by the engine. It uses fresh sessions for the two catalog reads. Unlisted objects, view bodies, column order, permissions and other schemas are outside its scope.

**Compare rows in public tables** runs by default in the disposable worker. It reads ordinary public tables with `ONLY` so parent scans exclude descendants. It compares unordered sets of displayed rows with duplicate counts, matching tables by name and columns by position, name and type OID. An update appears as a removal and an addition. Renaming a table looks like dropping one and creating another. Equivalent displayed values can mask storage differences.

The optional `rowImpact` field in v1 reports has state `disabled`, `limit` (more than 32 ordinary public tables on either side) or `compared`. Older reports omit the field. Each entry in `tables` has a table name and before and after totals, with null for an absent table. Missing `removed` and `added` means counts only. This happens for incompatible columns or when value comparison exceeds 500 rows per table or a cumulative 2,000 rows per side in catalog name order. Table names and counts can be sensitive. For expensive scans, clear the checkbox and retry within the 30-second preview limit.

**Keep branch** adopts the tested copy without rerunning the script. Use **Compare** on shows to inspect the price change. **Discard preview** leaves the current workspace intact. A preview uses a fresh session with committed data. Finish any transaction first. Session settings and temporary objects are outside the preview. Database snapshots are limited to 16 MiB. The branch stays in memory until you save a .pga copy.

This workflow runs locally. Sharing SQL requires explicitly attaching a file in [PR reviews](#multi-repository-review-links). Verify the public flow with `mise exec -- node console/scripts/migration.mjs http://127.0.0.1:3000` against a running console.

## Take a database offline

Open **Files** to save a complete `.pga` copy, or select a trusted local file up to 16 MiB and confirm replacement. The original stays on disk. Opening requires a main branch and postgres login and database. Finish open transactions first. Successful replacement discards the old tab state, including editor text and activity. Invalid files leave the old database running.

Downloads contain the entire container, including every branch, role, snapshot and possibly historical data. Keep files private. There is no automatic save or upload. For independent identities use native branch export. See the [round-trip example](../site/content/docs/platform.md).

Build the CLI with `mise exec -- cargo build --locked -p pgarbor-cli`. Run `mise exec -- node console/scripts/files.mjs http://127.0.0.1:3000` against a running console to verify file exchange in Chrome at mobile and desktop widths.

## Develop

From the repository root, run `mise install`, then `mise run platform`. Open [localhost](http://127.0.0.1:3000). Run `mise run test platform` to check the engine, browser bundle, Go binding, MCP, identity fixtures and operator tests. Use `mise run platform build` for a production build. To exercise a running console in Chrome, run `mise exec -- node console/scripts/browser.mjs http://127.0.0.1:3000`.

The platform CI job runs the signed-in browser drill against disposable PostgreSQL, rebuilds with public settings and exercises migrations, charts, branch isolation and CLI file exchange. To run the public suite locally after building the CLI and console, run `cd console && mise exec -- node scripts/smoke.mjs`. It starts and closes its own loopback server.

## Identity setup for a private deployment

Better Auth handles Vercel, GitHub or workplace sign-in, sessions, organizations and teams. Its directory is separate from the local Python operator. Creating an organization grants no access to worker files. The SQL editor remains a disposable browser sandbox even when signed in. Private team projects use a separate worker and verified snapshots.

Configure a dedicated managed PostgreSQL database with verified TLS for the directory. Set the following variables on the server before building and running. Keep production, preview and local credentials separate.

| Name | Purpose |
| --- | --- |
| BETTER_AUTH_URL | Canonical HTTPS origin of this deployment |
| BETTER_AUTH_SECRET | Dedicated random secret of at least 32 characters |
| DATABASE_URL | Connection URL for the pgarbor_web runtime login |
| GITHUB_CLIENT_ID and GITHUB_CLIENT_SECRET | For GitHub login only, a GitHub OAuth application with callback at `/api/auth/callback/github` on that origin |

The deployed app has no password sign-in or shared test user. Prepare the control database before enabling identity. The web server never applies migrations at startup.

### Invitation-only registration

Set `PGARBOR_ORGANIZATION_CREATORS` on the web server to a comma-separated list of up to 100 individual verified addresses, for example `lee@example.org,ops@example.org`. For multiple hosts, put the setting **inside each entry** of `PGARBOR_TENANTS`. For the private stack, use `identity.json`. Restart the web service after editing. The list stays on the server.

| Setting | Who can register | Who can create organizations |
| --- | --- | --- |
| One or more addresses | Listed users and recipients of pending, unexpired invitations with verified email | Listed users with verified email |
| Empty string | Verified recipients of active invitations | Nobody |
| Omitted with Vercel | Same as an empty string | Nobody |
| Omitted with workforce or GitHub | Users admitted by the provider | Any signed-in user |

Use an approved address for the first organization. Then choose **Invite member**, select a team and send the private console URL through your usual channel. The recipient must review and accept the invitation in Teams. Invitations expire after 48 hours. The server checks permission separately when anyone tries to create an organization. Operator capacity grants still control project provisioning.

Addresses are compared in lowercase. Use individual addresses with no wildcard or domain rules. An invalid list disables identity. Removing an address ends its creation privilege after restart. Existing accounts can still sign in and keep their memberships. For offboarding, remove access, cancel pending invitations and revoke sessions separately. Restrict access at the identity provider as well.

### Sign in with Vercel

For a single directory, [register a Vercel app](https://vercel.com/docs/sign-in-with-vercel/getting-started) with the exact redirect URL `https://your-console.example/api/auth/callback/vercel`. Request `openid email profile`. Set `BETTER_AUTH_URL` to the exact HTTPS origin without a trailing slash. Set `PGARBOR_VERCEL_CLIENT_ID` to your app ID. Use just one client authentication method.

| Deployment | Client authentication |
| --- | --- |
| Vercel production | Enable OpenID Connect client authentication on the Vercel app. Restrict issuer, audience and trusted claims to the intended team, project and production environment. Set `PGARBOR_VERCEL_CLIENT_AUTH=oidc_token` and leave `PGARBOR_VERCEL_CLIENT_SECRET` unset. [Better Auth and the Vercel SDK](https://www.better-auth.com/docs/authentication/vercel#oidc-client-authentication) request the deployment identity at each exchange. |
| Separate confidential deployment | Enable client secret POST on the Vercel app. Supply `PGARBOR_VERCEL_CLIENT_SECRET` from the secret manager and leave `PGARBOR_VERCEL_CLIENT_AUTH` unset. |

Both modes still require a dedicated session secret and the control database. Keep provider credentials out of preview builds. Vercel sign-in requires a matching canonical hostname and is disabled when `VERCEL_ENV` identifies a preview. Workload authentication requires `VERCEL_ENV=production`. Never set this system variable manually to emulate production.

Open **Console → Teams → Continue with Vercel**. Choose **Sign in separately** to preserve the current browser database. Return to the original tab and choose **Check sign-in** if needed. **Leave and sign in** replaces the current session. Test the full redirect on the registered hostname before onboarding people. The local test uses synthetic token and profile responses.

A Vercel login creates no organization membership by itself. Invitations require a verified email. Deployment protection is a separate access check. Workforce settings take precedence over Vercel, then GitHub. Incomplete settings for the selected provider disable sign-in. Keep multi-domain directories on their assigned workforce issuers. Plan a directory migration before changing providers.

### Workplace sign-in with OpenID Connect

Choose one provider per directory. [Multiple customer domains](#multiple-customer-domains) can share a Next.js deployment. To use an existing employee directory, configure a confidential web client with authorization code flow and PKCE S256. Use the exact callback `https://your-console.example/api/auth/callback/workforce`. In the identity provider, assign this client only to intended users and configure your MFA policy. Use a separate client and database per environment.

Set all three server variables alongside `BETTER_AUTH_URL`, `BETTER_AUTH_SECRET` and `DATABASE_URL` before building and running the console.

| Setting | Value |
| --- | --- |
| `PGARBOR_OIDC_ISSUER` | Exact HTTPS issuer, for example `https://id.example.org/realms/studio`. Preserve a trailing slash if the issuer includes it. |
| `PGARBOR_OIDC_CLIENT_ID` | Client ID from the provider |
| `PGARBOR_OIDC_CLIENT_SECRET` | Confidential client secret from the operator's secret manager |

[Better Auth's OAuth plugin](https://better-auth.com/docs/plugins/generic-oauth) discovers the provider below the issuer at `.well-known/openid-configuration`. It needs signing keys, a token endpoint and an authorization endpoint. The console requests `openid email profile`. The signed ID token must contain a stable subject, an email and boolean `email_verified: true`. Test your claim mapping before onboarding people. A partial OIDC configuration disables sign-in. Remove all three variables and the Vercel credentials to use GitHub. The independent GitHub App for PR reviews still works with workplace sign-in.

In **Teams**, choose **Continue with your organization**. Choose **Sign in separately** to keep your editor open. A verified login establishes an identity. Existing organization and team assignments control project access. The console never imports roles from claims. All organizations under one hostname share the same provider. Automatic directory sync and single logout remain outside this pilot. Signing out of PGArbor leaves the provider session active.

The directory identifies a workplace account by issuer and subject. Automatic account linking is disabled. Switching issuers or moving from GitHub requires a planned directory migration and revocation of existing sessions. Disabling a person at the provider alone does not remove an existing PGArbor session. Remove organization access during offboarding. [Account write hooks](https://better-auth.com/docs/concepts/database#database-hooks) discard login tokens. Existing rows and historical backups require separate review.

Run `mise run platform projects browser` with Docker, Chrome and OpenSSL. It starts a short-lived Keycloak realm and PostgreSQL on loopback, signs a teammate in twice, checks an unverified email denial, verifies token disposal and exercises team access changes. It creates no external accounts. The expected denial appears as an invalid provider account subject in the test log. Run `mise run platform build` afterward to restore the normal build settings.

### Multiple customer domains

One Next.js deployment can serve independent customer directories. Each customer gets an exact HTTPS origin, its own OIDC issuer, a separate control database and a separate worker. Teams shows the current hostname before and after login. People can use the same verified email on two customer domains. Their accounts, memberships, invitations and projects remain separate. A directory can hold multiple organizations and teams. Assign separate hostnames to organizations that require different identity policies.

1. Point each customer hostname at the deployment and require HTTPS. Preserve the request Host header. Keep preview domains and customer credentials separate. Do not share caches across hosts. Unknown hosts render the public sandbox and have no private API access.
2. For each customer, [prepare its database](#prepare-the-control-database) through migration 014. On the migration host set only that customer's `PGARBOR_MIGRATION_URL`. Check the exact hostname and issuer against the customer’s onboarding record. Run the following command once per database.

```sh
mise run platform database bind https://maple.example.org https://identity.example.org/realms/maple
```

Binding is a release operation. The same pair can be applied again. A different pair is rejected. Both runtime roles lack permission to modify the binding. Every new web connection checks the origin and issuer using [node-postgres onConnect](https://node-postgres.com/apis/pool). Stop old instances before binding an existing database. Never reassign a directory to another customer. A domain change requires a planned migration and session revocation.

3. Set the server secret `PGARBOR_TENANTS` to a JSON array of objects like this example. Substitute values in your secret manager. The application performs no variable expansion.

```json
[
  {
    "BETTER_AUTH_URL": "https://maple.example.org",
    "BETTER_AUTH_SECRET": "<unique random secret of at least 32 characters>",
    "DATABASE_URL": "postgresql://pgarbor_web:<encoded-password>@db.example.org/maple?sslmode=verify-full",
    "PGARBOR_OIDC_ISSUER": "https://identity.example.org/realms/maple",
    "PGARBOR_OIDC_CLIENT_ID": "maple-console",
    "PGARBOR_OIDC_CLIENT_SECRET": "<client secret>",
    "PGARBOR_PROJECT_TEAMS": "<space-separated team IDs>"
  }
]
```

4. Run `mise run platform tenants` from a trusted host with the web configuration. It checks every database binding using the runtime login and reports by array position. Check each issuer separately with a real sign-in. Rebuild and redeploy with the same configuration. Start one worker per database with its own worker login. Never pass the full tenant list to a worker.
5. Open each domain in a fresh browser. Create organizations, enroll teams and confirm the correct invitations and snapshots appear. Use [team slots](#activate-projects-for-a-team) to let owners choose teams without redeploying. Set optional review, GitHub App and fixture settings inside the appropriate object using the existing environment variable names and string values. Register each callback and webhook on that customer's own domain.

The pilot accepts up to 12 entries to bound database pools. Each server process can open three connections per customer per pool. Account for separate serverless instances. Origins, database destinations, sign-in secrets and issuers must be distinct. Use direct web URLs with only `sslmode` and optional `application_name` parameters. Invalid lists disable private routes. Multi-host mode ignores single-host settings. Leave `PGARBOR_TENANTS` unset for a single unbound directory. The web process is trusted across its configured customers. Use separate deployments when process isolation is required.

`mise run platform projects browser` checks two hosts, two Keycloak realms and two PostgreSQL databases. It exercises duplicate email addresses across directories, isolated listings, host-specific project access, rejection of mismatched bindings and the original invitation and removal flow.

### Prepare the control database

Apply all migrations through [017](migrations/017-sql-failure-reasons.sql) before upgrading any private console or worker. Leave the tenant binding table empty in single-host mode. Use a dedicated PostgreSQL database with the public schema as the current schema. Stop workers and back up the database before upgrading. On an existing deployment, use the role that owns the directory, project and queue objects. Resolve ownership differences before applying changes.

Provision three distinct logins through the database provider. Store their credentials separately in your secret manager. Use direct PostgreSQL URLs with `sslmode=verify-full` and trusted CA certificates. The local Docker test uses loopback instead.

| Login | Where to use it | Access |
| --- | --- | --- |
| Non-superuser database owner | Release job only, as `PGARBOR_MIGRATION_URL` | Create and migrate the directory, queue, application objects and runtime grants |
| `pgarbor_web` | Next.js `DATABASE_URL` | Manage the directory and reviews, submit queued projects and read verified snapshots |
| `pgarbor_worker` | Private worker `DATABASE_URL` | Consume jobs, read team grants, finish snapshots and clean up expired reviews |

Start with ordinary runtime logins with no inherited roles, schema creation or administrative privileges. The migration command does not create accounts or set passwords. Give the migration URL only to the release job. From the repository root, review the plan, apply and verify in order.

```sh
mise run platform database plan
mise run platform database apply
mise run platform database verify
```

The plan prints the [Better Auth schema diff](https://better-auth.com/docs/concepts/database) and the repeatable application SQL. The pinned Graphile Worker migrator manages its own queue between those steps. The plan marks where it runs. Apply uses a session advisory lock and independent migration stages. If a stage fails, inspect the failure and rerun the plan before retrying. Do not assume earlier stages rolled back.

[Migration 006](migrations/006-runtime-roles.sql) is required **before upgrading either runtime**. Apply [007](migrations/007-review-migration.sql) before deploying the review attachment UI and API. It restricts public schema creation and Graphile schema access in this dedicated database. The web role uses a fixed [provisioning job](https://worker.graphile.org/docs/sql-add-job) function. The worker checks and locks team grants without permission to edit directory members. Both functions use [restricted search paths](https://www.postgresql.org/docs/18/sql-createfunction.html). Application checks still enforce tenant access. Both services are trusted across the teams they serve.

Verification checks the directory diff, queue revision and selected effective permissions, including the worker's lack of account and session reads. Run a separate privilege audit before admitting customers. Run `mise run platform projects` to test a clean installation, repeat application, permission drift and actual job execution on a disposable database. The browser drill exercises both identities and service roles. The encrypted restore drill restores project data into quarantine and does not recreate live logins.

### Review account sessions

Open **Teams → Sessions** from a recent sign-in. The [session summary](app/api/directory/sessions/route.ts) uses the host's Better Auth instance and checks session freshness. Its private, uncached response contains only a browser family estimate, sign-in and expiration times, and a current-session flag. An account can have multiple sessions from the same browser family.

**Sign out other sessions** requires confirmation. It uses [Better Auth session management](https://better-auth.com/docs/concepts/session-management) to keep the current session and revoke the account's other sessions on this host across all organizations. Identity provider sessions, other customer hosts, downloaded files and browser copies remain separate. Follow your provider's lost-device procedure as well. **Sign out** ends the current session instead.

Run `mise run platform projects browser` to test two Keycloak sign-ins, cancellation, revocation and an unrelated account with a disposable database.

### Invite and manage teammates

Sign in with the configured provider and open **Teams**. Create or select an organization. The active organization appears above its people. Each organization supports five people in the pilot.

1. An owner or admin selects **Invite member**, enters the verified email shown in the recipient’s console, and chooses an optional team. The default role is member. The owner can also invite an admin.
2. The recipient opens **Teams → Invitations → Review invitation**. Check the inviter’s address, organization slug and role before accepting. Accepting switches the active organization. Invitations expire after 48 hours. They appear in the app only. No email is sent.
3. Select **Refresh directory** to see new members without reloading the SQL editor. Cancel an outstanding invitation from the people list. To change team access, join the team and expand its members. Removing a member from a team leaves their organization membership in place.
4. To end organization access, select **Remove** beside the person in the organization list and confirm. Admins can rejoin teams, so team removal alone is insufficient for offboarding. Review pending invitations separately. Revocation cannot recall files already downloaded.

| Access | Organization member | Admin | Owner |
| --- | --- | --- | --- |
| View assigned team project status | Yes | Yes | Yes |
| Create teams, invite members, join teams directly | No | Yes | Yes |
| Create, export and review snapshots on joined teams | No | Yes | Yes |
| View monthly usage for joined teams | No | No | Yes |

Project features also require a [team slot](#activate-projects-for-a-team) or a fixed team grant. The organization directory uses [Better Auth](https://www.better-auth.com/docs/plugins/organization). Run `mise run platform projects browser` for a two-session drill covering invitation cancellation, verified acceptance on mobile, team removal, reassignment and organization revocation. The drill uses isolated test identities and sends no messages.

## Team project pilot

Use disposable data. This path provisions downloadable, immutable PGArbor files. It has no public SQL listener. The service never runs customer SQL or accepts database uploads. An optional review attachment stores SQL text for browser inspection. The web app submits work to [Graphile Worker](https://worker.graphile.org/docs/sql-add-job) in the same PostgreSQL transaction as the project and its activity event. The worker runs the native PGArbor CLI in a fresh directory, verifies the output, then checks membership again before recording the file. It exports the original main branch to make independent copies.

Run `mise run platform projects` with Docker running to exercise the flow without cloud credentials. The test starts a disposable PostgreSQL 18 container on loopback, installs the real identity and queue schemas, restarts the worker, verifies a downloaded file with PGArbor, and checks sibling team access, permissions, revocation and quota races. GitHub Actions runs it with platform checks.

With Chrome and OpenSSL installed, `mise run platform projects browser` also builds the app and exercises the signed-in project flow over loopback HTTPS. This test uses the Better Auth test plugin only in the fixture process. It verifies a browser download through the CLI, then removes its test database. This rebuilds the local Next output with fixture settings. Rebuild normally before serving a production build.

### Read team trends

In **Teams → Trends**, choose a project or keep the whole team selected. Compare 7, 14 or 30 UTC calendar days, including today so far. The buttons show totals for the selected window. Choose a metric to see its daily values. Select a date to open the matching activity log and **Back to trends** to keep your selection.

| Metric | What it measures |
| --- | --- |
| Build outcomes | Ready and failed builds shown side by side. A manual retry produces a separate outcome. An automatic attempt that recovers before publication adds no failed build. |
| Worker p95 | The smallest duration covering at least 95% of measured worker attempts, including failures. The window uses all samples across days. With fewer than 20 measurements, this is the slowest attempt. A day without timed attempts shows **No data**. Queue time and unrecorded crashes are excluded. |
| SQL outcomes | Successes, failures and disconnects by UTC completion day. Filter by outcome or failure reason to inspect its daily counts and events. Unclassified failures have no recorded reason. Admissions without a result have no outcome. |
| SQL p95 | The 95th percentile across all measured successful server requests in the window. Includes runner startup. Excludes failures, disconnects and successes without a duration. Open a day to see that day's timed successes. |
| Exports | Files prepared for download, CI or review. This counts events even when the recipient disconnects. |
| Review events | Link creation, manual retirement, expiration cleanup and retirement after a change. A single link can produce several events. |

Bars scale to the largest daily value of the selected metric. The chart refreshes every 30 seconds while open. Use **Activity log** for event details and individual timestamps. SQL trends use the timestamp of the outcome event. Monthly usage tracks the admission instead, which may fall in a different day or month. Apply migration 017 before starting this version of the console.

### Investigate project activity

Open **Teams → Activity log** on an enabled team. Select a project and **Failures** to find failed builds or individual worker attempts. Switch to **Builds** to see the queue, retries and eventual publication. A successful worker attempt can still be followed by a failed publication when permissions change. Event times use UTC. Duration is the measured worker time, so a ready event and its successful attempt can show the same duration.

Choose **Exports** and enter a numeric GitHub Actions run ID to find files prepared for that run. Prepared bytes measure server output, even when the client disconnects. For review link creation, retirement, expiration and stale revisions, select **PR reviews**. Use the date filter for a single UTC calendar day. Combine filters or clear them to restart at the latest event.

Each page holds up to 20 events. The first refreshes every 30 seconds while open. **Older** and **Newer** navigate by event time and ID. For events with the same timestamp, ID order is stable and does not imply execution order. Late arrivals can change an earlier page. Refresh before drawing conclusions.

**Save page .jsonl** downloads only the displayed events, one JSON object per line, for use with local log tools. Deduplicate by the event's `id` when combining pages. Handle the file as private team data. Saving this metadata creates no snapshot export.

All current members of an enabled team can inspect its activity. Entries include project names and identifiers, worker timing, file size and GitHub run numbers where available. Actor IDs, account details, SQL and file contents are excluded. This is project history only. Directory changes and capacity decisions are separate.

### Retry a failed build

In **Teams**, find a failed project. Confirm the worker is healthy and you still have access. Select **Retry build** to use the original name, template, source and project slot. An owner or admin on that team can retry even when the original creator has left. The worker checks the requester’s current access before building and before publishing. An existing ready file cannot be replaced.

Each project has two manual retries. Each queued build gets up to three automatic Graphile attempts. Wait for a final failure before retrying. A stalled queue needs operator attention. The activity list keeps the failure and retry events, and the queue timer restarts. After the second manual retry fails, contact the operator.

**Upgrade order.** Stop all old workers, back up the control database and apply the migrations through 014. Upgrade every worker before enabling the updated console. Old jobs without a generation number refer to the original build. Older workers cannot distinguish retried jobs, so keep them stopped following the upgrade. If monitoring is enabled, reapply [the optional view](migrations/002-monitoring.sql).

### Open a team snapshot in SQL

In **Teams**, find a ready project and choose **Open in SQL**. A fresh tab shows the snapshot name, size and branch. Select **Open private branch** to export the file into that tab and fork `main` into `work-<project prefix>`. The editor opens after the browser engine reads the database and creates the branch. You can also open a ready copy this way. No pull request or GitHub installation is required.

Try a change, compare against `main`, then choose **Files → Save .pga copy** to keep both branches offline. To start over, open the team snapshot again from **Teams**. Local edits never update the stored snapshot. This workflow uses an existing snapshot and consumes no additional project slot. For recovery after storage loss, see [Recover private projects](#recover-private-projects).

The link contains team and project IDs. Opening requires current team membership and an owner or admin role in the active organization. The server checks access again when it exports the file. Each export counts toward usage, even if a browser fails to open the bytes. Access revocation blocks future exports. People retain any files they already exported.

### Activate projects for a team

Give an organization a small pool of team slots. An owner can move an unused slot between teams from the console. A slot covers one team with up to five projects. This private pilot limit is separate from proposed subscription pricing. No payment is collected.

1. Apply through migration 014 and upgrade the web app and worker together. Start the worker against the same control database. Every organization starts with zero self-service slots.
2. The owner opens **Teams**, selects the organization and finds its ID below the organization name. The operator checks the ID and target database. From a migration host with `PGARBOR_MIGRATION_URL`, set the total allowance to a value from zero through five.

```sh
mise run platform database capacity "$ORG_ID" 2
```

3. The owner joins the intended team and selects **Enable projects**. Choose **New project**, name it and queue a snapshot. The worker reads activation directly from PostgreSQL. Team membership, organization roles, CI fixture rules and repository approval still apply.
4. To reassign an empty team, select **Release empty slot** and activate another team. Queued, ready and failed projects all keep a team occupied. The server also checks this rule when another person queues a project concurrently. Set capacity to zero after releasing all slots to stop further self-service activation.

Owners can manage slots only on teams they belong to. Admins can manage projects after activation. Losing team membership revokes access without releasing the slot for everyone else. To reconcile changes, an operator can inspect `public.pga_capacity_events` in event ID order. It records changes to the allowance and slot assignments. It includes actor identifiers and is excluded from project recovery archives along with active grants. Revalidate access separately after recovery.

The existing `PGARBOR_PROJECT_TEAMS` list grants fixed access independently of self-service slots. Keep fixed IDs identical on the web and worker. Use a single mechanism per team to avoid overlapping grants. Removing a fixed ID leaves a database activation intact. A grant allows owners to choose any team they join in that organization. Keep capacity at zero if only named teams are eligible.

### Organization export windows

Upgrade every web instance before using this control. For the private stack, follow [Pause one organization](STACK.md#pause-one-organization). For a separately managed deployment, select the correct tenant database with `PGARBOR_MIGRATION_URL` on the operator host and use `mise run platform database organization ORG_ID status`. Substitute `export-only` or `active` for `status` to make a change.

Apply migration 019 before using the updated commands. Each result shows the combined organization decision under lock. An `active` request clears the operator window and can still report `export-only (owner)`. Check any stack-wide restriction separately.

Admissions take a shared lock on the organization until commit. An operator change waits up to ten seconds for the exclusive row lock. If it times out, check status before retrying. Repeating the same mode preserves the original start time. Inspect `public.pga_export_windows` for current windows and `public.pga_access_events` in ID order for changes. The actor is the database login. Keep operator attribution in your deployment logs if you share a migration login. These records are outside project archives. Reconcile them from your control database backup before reopening a recovered service.

### Owner incident controls

Drain older web instances before enabling this feature. Apply [migration 019](migrations/019-owner-pauses.sql) with `mise run platform database apply`, verify with `mise run platform database verify`, then upgrade every web instance. Earlier releases ignore owner pauses. Before rollback, place affected organizations in operator export windows and verify those windows first.

Owners use [Teams → Project access](../site/content/docs/team-sql.md#pause-an-organization-during-an-incident). The last revision in `public.pga_owner_pauses` records the owner decision and actor ID. The web role can append decisions but cannot edit history or change operator windows. The organization lock serializes owner changes with project admission and operator changes. A stale revision returns 409. Stack and operator restrictions block owner changes. A resume requires new GitHub fixture identities issued after the latest owner decision.

Use `SELECT public.pga_project_paused($1)` with the organization ID for the combined database decision. Check stack-wide mode separately. Keep owner decisions with the control database backup and reconcile before resuming after recovery. If no owner can sign in, restore owner access through your identity recovery process.

### Set up a private worker

1. [Prepare and verify the control database](#prepare-the-control-database). Migration 002 is optional for operator monitoring. Graphile requires a direct connection with session support.
2. Sign in and create an organization and team. Choose [self-service team slots](#activate-projects-for-a-team) or supply a fixed space-separated `PGARBOR_PROJECT_TEAMS` list on both services. Rebuild and restart for environment changes. Slot changes take effect without a restart.
3. Run `mise run platform worker` from the root in an isolated private environment with a direct `DATABASE_URL` for the same database. This starts a single consumer. Run the exact same PGArbor version on each worker. Do not give the worker OAuth secrets or deploy the worker inside Vercel.
4. Join the team explicitly. Team members see status and recent activity. Organization owners and admins who also belong to the team can create a blank or sample project, download a verified file and copy a ready project. Check the exported file offline with `pgarbor verify FILE.pga`.

### GitHub Actions

Choose **CI access → Copy CI URL** on a ready orchard or blank project. The URL identifies a fixture. Your operator must explicitly authorize the repository, protected workflow and environment before any run can use it. [Set up a disposable CI database](../.github/actions/fixture/README.md). Prepared downloads count toward usage and appear under Recent activity with the GitHub run ID.

#### Pause project CI downloads

Before upgrading, drain old web instances and apply [014](migrations/014-fixture-access.sql) using `mise run platform database apply`. Run `mise run platform database verify` and replace every web instance before relying on this control. Older instances ignore pauses. Preserve the event ledger during backup and recovery. The latest numbered CI access event for each project is the authoritative setting.

An organization owner or admin who belongs to the project team can open **CI access** and choose **Pause CI downloads**. A pause blocks new GitHub fixture requests, even if an operator configures a workflow later. It leaves team downloads, project copies, review links and other projects alone. A request admitted before the change can finish. An organization or stack export window blocks changes and GitHub deliveries.

Choose **CI paused → Resume CI downloads** to remove the project pause. Only fresh GitHub identities issued after the change can pass. Request a new token on the next second or start a fresh run. All existing workflow, creator, team, organization and duplicate-delivery checks still apply. A stale tab gets a conflict and must review the latest state. Review transitions under **Activity log → Event type → CI access**.

### Stripe sandbox subscription events

This optional test receiver is off by default. It only runs on a private, host-bound tenant with an explicit mapping. It has no Stripe API key and makes no Stripe API calls. It never grants capacity, changes access or collects money.

1. Apply [migration 018](migrations/018-sandbox-events.sql) and run the control database verification before upgrading the web process. Run `mise run pricing` to compare the sandbox's PGArbor products and prices with the catalog.
2. For a dedicated test customer, independently confirm the sandbox customer and subscription IDs and the intended organization ID. Use a [Stripe sandbox webhook endpoint](https://docs.stripe.com/webhooks) for that host's `/api/stripe/sandbox`. Select snapshot events for `customer.subscription.created`, `customer.subscription.updated` and `customer.subscription.deleted` from the account itself. Preserve the raw request body and [Stripe-Signature header](https://docs.stripe.com/webhooks/signature). Keep endpoint secrets out of browser settings, logs and source control.
3. In a private stack, save a mode 0600 file named `stripe-sandbox.json` beside `identity.json` and restart. With a managed tenant directory, supply the same JSON as a string in that host's `PGARBOR_STRIPE_SANDBOX` field inside `PGARBOR_TENANTS`. Run `mise run platform tenants` against that directory to check organization IDs and database bindings. Replace all placeholders below.

```json
{
  "secret": "whsec_REPLACE_WITH_TEST_ENDPOINT_SECRET",
  "bindings": [
    {
      "organization": "ORGANIZATION_ID",
      "customer": "cus_REPLACE",
      "subscription": "sub_REPLACE"
    }
  ]
}
```

Use one binding per organization and up to 100 per host. Give every host a separate endpoint secret. Never share a customer or subscription across bindings. Invalid or duplicate configuration disables sandbox delivery across the directory while leaving sign-in available. Remove a binding and restart to stop displaying its history. Disable the endpoint in Stripe before retiring the receiver.

4. Resend a matching test event. In **Teams → Monthly usage → This month**, refresh as an organization owner with access to an enabled team. Check the plan, cadence, event time, status and scheduled cancellation. Resend the same event and confirm the list stays unchanged. The newest ten events span all months. Equal Stripe timestamps use receipt time as a display tie-breaker. Treat the list as history only. [Delivery order can vary](https://docs.stripe.com/webhooks#event-ordering). Reconcile with Stripe before acting.

The endpoint verifies up to 512 KiB with Stripe's SDK and a five-minute signature tolerance. It ignores unrelated subscriptions and event types, rejects live mode and Connect events, and requires one unit of an active PGArbor monthly or yearly USD price matching the catalog. A successful delivery or ignored event returns 204. An unconfigured host returns 404. Check signature failures (401), unsupported payloads (400), oversized bodies (413) and database failures (503) separately.

The control database stores the event ID, organization ID, a digest of the binding, event and receipt times, action, plan, term, status and cancellation flag. It retains these until organization deletion or operator cleanup. Customer and subscription IDs remain in private configuration. The usage download excludes this history. Never use a test event for entitlement or invoice decisions.

Run `mise run platform projects browser` for signed local fixtures, retries, role changes, isolation, mobile display and export checks. This test never contacts Stripe.

### Reconcile Stripe sandbox subscriptions

Run this read-only check on a trusted operator host after enabling [subscription events](#stripe-sandbox-subscription-events). Use the same configuration revision as the running receiver. Sign the mise-managed Stripe CLI into the intended sandbox with its default profile. The command passes only `HOME` and `PATH` to Stripe and never forwards the tenant configuration, webhook secrets or API key environment variables. Run `mise run pricing` to check the catalog first.

- For a managed directory, set `PGARBOR_TENANTS`, run `mise run platform tenants`, then run `mise run platform reconcile-sandbox`.
- For the private stack, leave the stack running. Use the same stack home and database port, then run `mise run stack reconcile-sandbox` from another shell.

For each configured binding with an unambiguous event, the command [retrieves just that subscription](https://docs.stripe.com/api/subscriptions/retrieve). It verifies the customer and subscription IDs and runs the same test-mode and catalog checks as the receiver. The report compares the plan, term, status and cancellation-at-period-end flag. It reads the event state again after the lookup. It never creates subscriptions or changes access.

The JSON lists one-based tenant and binding positions in configuration order. Keep the report with the configuration revision so those positions remain meaningful. Exit zero requires at least one check and a match for every configured binding. Database or configuration failures can stop the check without a report.

| Result | Operator action |
| --- | --- |
| `match` | The four fields agreed at the check. Review invoices and payment state separately. |
| `no_event` | Verify the mapping and resend a matching signed sandbox event. |
| `ambiguous` | Conflicting snapshots share the newest timestamp. Inspect Stripe directly. Receipt order cannot establish which state came last. |
| `changed_during_check` | Repeat after delivery settles. |
| `lookup_failed` | Check CLI sign-in, sandbox selection and connectivity. |
| `invalid_subscription` | Check the customer, subscription, test mode, quantity and active price against the catalog. |
| `drift` | Inspect the named fields in `differences`, review missing deliveries and resend the relevant event. |

This check cannot prove complete delivery, payment or entitlement. A missed change that later reversed can still produce a match. Never grant service or collect money from this report.

### Check the latest sandbox invoice

With the same operator setup, run `mise run platform reconcile-invoices` or `mise run stack reconcile-invoices`. This repeats subscription reconciliation and [expands the latest invoice](https://docs.stripe.com/api/subscriptions/retrieve) on each scoped lookup. The Stripe CLI requests API version `2026-12-16.endive`. No account-wide listing or write is needed.

Use a full-price Builder or Team subscription with a single recurring item. After a simulated failed renewal, save the report privately. Repeat after a successful retry and compare the period, invoice status and attempt count. Period boundaries are Unix seconds. The report omits invoice links and provider identifiers. Check the exact invoice identity in the sandbox before drawing conclusions across runs.

| Additional result | Operator action |
| --- | --- |
| `no_invoice` | Confirm the test subscription has generated an invoice. |
| `invalid_invoice` | Check the expanded invoice, customer, test mode and subscription association. |
| `review_invoice` | Check the billing reason, currency, item, price, period and line count. Handle prorations manually. |
| `invoice_amount_mismatch` | Compare the expected USD cents to the line, subtotal, total, amount due and remaining balance. Investigate credits, tax and discounts. |
| `invoice_unsettled` | Review the payment attempt and retry schedule. A void or uncollectible invoice needs operator review. |

Exit zero requires every subscription to match and its latest invoice to show the full catalog amount paid for the current item period. A canceled subscription can still have a paid invoice. Keep entitlement decisions separate. Check refunds, disputes, out-of-band payments, earlier invoices and provider settlement independently before closing a month.

### Check a sandbox renewal cycle

Run `mise run platform reconcile-cycles` for managed tenants or `mise run stack reconcile-cycles` for the private stack. Use the same signed-event setup and sandbox CLI profile as for the latest invoice. Each lookup filters [Stripe invoices](https://docs.stripe.com/api/invoices/list) by both the configured customer and subscription. Keep reports private. These commands make no writes to Stripe and never grant access.

1. Start with a dedicated, full-price test subscription and a matching signed event. Before the first renewal, expect `missing_renewal`.
2. After a simulated payment failure, check for `invoice_unsettled`. A changed subscription status can also require a fresh signed event before invoice checks resume.
3. Repeat after payment succeeds. Check the attempt counts in `periods` from oldest to newest. Verify the period boundaries in UTC and compare `totalCents` to the expected sum across the initial purchase and all observed renewals. The total is cumulative, even for annual plans.
4. Keep the failed and successful reports alongside independent provider records. A zero exit requires all configured subscriptions to pass.

The check supports an initial purchase and up to 99 renewals at a single price, product and cadence. Each period starts at the original UTC day and time, clipped to the last day of shorter months. A gap, overlap, unexpected billing reason or duplicate invoice needs manual review. A numbered `period` starts at one for the initial purchase. `incomplete_history` includes pagination. `history_changed` means the list and expanded latest invoice disagree. Refresh the signed events and rerun. Review plan changes, trials, custom anchors and prorations separately.

A match establishes consistency of the observed invoice fields only. Verify refunds, disputes, out-of-band payments and settlement independently. Do not use the lifetime total as recognized monthly revenue.

### Check sandbox payments and reversals

Run `mise run platform reconcile-payments` or `mise run stack reconcile-payments` with the same test subscription bindings. This includes the full renewal cycle check. For each validated invoice, the operator reads its [invoice payments](https://docs.stripe.com/api/invoice-payment/list), expanding the PaymentIntent and latest [charge](https://docs.stripe.com/api/charges/object). It then checks for [refunds scoped to that charge](https://docs.stripe.com/api/refunds/list). Allow up to two extra CLI requests per period. There are no payment writes or access changes.

Only one paid PaymentIntent with one successful, fully captured USD charge at the catalog price is supported per invoice. On a match, compare `checkedCharges` with the number of periods. For a failure, `period` counts from one at subscription creation. Resolve the first discrepancy and rerun.

| Result | Investigation |
| --- | --- |
| `review_payment` | Check for split or out-of-band payments, missing expansions, mismatched customers, live objects, partial capture or a reused payment. |
| `disputed_charge` | Inspect dispute history and outcome in the sandbox, including any refund on that charge. |
| `refunded_charge` | Check the refunded amount in cents and confirm whether it was partial or full. |
| `review_refunds` | Check for a refund attempt even if the refunded balance is zero. Investigate failed or pending attempts and incomplete responses. |
| `lookup_failed` | Verify sandbox profile, connectivity, CLI version and rate limits before retrying. |

This is a point-in-time observation. A reversal can arrive later. Compare provider balance transactions, fees and payouts separately before settling a month. Exercise successful and reversed cases with dedicated test records before relying on the integration. Keep checkout disabled.

### Check sandbox charge balances

Run `mise run platform reconcile-balances` or `mise run stack reconcile-balances` with the same bindings. The command adds one [balance transaction lookup](https://docs.stripe.com/api/balance_transactions/retrieve) per verified test charge. It follows the transaction ID on that charge. It never lists the shared account balance.

- **Match** requires every period to have a distinct available USD charge entry. Check the charge source, gross amount and the relationship between [fee and net](https://docs.stripe.com/api/balance_transactions/object). Compare `totalCents` against the sum of `balance.feeCents`, `balance.availableNetCents` and `balance.pendingNetCents`.
- **`balance_pending`** means a charge has no balance entry yet or funds are pending. If the entry is missing, the report stops at that period without totals. Otherwise, inspect `balance.entries` for the period, status and `availableOn` Unix timestamp. Retry after availability.
- **`review_balance`** flags an invalid or reused entry, a source mismatch, unexpected currency, incorrect amounts or an unknown status. Inspect the provider records privately. Foreign currency and non-charge entries require a separate review.

For example, two synthetic $12 charges with $0.75 fees each and one pending charge yield $1.50 fees, $11.25 available and $11.25 pending. The command exits nonzero until both are available. These sample fees are illustrative. Compare payouts, separate billing fees, reversals and actual bank deposits independently. Sandbox availability cannot prove cash receipt.

### Monthly usage

An organization owner can open **Teams → Monthly usage** for this month or last month. Project activity covers **only enabled teams they currently belong to** in the active organization. Membership changes affect historical visibility. Refresh after exporting a file. **Usage JSON** saves the displayed snapshot locally with organization, team and project identifiers. Treat names and usage as private.

**Capacity today** compares current measurements with proposed workspace plans. `capacity.members` counts everyone in the active organization once, including people outside your teams. `capacity.previews` counts unexpired review links in visible teams. A shared link for several repositories uses one slot. Last month's statement returns `capacity: null` because historical membership and concurrency are unavailable.

The public sandbox offers the same comparison under **Teams** with editable local inputs. Try changing one seat to four to see the Team threshold. Amber starts at 80%, an exact limit still fits and exceeding either plan never incurs an overage. Missing build or server SQL timings suppress the recommendation. The comparison uses decimal GB. The yearly switch changes the displayed term while allowances remain monthly. Actual pilot provisioning limits still apply independently.

The report uses half-open UTC calendar months. The current month ends at the database query timestamp. Each row represents one verified file retained at the cutoff, including copies. Project names and team names reflect the current directory. There is no invoice, payment or Stripe request.

| Field | How to reconcile it |
| --- | --- |
| `bytes` and `byteSeconds` | File payload size, and payload size multiplied by seconds held within the period, rounded down per file. Divide total byte-seconds by 3,686,400 for KiB-hours. Excludes physical database overhead and backups. |
| `exports` and `exportBytes` | Each committed export preparation counts, including repeats. Multiply by payload size. The client may disconnect before receiving the file. |
| `sqlDays` | One entry per active UTC start day per project. `runs` counts admissions, `failed` counts paired failures and `missing` counts admissions without a paired outcome. Subtract `failed`, `disconnected` and `missing` from `runs` to get successes. `elapsedMs`, `failedMs` and `disconnectedMs` are decimal strings. No SQL, results or actor IDs are exported. |
| `builtInPeriod` and `buildMs` | New files and wall time spent creating and verifying each successful file. Excludes queue time, failed attempts and idle capacity. A null timing means an older file or an unmeasured build. |

**Team run limits** shows the monthly cap for each visible team with a verified snapshot. The statement's `runLimits` array includes team ID, name, admissions, limit and effective revision. A null limit means no monthly cap, zero means paused and revision zero means no recorded setting. The cap applies across the team's projects and stays independent of the day filter. The previous period uses the latest revision recorded strictly before the cutoff. A month-end cap alone cannot explain every admission earlier that month.

**[Plan remaining runs](../site/content/docs/team-sql.md#plan-the-rest-of-the-month)** uses the active statement cutoff and team-scoped daily admissions. The starting rate rounds up the mean of the last seven complete UTC days available this month, including inactive days. Planned volume equals admitted runs plus extra runs today plus the daily rate times remaining full days. The chart compares demand to the current saved cap and ignores hourly enforcement. Inputs stay local and out of exports. A preview fills the usual cap form. Saving still requires an editable team and the current revision.

**Cap history** loads separately on expansion. The owner-only route checks active organization, membership and project enablement on every page. It returns ten revisions at a time through the selected revision, including the previous and new limits and the stored actor ID. It can include changes from prior months. Treat screenshots as private. History and actor IDs stay out of the usage download. [Review and adjust limits](../site/content/docs/team-sql.md#review-team-caps-and-changes).

**Server SQL** appears when the visible projects have admissions in the selected month. The day filter changes just the run breakdown. The plan estimate and download always cover the entire selected period. Compute hours combine successful build time with elapsed server SQL time, including failed runs, time before a disconnect and response handling. The [operator ledger](#organization-ledger) also covers teams outside your view and separately measures failed build attempts.

Run `mise run platform projects browser` to check the signed-in report against a downloaded file. The regular projects test also exercises month boundaries, access changes and repeated exports. Encrypted recovery includes timings in the existing project table.

### Operational limits

The pilot permits five projects per team, including queued and failed jobs. File size is capped at 4,000,000 bytes for a single download. The small snapshots live in PostgreSQL. This design needs external storage, retention, billing metering and scheduled off-site recovery tests before larger datasets. The team foreign key blocks removal of a team with retained projects. Do not delete data to release a slot without an export and an approved retention decision.

Check the worker log for failed tasks. Graphile retries execution failures up to three attempts. A revoked grant causes queued work to fail without publishing data. Successful retries cannot replace a ready file. A crashed host can leave local scratch files for operator cleanup. No automated removal or support SLA is offered. Events record file preparation, not receipt by the client.

## Publish

Build from the repo root first to refresh the WASM assets. Deploy the prepared `console/` directory to the **pgarbor-console** Next.js project using the Vercel CLI through mise. Verify the production URL with the browser script. Git-triggered builds are ignored because this standalone project needs the engine generated from the monorepo. Never place server credentials in public assets.

The generated UI primitives retain [shadcn's MIT notice](components/ui/LICENSE.md). New PGArbor code is covered by the [repository license](../LICENSING.md).

## Organization ledger

Apply [008](migrations/008-ledger.sql) with `mise run platform database apply` **before** starting a worker that records attempts. Run `mise run platform database verify` afterward. Schedule this upgrade during a quiet period. It locks and backfills the event table, builds indexes and rejects conflicting terminal events. Investigate conflicts before retrying. Old workers continue publishing snapshots but omit attempt telemetry.

Apply [013](migrations/013-query-ledger.sql) before rolling out the SQL meter and refresh the reporting grants below. An old web process can still finish requests, but its admissions lack paired timing and will block reconciliation. Drain requests before upgrading.

For [017](migrations/017-sql-failure-reasons.sql), drain web requests, apply and verify migrations, then upgrade every web instance. For monitored deployments, reapply the optional health view before restarting the collector, Prometheus, Grafana and any Datadog relay. Verify the four new gauges. Older web processes leave failure reasons blank. The ledger keeps earlier outcomes unchanged.

For [016](migrations/016-team-run-limits.sql), see [monthly server run limits](STACK.md#monthly-server-run-limits) for rollout, audit history and recovery.

For [015](migrations/015-query-disconnects.sql), drain the web processes, run `mise run platform database apply` and `mise run platform database verify`, then upgrade every web process and reporting client together. Reload existing dashboards. Older clients can mistake a disconnected run for a success. Earlier failures keep their original classification.

An operator can reconcile usage across all teams without changing memberships or granting owners access to another team's data. Use a dedicated, trusted reporting login on the control database. This role can read measurements across organizations. Keep it outside both runtime services. Grant database connection, schema usage and only the following columns to the reporting login.

```sql
GRANT SELECT (organization_id, at, action, reconstructed, payload_bytes, ready_ms, attempt_ms,
              event_id, query_start, query_ms)
ON public.pga_events TO pga_reader;
```

Supply its direct PostgreSQL URL as `PGARBOR_LEDGER_URL` from your secret manager. Use `sslmode=verify-full` outside loopback. Substitute the active organization ID and a UTC calendar month.

```sh
mise run platform ledger "$ORG_ID" 2026-12
```

The command returns a single JSON report. No supporting events means the command fails. Integer totals are decimal strings. The report is provisional even when `ended` is true. A transaction can still commit late. The command never freezes a month or contacts Stripe.

| Measurement | Interpretation |
| --- | --- |
| `retained_bytes`, `byte_seconds` | Verified file payloads through the cutoff, including earlier publications. Assumes immutable retained files. No deletion path exists yet. |
| `prepared_bytes` | Snapshot bytes prepared for downloads, PR reviews and CI. Excludes SQL attachments, headers and delivery confirmation. |
| `measured_attempt_ms` | Wall time building and verifying files, including `failed_attempt_ms`. Each project, queue job and attempt number contributes at most once. Missing worker completions, process crashes, queue delays and idle time remain unmeasured. |
| `sql_runs`, `failed_sql_runs`, `unmeasured_sql_runs` | Count admitted requests in their UTC start month. A missing outcome, including a crash or revoked access before completion, blocks closing. Do not infer timing from neighboring events. |
| `disconnected_sql_runs`, `disconnected_sql_ms` | Client disconnects and their measured time, included in total admissions and elapsed time. Omitted when there are none to preserve existing closed statements. A disconnect can follow a stop request, a closed tab or a network interruption. |
| `measured_sql_ms` | Elapsed web-to-runner time including transfer and response processing, rounded up per request. Includes `failed_sql_ms` for errors, timeouts and busy responses. This measures elapsed time, separate from provider CPU usage. |
| `published_build_ms` | Successful publications only. Compare with attempt time and never add the two. A rejected job can fail before a build starts. |
| `failed_projects` | Failed builds in the month. A project that fails again after a manual retry contributes another failure. Later success preserves the failure history. |
| `reviews_created` | New review links during the period. Concurrency is a separate capacity measurement. |
| `reconstructed_inputs` | Historical rows attributed using the team directory and file size at migration. Investigate nonzero values here, in `missing_sizes` or in `untimed_publications`. |

The trigger stamps new events at insertion. Runtime roles can append events and cannot edit or erase them. This still trusts the producing services and database administrator. Keep operator reports private. Reconcile independently with provider records. Run `mise run platform projects recovery` to exercise retries, revocation, ledger migration, reporting and restoration. Quarantine keeps the event data and omits the live attribution trigger.

### Compare a month against provider costs

Use the same read-only ledger login. Prepare an independent evidence file for **one organization, one UTC month and one full-term plan**. Use absolute paths outside the checkout. These sample totals illustrate the format. Replace them with your own records.

```json
{
  "organization": "org_example",
  "month": "2026-11",
  "reference": "allocation-2026-11-v1",
  "plan": "builder",
  "term": "month",
  "observed": {
    "measured_attempt_ms": "108000000",
    "byte_seconds": "5184000000000000",
    "prepared_bytes": "2000000000"
  },
  "cost_cents": {
    "compute": "75",
    "storage": "36",
    "transfer": "16",
    "shared": "35",
    "support": "50"
  },
  "explanations": {}
}
```

**Cloudflare credits.** Enter all costs before promotional credits. Optionally add this top-level field for the share of an actual Cloudflare statement allocated to the organization. This example assigns 36 cents of storage and 5 cents of shared costs to Cloudflare.

```json
{
  "cloudflare": {
    "cost_cents": { "compute": "0", "storage": "36", "transfer": "0", "shared": "5" },
    "applied_credit_cents": "30"
  }
}
```

The report shows 11 cents of net Cloudflare spend in `cash.cloudflare_net_cents` and 182 cents of total allocated costs after credit. Gross costs remain 212 cents for both margin scenarios. Include only credits applied for this month. Keep the unused balance and expiry in your forecast. Reconcile all organization shares to the provider statement before closing. Use the [portfolio check](#reconcile-a-cloudflare-statement) to catch excess allocations across organizations. Omit the field to reproduce older reports.

If the month includes SQL admissions, also supply `observed.measured_sql_ms` as a decimal string from independent runner records. Assign the whole duration to the admission month even when the response arrives in the next month. Explain differences in timing boundaries. Include the cost in `cost_cents.compute` once alongside builds. Without admissions the ledger omits all five SQL fields and the evidence format above stays unchanged. Earlier baselines that include unpaired SQL admissions must be kept for review and cannot be verified as complete.

Use `builder` or `team` with `month` or `year`. Supply unsigned whole numbers as decimal strings. Use a short internal allocation reference with letters, digits, dots, hyphens or underscores. Keep account numbers, credentials and customer data out of these files.

1. Attribute provider compute time in milliseconds, storage over time in byte-seconds and outbound bytes to the organization. Record the corresponding monthly costs in USD cents plus allocated shared operations and loaded support. Include idle time, backups and other overhead exactly once. Keep the source invoices and allocation rules separately.
2. Compare independent totals with ledger values. Each variance is observed minus recorded. For every nonzero variance investigate the cause and add a note under the matching key, for example `"explanations": {"byte_seconds": "Backup retention included in storage allocation"}`. Unsupported explanations need human review. Reconstructed events, missing sizes, untimed publications and open periods block closing.
3. Save a baseline after allowing time for late arrivals. Use a private directory with restricted access. The command requests mode 0600 and refuses to replace an existing path. Store the result, evidence and source revision in protected versioned storage. The local file alone provides no tamper protection.
4. Run verification after settlement. It recomputes the report against the current ledger, evidence and price catalog. Any report change or blocker fails verification. Review differences and use a new path for an approved correction. Keep the previous version.

```sh
mise run platform ledger org_example 2026-11 "$HOME/private/evidence.json"
mise run platform ledger org_example 2026-11 "$HOME/private/evidence.json" close "$HOME/private/baseline.json"
mise run platform ledger org_example 2026-11 "$HOME/private/evidence.json" verify "$HOME/private/baseline.json"
```

The report compares the proposed full subscription price with allocated spend. The annual model spreads one payment and its estimated fee over twelve months. It uses the [commercial assumptions](../docs/COMMERCIAL.md#will-it-make-money) of 3.6% plus 30 cents per payment. It rounds only for display. `margin_bps` uses 100 basis points per percentage point. Targets are 70% at reported costs and 50% at double allocated costs, with the payment fee held constant. A loss can still be recorded. These estimates omit taxes, churn, refunds, discounts, plan changes and proration.

This is a local comparison of aggregate totals. It cannot verify the source records, determine plan eligibility, detect offsetting errors or lock a database period. No Stripe calls, customer invoices, charges or overages occur. The reported amount due is always zero.

## Reconcile a Cloudflare statement

After closing each organization, compare the whole cohort to the PGArbor share of one settled USD statement. Use the read-only ledger connection above. Save a private manifest with an internal statement reference and absolute file paths. The example assigns 116 cents of storage and 10 cents of shared operations across two organizations. A credit of 111 cents leaves 15 cents of Cloudflare spend.

```json
{
  "month": "2026-11",
  "reference": "archive-2026-11",
  "cloudflare": {
    "cost_cents": { "compute": "0", "storage": "116", "transfer": "0", "shared": "10" },
    "applied_credit_cents": "111"
  },
  "accounts": [
    { "organization": "org_a", "evidence": "/private/a.json", "baseline": "/private/a-closed.json" },
    { "organization": "org_b", "evidence": "/private/b.json", "baseline": "/private/b-closed.json" }
  ]
}
```

```sh
mise run platform ledger --portfolio "$HOME/private/portfolio.json"
```

The command verifies each baseline against its evidence, current prices and one read-only database snapshot. A repeated organization, blocked or changed baseline, unequal resource total or credit mismatch stops the report. Organizations without a Cloudflare allocation contribute zero to the statement and still count toward margin. The report includes aggregate amounts only, plus the month, reference and organization count.

For mixed plans the command sums revenue, processing fees and costs before rounding. It divides total contribution by total revenue to evaluate both targets. Credits affect only the cash figures. A missed margin target returns a valid report with `meets_target` set to `false`.

Check the roster against the pilot list and the totals against the original invoice. The command cannot establish roster completeness, detect offsetting mistakes or prevent the same statement from being used in separate runs. Retain the manifest and report with the protected baselines. This workflow requires no Cloudflare or Stripe credentials.

## Export a closed month to Databricks

Use this operator-only export to compare projected contribution with actual allocated spend. Keep it in a restricted finance workspace. Anyone with access can link an account across months and infer its usage and costs. Obtain authorization for that destination before transferring any data.

1. Close the month using the procedure above. Keep the read-only ledger connection configured. On a trusted POSIX filesystem with hard links, create a private landing directory and a dedicated random key **once per control database**. Keep the key outside the directory and back it up separately.

```sh
umask 077
mkdir "$HOME/private/monthly"
mise exec -- node -e 'require("node:fs").writeFileSync(process.argv[1], require("node:crypto").randomBytes(32), {flag:"wx",mode:0o600})' "$HOME/private/monthly.key"
```

2. Export one organization and UTC month. Use absolute paths. The command checks the current ledger, catalog and evidence against the closed baseline before writing one JSON line.

```sh
mise run platform ledger org_example 2026-11 "$HOME/private/evidence.json" export \
  "$HOME/private/baseline.json" "$HOME/private/monthly" "$HOME/private/monthly.key"
```

3. Keep the local directory and its hidden key binding intact. The receipt gives the filename and whether this invocation created it. Identical retries reuse the existing file. A changed key, a changed baseline or conflicting bytes require investigation. Never replace a published window. For corrections or key rotation, rebuild the affected history in a separate directory and volume, reconcile it and switch readers together. Mixing key generations double counts accounts.
4. Copy only the named JSON file to a dedicated restricted volume using a create-only transfer. Preserve its name. Never upload the key, evidence, baseline, hidden files or directory tree. The command makes no warehouse connection. Enforce immutable retention at the destination. The local owner can still edit files.
5. Adapt [monthly.sql](ops/monthly.sql) to the volume and run the statements in order in Databricks SQL. Use one [streaming table](https://docs.databricks.com/aws/en/sql/language-manual/functions/read_files) and refresh it after delivery. Compare expected account-month receipts with ingested rows and investigate missing, duplicate or invalid windows before sharing totals. The review view flags duplicates even when the files have different names. It performs basic shape checks only. Test the stream on synthetic data before enabling any recurring transfer.

The account is an HMAC-SHA256 pseudonym of the organization ID. The projection excludes raw identifiers, SQL, evidence references and free text. Resource quantities, cents and basis points travel as decimal strings to preserve precision. Missing Cloudflare allocations are null. Gross costs drive contribution and target checks even when a credit lowers net spend. The file is a nonbillable forecast. Keep the [local prototype activity stream](../cloud/ops/databricks.sql) in a separate location.

## Containerized worker

Run `mise run platform projects image` with Docker. It builds the Linux x86-64 worker with the released PGArbor CLI from v0.1.0-pre-alpha.5, then runs the PostgreSQL integration suite using the container for every queue consumer. A separate pnpm workspace keeps the web dependencies out of the worker. Repeat this test before changing the engine digest or the file format.

The **Private project worker image** workflow tests changes on pull requests. Manually running it on main publishes the tested image to `ghcr.io/alliecatowo/pgarbor:worker-<full-commit-sha>`. The image contains no configuration for a particular tenant. Use the registry digest from the workflow summary to pin deployments.

For a private environment, use a dedicated internal network with access to the control database and pass only the direct database connection and any fixed team IDs from your secret manager. Run migrations separately before starting workers. For example, with a prepared Docker network and environment variables already set, use the following command.

```sh
docker run --rm --init --platform linux/amd64 \
  --network pgarbor-private --read-only --cap-drop=ALL \
  --security-opt=no-new-privileges --pids-limit=96 --memory=512m --cpus=1 \
  --tmpfs /tmp:rw,noexec,nosuid,nodev,size=32m,mode=1777 \
  -e DATABASE_URL -e PGARBOR_PROJECT_TEAMS \
  "ghcr.io/alliecatowo/pgarbor@${WORKER_DIGEST}"
```

The worker has no inbound port. The limits apply to the entire worker. This configuration still processes trusted templates only. It does not provide tenant isolation for arbitrary SQL.

## Recover private projects

For the single-host stack, [schedule encrypted backups and monitor freshness](STACK.md#schedule-encrypted-project-backups). Run the [separate-host restore check](STACK.md#test-recovery-on-a-separate-host) to verify every ready image against the saved inventory. [Record the result after a backup rotation](STACK.md#when-a-backup-rotates-during-recovery) without pausing the backup schedule. For an authorized customer handoff, [recover one team project](STACK.md#recover-one-team-project) into a separately encrypted file. The `mise run stack backup` receipt supplies the object and digest for the same isolated restore procedure below.

Run `mise run platform projects recovery` with Docker. Platform CI runs this drill against two disposable PostgreSQL 18.7 clusters. It compares all four tables, verifies both ready files, queries each file, and checks that a bad receipt, an unrelated identity and a damaged project all fail. The drill uses rclone's local filesystem backend. It makes no claim about a remote bucket or recovery time.

### Take a snapshot

Use a dedicated operator machine with a trusted checkout. Mise installs pinned PostgreSQL clients, age and rclone. Configure the following outside the repository.

- Set libpq `PGHOST`, `PGPORT`, `PGUSER`, `PGDATABASE` and an absolute `PGPASSFILE` with mode 0600. Give the backup role read access to organization, team, pga_projects and pga_events in public. For remote hosts provide `PGSSLROOTCERT` and use a hostname on the certificate. Remote TCP connections require verify-full.
- Set `PGARBOR_ARCHIVE` to a private rclone location such as `vault:pgarbor/pilot`. Give the writer upload and read-back access. Configure separate provider-enforced retention and deletion protection. The client flag `--immutable` alone cannot enforce retention.
- Generate an age identity on the recovery host, escrow it separately and test recovery of the key. Give the writer only the public `age1…` recipient in `PGARBOR_RECIPIENT`.

Run `mise run platform backup`. On success, save the object name and SHA-256 digest from stdout with the timestamp, source environment, commit and key identifier in a separately protected log. The writer streams a consistent four-table dump through age, stages ciphertext, uploads it and checks a full read-back. Treat organization metadata, events, actor IDs and files as sensitive. A failed upload may leave an object without a receipt.

### Restore into quarantine

Use an isolated, disposable PostgreSQL cluster with no application or worker connections. Point the libpq variables at its maintenance database and use a dedicated role with CREATEDB. Use read-only archive credentials and set `PGARBOR_IDENTITY` to the absolute path of the private key. Keep scratch space on an encrypted volume. Only restore trusted dumps with independently retained receipts. A party with the public recipient can encrypt arbitrary content.

Run `mise run platform restore "$object" "$digest"` from the matching checkout. The command checks the digest and decryptability before creating a randomly named database. It restores in one transaction, then verifies each ready image with the CLI. It prints the database name and verified count on success. The database remains for inspection even if verification fails. Discard the isolated cluster and scratch volume after the drill.

Compare counts, tenant IDs and a known query against independent records. Record elapsed time and snapshot age. Reconcile deletions and outstanding jobs before exporting any file. The snapshot omits the identity service, grants, sessions and job queue. Revalidate ownership separately. Never point the app at quarantine. This procedure does not provide failover, continuous replay or point-in-time recovery.

## Monitor the private pilot

**Teams** shows ready, queued and failed projects and the combined size of retained images for each team you can access. The project API calculates elapsed seconds using the database clock. A request still queued after two minutes displays a warning. The panel refreshes every three seconds while work is queued in the foreground. Team members never need access to Grafana.

Run `mise run platform projects monitor` with Docker Compose to test the full operator path. This creates disposable services and a restricted database login. It checks every Grafana panel against Prometheus, drains the queue, pairs a late SQL outcome and interrupts the collector. An isolated test receiver rejects the first delivery of each alert with HTTP 503. The drill checks retries, firing and resolution notifications and the payload label set without contacting your webhook. The worker image workflow runs this check with synthetic data.

### Connect the operator dashboard

1. On a trusted private host, apply [002-monitoring.sql](migrations/002-monitoring.sql) after migration 019. Reapply this optional view before updating the collector. It adds an index for recent SQL admissions. Schedule the index build during a quiet period because it blocks event writes. Create a dedicated login with database connect, public schema usage and `GRANT SELECT ON public.pga_health TO observer`. Ensure it inherits no other data access. Keep the view owner separate. This optional view returns one row across all teams.
2. Supply `PGARBOR_METRICS_DSN` for the reader and a dedicated random `GF_SECURITY_ADMIN_PASSWORD` from a secret manager. Use verified TLS for a remote database. Set `PGARBOR_CONTROL_NETWORK` to an existing private Docker network that can reach PostgreSQL. It defaults to `pgarbor-private`. Only trusted operator services may share that network. The collector serves unauthenticated metrics on port 9464 inside its networks.
3. Run `mise run platform monitor`. Open [Project operations](http://127.0.0.1:3001/d/pgarbor-projects) and sign in as admin. Only Grafana publishes a host port, bound to IPv4 loopback. Stop with Ctrl+C. Treat Docker access and Compose output as privileged. Credentials are in the container environment.
4. The [collector](ops/collector.yaml) reads the aggregate view every ten seconds. [Prometheus](ops/prometheus.yml) scrapes every five seconds, retaining nineteen gauges with fixed labels. Snapshot storage measures file payloads only. The query scans projects, checks the latest owner revision per current organization and aggregates the last 15 minutes of SQL admissions. Measure its cost before increasing pilot limits.

| Alert | Operator response |
| --- | --- |
| ProjectMetricsStale | Check scrape status, database connectivity, reader grants and clock synchronization. An absent sample or one over 45 seconds old must persist for 30 seconds. Treat other values as unknown until fresh data arrives. |
| OrganizationOwnerPauseExtended | After 24 hours, check with the owner whether the incident is ongoing. Pauses require manual release. An operator window blocks owner changes. |
| ProjectQueueStalled | Check worker availability, queue attempts and disk space when the oldest queued project exceeds two minutes. Confirm recovery from the ready count and project events before retrying. |
| ProjectProvisioningFailed | Review the last 15 minutes of worker logs and grant changes. Access revocation can intentionally fail queued work. Never bypass authorization to clear an alert. |
| ServerSqlRunnerUnavailable | Critical at two unusable responses in 15 minutes. Check the runner process, Unix socket, transport deadlines and image compatibility. Pause new requests if service is unreliable. |
| ServerSqlRunnerBusy | Warning at five busy responses in 15 minutes. Look for competing requests, stagger retries and check the single active job before expanding capacity. |
| ServerSqlRunsStopped | Warning at three stopped executions in 15 minutes. Check container startup, engine deadlines, output size and resource pressure. |
| ServerSqlOutcomeMissing | Check runner availability, recent deployments, access revocations during execution and final event writes. Use the [ledger](#organization-ledger) to reconcile the affected month. Never infer success from the alert clearing. |

The export-only total (`pgarbor_paused_orgs`) counts each current organization once. `pgarbor_owner_pauses` and `pgarbor_operator_pauses` can overlap. Stack-wide restrictions are separate. The 24-hour warning uses `pgarbor_owner_pauses_over_day` and requires a sample less than 45 seconds old. A stale sample can clear the warning while restrictions remain.

To identify affected organizations, run this query privately as the control database owner. Keep IDs out of alert payloads and shared logs. Verify each result with the [organization status command](#organization-export-windows) before coordinating recovery.

```sql
SELECT o.id, p.at
FROM public.organization o
CROSS JOIN LATERAL (
  SELECT paused, at FROM public.pga_owner_pauses
  WHERE organization=o.id ORDER BY revision DESC LIMIT 1
) p
WHERE p.paused AND p.at <= now() - interval '24 hours'
ORDER BY p.at;
```

The SQL panels count runs by admission time across the fleet. The three new runner alerts require samples less than 45 seconds from the Prometheus clock. A quiet window or a stale collector can clear an alert. Confirm recovery with an authorized test on a disposable project. Revisit the pilot thresholds as traffic grows.

The failure total includes earlier unclassified events. New failures contribute to one of four gauges. `pgarbor_sql_statement` counts explicit statement errors and triggers no runner alert. `pgarbor_sql_busy` counts admitted requests that encountered an occupied runner. `pgarbor_sql_stopped` counts execution failures reported by the runner. `pgarbor_sql_unavailable` counts communication failures, unexpected responses and unusable output. No raw errors, actor IDs, tenant names or statements are included in the extra gauges. The `pgarbor_sql_disconnects` gauge separately counts paired client disconnects. Compare it with proxy logs and rollout times if multiple teams report dropped requests. Inspect the trend before escalating. The p95 panel uses the nearest ranked elapsed millisecond value across paired runs, including failures. Zero can mean there are no measurements. The missing outcome gauge counts admissions older than two minutes within the same 15-minute window. An older incident ages out even if the ledger still lacks a measurement. Stale data can also clear this alert.

### Report server errors to Sentry

Use a dedicated operator project for each deployment. Supply its **public DSN** in the server runtime environment as `PGARBOR_SENTRY_DSN`. The [Next.js server hook](instrumentation.ts) runs in production builds and skips Vercel previews and development. Supported DSNs use HTTPS, a 32-character lowercase hex public key, an organization host such as `o123.ingest.us.sentry.io`, `o123.ingest.de.sentry.io` or `o123.ingest.sentry.io`, and a numeric project ID. Omit the variable to disable delivery. Restart or redeploy after changes.

1. From the operator host with that variable set, run `mise run platform sentry-test`. This sends **one real error event** labeled `PGArbor operator delivery test`. Coordinate with on-call before testing. Look up the returned event ID in Sentry to confirm ingestion and drill the notification route.
2. Group issues by `surface` and `operation`. For an `api/teams` route failure, check the deployment timeline, project queue, SQL outcomes and database connectivity around the event time. Correlate with [private stack events](STACK.md#read-private-runtime-logs). The hook leaves Next.js and hosting logs unchanged. Keep raw request data out of shared incident reports.
3. Run `mise run platform check` to verify the compiled hook and delivery command with mocked transport. This check uses synthetic credentials and never needs a Sentry account.

The [reporter](lib/sentry.ts) uses Sentry's SDK for [event envelopes](https://develop.sentry.dev/sdk/foundations/envelopes/) and transport backoff. Only a fixed area, operation, grouping fields, event ID and timestamps accompany the generic message. It omits exception text, stack, route parameters, request headers, identity and SQL. It covers errors surfaced by Next.js through `onRequestError`. Handled API responses, background worker failures and browser errors are outside this hook.

Each server instance attempts one event per group per minute, with two in flight at most and a 1.2-second HTTP timeout. Delivery can add latency to a failing request. Drops trigger a generic local warning at most once per minute. Counts are sampled and limits reset on cold starts. Use fleet metrics for rates and set an ingestion budget in the provider.

### Send fleet metrics to Datadog

Enable this only for an operator-owned [Datadog US1 OTLP metrics intake](https://docs.datadoghq.com/opentelemetry/setup/otlp_ingest/metrics/). The [relay](ops/datadog.yaml) scrapes the collector every ten seconds. It exports the nineteen fleet gauges over HTTPS with only the service name and fleet alias as resource attributes. A fleet spans **all teams**. Never connect a customer's account here. Check ingestion costs before enabling delivery.

Keep the dashboard settings above. Store a dedicated API key as 32 lowercase hexadecimal characters without a trailing newline (use `printf %s`) in a regular file outside the checkout. Grant the collector user (UID 10001) read access and restrict access to its parent directory. Choose a unique opaque alias starting with a letter and containing up to 32 lowercase letters, digits or hyphens. Keep customer and project names out of it.

```sh
export PGARBOR_DD_SITE=datadoghq.com
export PGARBOR_DD_API_KEY_FILE=/etc/pgarbor/private/datadog-key
export PGARBOR_FLEET=pilot-west
mise run platform monitor
```

Allow the [separate relay](ops/datadog.yml) outbound HTTPS to `otlp.datadoghq.com`. It has no control network or database login. Compare `pgarbor_ready` with Grafana and check the age of `pgarbor_observed_seconds` before trusting a sample. Set a missing-data alert in Datadog. Local monitoring continues during delivery failures. One sender retries transient errors for up to 30 seconds with a 12-batch memory queue. Permanent rejection, extended outages, queue overflow and restarts can lose samples.

Stop the stack before rotation or removal. With the settings still exported, run `docker compose -p pgarbor-monitor -f console/ops/compose.yml -f console/ops/datadog.yml rm -f datadog` from the repository root. Revoke the old key. Replace the file or unset all three variables to disable delivery, then restart monitoring.

Run `mise run platform projects monitor` to exercise gzip payloads, label filtering, retries and recovery against a disposable private intake. Verify real delivery separately with your operator account.

### Route operator alerts

By default Prometheus sends [rules](ops/alerts.yml) to a local Alertmanager with no outbound receiver. Only use a trusted operator endpoint that accepts [Alertmanager webhook payloads](https://prometheus.io/docs/alerting/latest/configuration/#webhook_config). Fleet signals span organizations. Keep them out of tenant destinations.

1. Store a single HTTPS webhook URL in a dedicated file outside the checkout. Have the secret manager grant read access to the mise operator and the Alertmanager container user (UID 65534) and restrict access to the parent directory. Pass the absolute **file path** as `PGARBOR_ALERT_WEBHOOK_FILE`. Keep URLs out of shell history. Compose mounts the file only into Alertmanager.
2. With the dashboard settings above, run `mise run platform monitor`. The [notification override](ops/notify.yml) adds a delivery network to Alertmanager. Restrict egress to the intended destination on the host. The [route](ops/webhook.yml) groups by alert name, waits five seconds before initial delivery and repeats active alerts every four hours. Redirects are disabled.
3. Test in a staging stack with the intended on-call operator. Stop the collector for two minutes, check for a firing ProjectMetricsStale notification, restart it and confirm the resolved notice. Record acknowledgment and escalation separately. Check Alertmanager logs for receiver errors. Treat logs as sensitive.
4. Stop the stack before rotating or revoking a URL. Remove the stopped Alertmanager container with `docker compose -p pgarbor-monitor -f console/ops/compose.yml rm -f alertmanager` from the repository root before restarting so the mount follows the new file. Unset `PGARBOR_ALERT_WEBHOOK_FILE` and restart for local-only operation. Verify delivery again after changes.

The named volume retains Alertmanager state across container replacements. This single-host setup still needs independent monitoring for host loss, notification failures and storage exhaustion. Test retention, receiver availability and escalation before relying on it for production.

### Multi-repository review links

For a coordinated API and UI change, open **Teams → PR reviews**. Choose a ready blank or orchard snapshot. Paste up to five PRs separated by spaces, commas or new lines. For example, paste `https://github.com/studio/api/pull/42/files` and `studio/ui#88`. Check each selected repository and number before creating the review. The browser sends only normalized references for the PRs. The server checks the team policy and resolves the current heads on GitHub.

Choose **Copy link** to share the URL with another team member with export access. **Copy Markdown** adds links to every PR and pinned commit, the UTC expiration and any SQL verification status. It leaves out SQL text and snapshot contents. Use a private channel approved for all of the linked repositories. Nothing posts automatically. Both of you must belong to the team and be an owner or admin of its active organization. Open the link in a fresh tab to see the exact commits and expiry. **Open private branch** replaces that tab's workspace with a local fork. Run SQL there, compare with main and save your work before closing. Repository code and migrations never run automatically.

To propose a change, expand **Attach migration SQL** before creating the link. Select a UTF-8 .sql file up to 32 KiB. The script is supplied by the review creator and may differ from the pinned commits. Exclude credentials and customer data. The list shows the byte count, verification status and, for matched files, the source and checksum. Authorized reviewers receive the script when they open the snapshot after revision checks. Inspect the text before selecting **Preview SQL**. Opening the link runs no attached SQL.

The control database stores the text in the temporary review row. Retiring the link removes the row. Expiry blocks access until cleanup removes it. The project recovery archive excludes review rows. Infrastructure backups may retain earlier copies. The provisioning worker has no read grant on the SQL column.

After [database setup](#prepare-the-control-database), enable projects for the team and supply PGARBOR_REVIEW_REPOS on the server. Replace the example IDs with your organization, team and GitHub numeric identities. Use lowercase public repository names, one rule per team and repository.

```json
[
  {"organization":"org_id","team":"team_id","repository":"studio/api","repository_id":"123","repository_owner_id":"789"},
  {"organization":"org_id","team":"team_id","repository":"studio/ui","repository_id":"456","repository_owner_id":"789"}
]
```

- Each team can have five active links with up to five same-repository PRs per link. Forks are excluded. The server calls [GitHub's pull request API](https://docs.github.com/en/rest/pulls/pulls#get-a-pull-request) without credentials on creation and on each open. Unavailable or rate-limited lookups block the export. Retry later.
- On open, a changed head or closed PR retires the link. Removing a repository rule or revoking the creator's export access blocks reopening. **Retire** explicitly deletes a link. Already downloaded files and running tabs stay local.
- Links expire after 24 hours. Expired rows are pruned on the team's next creation. Recovery excludes all links. Creation and retirement appear in project activity. Opening counts as a snapshot export.
- Run `mise run platform projects browser` from the repository root for an isolated browser drill with local test identities, simulated GitHub responses, PostgreSQL, the worker and the WASM engine.

### Verify an uploaded migration

Deploy all web instances together before enabling this option. Older servers ignore the source selection and path policy. The existing JSON pins store the matched path and SHA-256 digest, so no database migration is needed.

Add `migration_paths` to a team’s repository rule in `PGARBOR_REVIEW_REPOS`. Use up to 20 unique relative paths ending in `.sql`, each up to 240 characters. Each segment accepts ASCII letters, digits, underscores, hyphens and dots except for a leading dot. Invalid rules disable the team’s review configuration.

```json
[{"organization":"org_id","team":"team_id","repository":"studio/api","repository_id":"123","repository_owner_id":"789","installation_id":"51","migration_paths":["db/season.sql"]}]
```

For public access omit `installation_id`. For an installation, grant **Contents read** in addition to **Pull requests read**. Only a selected file comparison requests a separate repository-scoped Contents token. The server reads raw bytes from the [GitHub Contents API](https://docs.github.com/en/rest/repos/contents#get-repository-content) at the pinned commit. GitHub can follow in-repository symlinks. Only enable this for trusted repositories and teams authorized to read their contents.

Enter `studio/api#42`, attach the exact UTF-8 file without a byte order mark and choose `studio/api#42:db/season.sql` under **Verify SQL against**. Creation checks the bytes and rechecks the selected PR head. Upload-only reviews remain available. The match records what GitHub served at creation. It is unsigned and makes no claim about safety or which files changed. Removing a path blocks reopening corresponding matched links. Retire them before restoring the path if they should stay inaccessible.

### GitHub App and review cleanup

Use this option for private repositories or automatic retirement on PR changes. The team grant controls who can see repository names, PR numbers and revisions. Reviewers use the installation's access, so grant an installation only to a PGArbor team authorized to see those details. Operators still configure each binding manually.

1. Verify [database setup](#prepare-the-control-database) including reviews and delivery receipts. Keep both tables outside the snapshot recovery set.
2. Register a dedicated GitHub App with read-only pull request access and subscribe to pull request events. Use the private console's HTTPS origin with path `/api/github/reviews`. Configure a unique random webhook secret of at least 32 characters. Install on selected repositories only.
3. Set server-only `PGARBOR_REVIEW_APP_ID` (numeric), `PGARBOR_REVIEW_PRIVATE_KEY` (multiline PEM) and `PGARBOR_REVIEW_WEBHOOK_SECRET` through the deployment secret manager. Keep these separate from user OAuth settings. Never pass them to project workers or browser builds.
4. Add the installation ID to each relevant entry in `PGARBOR_REVIEW_REPOS`. Use this shape, replacing all IDs.

```json
[{"organization":"org_id","team":"team_id","repository":"studio/api","repository_id":"123","repository_owner_id":"789","installation_id":"51"}]
```

The **GitHub App** badge identifies a configured rule. Octokit requests a [short-lived installation token](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-an-installation-access-token-for-a-github-app) restricted to one repository and read access to PRs. Removing or changing the binding blocks old links. Rules without installation IDs use the public API on creation, opening and optional reconciliation.

The handler [verifies the signature](https://docs.github.com/en/webhooks/using-webhooks/validating-webhook-deliveries) over the original payload (1 MiB limit). For matching synchronize and closed events, it checks GitHub again before retiring old revisions. A late event leaves a review of the current open head intact. Receipt, retirement and audit share one database statement. After a 503, redeliver the event from GitHub. The check on open stays in force even when deliveries fail.

For periodic deletion, set `PGARBOR_REVIEW_CLEANUP=true` on all workers for the installation. Every 15 minutes the worker removes expired reviews for its enabled teams and prunes installation-wide delivery receipts older than seven days. Expiry is enforced on access even if the scheduler is down.

### Recover missed GitHub events

The private operator can check all active reviews for one enabled team in a [bound tenant](#identity-setup-for-a-private-deployment). Use the web service's trusted environment with `PGARBOR_TENANTS` from the secret manager. The hostname must exactly match a configured host, including any port. Replace both example arguments. Never give installation credentials to a project worker.

```sh
mise run platform reconcile-reviews console.example.org TEAM_ID
mise run platform reconcile-reviews console.example.org TEAM_ID --apply
```

The first command is read-only. The second takes a fresh inventory, asks GitHub about each distinct PR once and retires a review if any pinned head changed or closed. Every pin must still match the team policy and have a conclusive GitHub response. The check requests no file contents and reads neither snapshot bytes nor attached SQL. Owner and operator organization pauses and a tenant setting of `PGARBOR_EXPORT_ONLY=1` block the operation. Suspend scheduled checks during a stack-wide maintenance freeze.

Only counts appear in the report. For example, two reviews share two PRs and one link now points at an older commit.

```json
{"apply":true,"reviews":2,"pulls":2,"stale":1,"unresolved":0,"retired":1}
```

A nonzero exit signals unresolved links, unapplied changes, a concurrent retirement or a failed check. Retry after checking app access, rate limits, repository bindings and organization status. A retry can safely overlap a webhook. Each deletion writes one **Review out of date** event in the same transaction. Already opened tabs and downloaded snapshots remain local.

For recurring checks, install dependencies once on a trusted host and run the following from the repository root with a private scheduler. Start with hourly checks per team, stagger jobs and skip overlapping runs. Allow for up to 25 PR lookups and one installation token request per private lookup. Route nonzero exits to the operator. Keep the expiry worker enabled independently.

```sh
mise exec -- node console/scripts/reconcile-reviews.mjs console.example.org TEAM_ID --apply
```

To verify a deployment, create a link for an approved test PR, update the head and check for a successful delivery and a review-stale activity entry before opening the link. Create a fresh link, redeliver the earlier event, then check the new link still opens. Never run untrusted PR code with installation credentials.
