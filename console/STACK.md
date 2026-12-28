# Run a private team workspace

Use a dedicated non-root account on a trusted Mac or Linux host. One foreground command builds the Next.js console, initializes persistent PostgreSQL 18.7, applies migrations, checks the tenant binding and starts Graphile Worker. Each stack serves one identity issuer and can contain many organizations and teams. Give another issuer a separate host or OS account and separate storage.

## Try the whole flow without credentials

From the repository root with mise, Docker, Chrome and OpenSSL installed, run `mise run stack check`. This uses a disposable Keycloak realm and a temporary HTTPS proxy. It creates a real organization and project through Chrome, restarts the stack, and verifies the downloaded snapshot with the CLI. It discards the test database. It never uses the operator's identity file.

## Connect your organization

1. Set up an HTTPS reverse proxy on the same host. Forward only your chosen hostname to `127.0.0.1:3019`. Preserve the original Host including any nonstandard port, overwrite forwarded headers, set `X-Forwarded-Proto` to `https` and reject unknown hosts. Keep both backend ports private.
2. [Register a confidential OIDC client](README.md#workplace-sign-in-with-openid-connect). Restrict access to your pilot group at the identity provider. For the example below the only callback is `https://console.example.org/api/auth/callback/workforce`.
3. Create the settings file outside the checkout as the account that runs the stack.

```sh
umask 077
mkdir -m 700 "$HOME/.pgarbor-private"
touch "$HOME/.pgarbor-private/identity.json"
${EDITOR:-vi} "$HOME/.pgarbor-private/identity.json"
```

Replace all four example values. Use the canonical origin without a trailing slash and the exact issuer from provider discovery.

```json
{
  "BETTER_AUTH_URL": "https://console.example.org",
  "PGARBOR_OIDC_ISSUER": "https://login.example.org/realms/studio",
  "PGARBOR_OIDC_CLIENT_ID": "pgarbor-console",
  "PGARBOR_ORGANIZATION_CREATORS": "lee@example.org",
  "PGARBOR_OIDC_CLIENT_SECRET": "replace-with-client-secret"
}
```

4. Replace `lee@example.org` with your verified email for [invitation-only registration](README.md#invitation-only-registration). Run `mise run stack` from the repository root. Keep the terminal open. Visit your HTTPS origin, choose **Teams**, sign in, create an organization and copy its **Organization ID**.
5. From a second terminal in the checkout, run `mise run stack capacity ORG_ID 1` with that ID. Choose **Refresh capacity → Enable projects → New project**. Once the worker finishes, choose **Open in SQL**. Capacity is per organization and starts at zero. Only grant slots to organizations you recognize.

## Operate the pilot

- Ctrl+C stops the console, worker and database. Run the same command to restart. Updates apply migrations during startup. Take and verify a backup before updating.
- The account owns all three processes. Separate web, worker and migration database roles limit SQL permissions. The OS account and its filesystem are one trust boundary. Keep untrusted code and users off this host.
- Protect the whole state directory, including generated `keys.json`, the issuer configuration and `postgres/`. Keep encrypted offline copies while stopped. Never copy a live PostgreSQL data directory as a backup. Replacing the issuer or origin in place fails the tenant binding check.
- To override defaults, export `PGARBOR_STACK_HOME` (absolute private directory), `PGARBOR_STACK_PORT` (3019) or `PGARBOR_STACK_DB_PORT` (55439) consistently in both terminals. Use distinct ports per stack.
- This pilot runs a single worker and stores team snapshots. It has no high availability, built-in scheduling, live billing or hosted SQL endpoints. For dedicated infrastructure and optional GitHub integrations see the [operator guide](README.md#team-project-pilot).

### Read private runtime logs

The supervisor writes one JSON object per service event to stderr. Readiness and operator commands still print human-readable results. This event means the web process wrote to stderr. It does not establish that a request failed.

```json
{"time":"2026-12-25T12:00:00.000Z","component":"web","event":"diagnostic"}
```

| Event | Operator response |
| --- | --- |
| `started` | Wait for the supervisor's listening message before sending traffic. |
| `startup_output` | A process wrote to stderr before readiness. PostgreSQL normally does this. If startup fails, check the reported stage and process status. |
| `diagnostic` | Compare the component and timestamp with [fleet monitoring](README.md#monitor-the-private-pilot) and Sentry. The supervisor emits at most one notice per component per minute. Routine output can also trigger a notice. |
| `process_error` or `stream_error` | Check executable permissions and host resources. |
| `unexpected_exit` | Check the exit code and signal. The supervisor stops the remaining services. Confirm database and backup health before restarting. |
| `stopped` | The process exited during shutdown. Check the signal if shutdown took longer than expected. |

The supervisor discards raw stdout and stderr from the database, worker, runner and web processes. It keeps no raw fallback file. Use team activity and provider alerts for investigation. Reproduce problems with synthetic data before collecting detailed traces. Check reverse proxy, identity provider, build, standalone process, custom database logging and hosting logs separately. Restrict log access, set a retention period and verify deletion at the destination.

### Optional server error reporting

Set `PGARBOR_SENTRY_DSN` on the stack host before startup to enable [Sentry reporting and the delivery drill](README.md#report-server-errors-to-sentry). The supervisor passes it to the Next.js server only. Use a dedicated operator project for each stack. Leave the variable unset for local development.

## Pause one organization

Owners can independently [pause all teams](../site/content/docs/team-sql.md#pause-an-organization-during-an-incident) from the console. Each command reports the resulting organization mode and names the controls keeping it in export-only mode. The `active` command clears only the operator window. If the result says `export-only (owner)`, an owner must resume in **Teams → Project access** once the incident is resolved.

Keep the stack running. Copy the organization ID from **Teams**, verify the target and use a second terminal with the same stack settings. Replace `ORG_ID` with that identifier.

```sh
mise run stack organization ORG_ID status
mise run stack organization ORG_ID export-only
mise run stack organization ORG_ID status
```

Choose **Refresh projects** to see the organization banner. Test a download with a team owner or admin. Other organizations continue working. To reopen access, run `mise run stack organization ORG_ID active` and check status again.

The change applies to all teams in the selected organization, including fixed grants. It stops new builds, copies, retries, capacity changes, slot changes, server SQL, review access and GitHub fixture downloads. Previously accepted jobs and queries can finish. Review expiry and webhook cleanup continue. Sign-in, directory management, activity, usage and authorized project exports remain available.

The control database stores this decision across restarts. Stack-wide mode takes precedence and blocks these operator commands. Resuming the stack preserves each organization's decision. Both modes require manual release. Neither is connected to billing.

## Pause project operations

For an export window or maintenance affecting **every organization on this private stack**, stop the foreground stack with Ctrl+C. Wait for shutdown, then run `mise run stack export-only` with the same host settings. Use an existing initialized stack. Keep the identity provider, proxy and console available.

1. Confirm the startup message **Export-only mode** and the banner in **Teams → Database projects**. The stack skips the worker and the optional Docker SQL runner. The API refuses builds, copies, retries and slot changes. Already queued jobs wait for resume.
2. Have an owner or admin who belongs to the team download a ready file and run `pgarbor --json verify FILE.pga`. The normal grant checks and export log remain active. Sign-in, membership management, migrations, activity and backups still use the control database.
3. Ordinary restarts preserve the pause via the private `export-only` marker alongside `keys.json`. Preserve it in stopped-host copies. Project archives alone do not contain this state.
4. When ready to process queued jobs, stop the stack and run `mise run stack resume`. This clears the marker after the database binding check. Include your usual compute setting if you need server SQL. Verify a new project finishes.

This operational pause cannot stop separately managed workers or lock a database for forensic recovery.

## Schedule encrypted project backups

The operator can archive a running stack without stopping the worker. Each archive contains organizations, teams, projects and events. A restore goes into quarantine. Keep separate recovery plans for identity, access grants, queued work and the rest of the host.

1. On a separate recovery host, run `mise exec age@1.4.0 -- age-keygen -o recovery.key`. Escrow that key offline. Copy only the public recipient to the writer.
2. Configure an rclone remote for this stack using `mise exec rclone@1.76.1 -- rclone config`. Use the stack account's default config or set an absolute `RCLONE_CONFIG`. Give the writer upload and read-back access, with retention and deletion protection enforced by storage. Use a dedicated prefix per stack. An absolute local directory also works for a drill.
3. Save the following as `archive.json` beside `identity.json` with mode 0600. Replace the example location and public recipient. The freshness limit accepts whole hours from 1 through 168.

```json
{
  "archive": "vault:pgarbor/studio",
  "recipient": "age1replacewithyourpublicrecipient",
  "maxAgeHours": 8
}
```

4. Run `mise run stack backup` followed by `mise run stack backup-status`. Both print one JSON receipt on success. Preserve the receipt in an independently protected log along with the deployed revision. The local history lives in `pgarbor-*.dump.age.json` beside `latest-backup.json`. Protect these files as tenant metadata.
5. Schedule both commands under the stack account. For example, add these lines with `crontab -e`, adjusting both paths and any stack environment overrides. Forward errors to your alerting system. The example suppresses successful receipt output to keep it out of cron mail. Arrange separate collection of the receipt files.

```cron
17 */6 * * * cd /srv/pgarbor && /usr/local/bin/mise run stack backup >/dev/null
47 * * * * cd /srv/pgarbor && /usr/local/bin/mise run stack backup-status >/dev/null
```

The backup command checks the database binding, serializes writers and creates a temporary read-only login for the four tables. The password expires after five minutes. Normal completion and handled failures remove the role and passfile. After an abrupt host failure check for abandoned `pga_backup_*` roles and passfiles. A failed upload can leave an object without a receipt.

The status command checks the current identity, destination, recipient and age since the dump began. It reads the entire encrypted object back and compares SHA-256, so budget for storage reads and egress. An unavailable or stale backup exits nonzero. A successful read-back cannot prove the recovery key works. Run the [isolated restore procedure](README.md#recover-private-projects) regularly with the independently retained `object` and `digest`. The stack check exercises this procedure on disposable storage and compares the restored project with the browser download byte for byte.

### Test recovery on a separate host

Use a newly generated stack receipt from an independently protected log. The receipt includes an aggregate fingerprint of ready files captured in the same transaction snapshot as the dump. Older receipts still work with manual quarantine. An empty snapshot cannot demonstrate file recovery.

Run this on an isolated recovery machine with an encrypted scratch volume. Use a trusted matching checkout and a non-root account. Supply absolute paths to a private receipt and an age identity owned by that account with mode 0600. Keep the decryption key off the writer. Set the same archive name as the writer, with a separate read-only rclone configuration. For example, from the repository root run

```sh
export PGARBOR_ARCHIVE=vault:pgarbor/studio
export RCLONE_CONFIG="$HOME/private/rclone.conf"
export PGARBOR_IDENTITY="$HOME/private/restore-key"
mise run platform restore-check "$HOME/private/latest-backup.json"
```

The command initializes a temporary PostgreSQL 18.7 cluster on a private Unix socket. It ignores ambient database settings, checks the downloaded ciphertext, decrypts into quarantine and runs the native verifier over each ready file. It compares the recovered inventory to the original receipt. In version 2 the SHA-256 digest covers each ready project’s ID, team, generation, byte count, file digest and owning organization in project ID order. A missing team or organization stops the backup or drill. It stops and removes the scratch cluster before printing JSON. If startup or shutdown fails, inspect the recovery machine for a remaining cluster before retiring the scratch volume.

When upgrading, update the recovery host first, then the writer and console. Run a new backup and drill. Check for `images.version` equal to 2 on the receipt and `inventorySha256` equal to `images.sha256` on the successful result. The writer requires that match before accepting a v2 result. No organization IDs appear in either digest report. Protect the writer’s local `coverage.json`, which lists each ready project and its organization and team.

Unversioned image inventories still support recovery and their original file and team checks. They cannot establish organization ownership at backup time. Coverage files without organization IDs leave the console’s recovery controls unavailable until a fresh backup. Preserve the original receipts unchanged for historical restores.

Retain the object and digest with the execution date, project count, recovered bytes, `snapshotAgeMs` and `elapsedMs`. The first duration measures time since the snapshot when the check began. The second includes cluster startup, remote reads, verification and teardown. Neither measures full service cutover or establishes an SLA. A separate exercise must recover access control, reconcile jobs and verify application traffic. Keep the receipt itself private.

### Measure monthly recovery drills

On the isolated recovery host, use the same trusted receipt, archive, identity and read-only configuration as above. Create a dedicated private directory once per recovery boundary and fixture. Keep it outside the scratch cluster. Use absolute paths.

```sh
umask 077
mkdir -m 700 "$HOME/private/drills"
```

Schedule the following command in place of `restore-check` to keep a local history. Use a new result path for each run and require a successful exit before transferring the proof to the stack operator. The result is compatible with [record-restore](#record-a-successful-restore).

```sh
umask 077
result=$(mktemp "$HOME/private/drill-result.XXXXXXXX")
mise run platform restore-drill "$HOME/private/latest-backup.json" "$HOME/private/drills" > "$result"
```

The command writes a start record before checking the receipt. It writes a separate outcome after the check. A failed run records the step without raw diagnostics. A start without a result means the drill is in progress, was interrupted or could not save its result. Inspect the recovery host for a remaining cluster before retrying. Keep scheduler logs separately to identify missed runs and failures before the history writer started. The existing `restore-check` and single-project deliveries do not enter this history.

Review a UTC month by start date, even when a drill finishes in the following month. Run the report after active checks finish. It reads local evidence only and needs no recovery credentials.

```sh
mise run platform restore-report "$HOME/private/drills" 2026-11
```

| Field | How to use it |
| --- | --- |
| `periodEnded`, `attempts`, `failed`, `unfinished` | Compare attempts with the scheduler log. Review `failuresByStep` before interpreting percentiles. Current months are provisional. |
| `distinctArchives`, `mostProjects`, `largestBytes` | Repeated tests of one archive count as separate drills. Compare the largest restored project count and total file bytes against the intended fixture size. |
| `restore` | Elapsed time for successful drills, including download, restore, verification and teardown. The pilot target is 30 minutes. |
| `snapshotAge` | Age of the archive when a successful drill began. The pilot freshness target is five minutes. Deliberately restoring an older backup will exceed it. |

Both distributions give the nearest-rank 95th percentile and worst value in milliseconds, plus the number strictly above target. With no successes both times are null. Exit 2 prints the report and flags any failed or unfinished attempt, no successes or a missed target. Exit 1 means no valid report. Check file permissions, unexpected files, missing starts and mixed recovery boundaries. Keep a separate directory after changing the origin, issuer, recipient or archive. Successful records contain a fingerprint of that boundary and the ciphertext digest. The summary omits both.

Archive the private evidence independently. Local records alone cannot establish completeness or tamper resistance. The sample measures file recovery. Actual data loss and time to restore application traffic require a separate cutover exercise.

### Recover one team project

A team administrator can save a recovery request from the backup summary in **Teams**. This JSON file contains identifiers and a snapshot time. Anyone can edit it. It carries no authority to release data.

1. Independently confirm the requester's current team membership and export permission, organization, project ID, approved version and retention rules. Reconcile any deletion or offboarding since the archive. Stop if approval is missing or uncertain.
2. On the isolated recovery host, use the [same settings and private files as the drill](#test-recovery-on-a-separate-host). Select the independently retained receipt for the exact origin and `started` time. Use a private output directory owned by the operator with mode 0700. Keep the request and receipt at mode 0600.
3. Verify the intended recipient's public age key through an authenticated channel separate from the request. Use a dedicated delivery key. Never send the archive key, storage configuration or full receipt to the customer.

```sh
umask 077
export PGARBOR_EXPORT_RECIPIENT="$(cat "$HOME/private/confirmed-recipient.txt")"
mise run platform recover-project \
  "$HOME/private/receipt.json" "$HOME/private/request.json" \
  "$HOME/private/recovered.pga.age" > "$HOME/private/delivery.json"
```

Use new filenames for each delivery. The command checks the complete archive in a temporary cluster, compares the full inventory and matches the organization, team, project, generation, size and file digest. It encrypts just that image and publishes the ciphertext after the cluster shuts down. An existing output is never replaced. Allow space and network budget for a full restore. Require a successful exit and a fresh delivery report before releasing anything.

Retain the delivery report with the authorization record. It includes private archive details, scope, recipient, completion time, duration and `delivery.encryptedSha256`. Compare that checksum with the delivered ciphertext over a trusted channel. Transfer only the encrypted project to the approved recipient. No email or upload happens automatically. A delivery cannot be recorded as a scheduled restore drill.

The recipient can open the file in a private directory using the matching delivery identity. Start with a new output path.

```sh
umask 077
mise exec age@1.4.0 -- age -d -i "$HOME/private/delivery-key" -o recovered.pga recovered.pga.age
pgarbor --json verify recovered.pga
```

Verify a known query before using the recovered copy. The file includes branches and historical pages. Follow your retention policy for the copy, temporary storage and reports. Recovery leaves live projects, access grants and job queues unchanged.

### Use Cloudflare R2 for the archive

Use a private bucket dedicated to one recovery boundary and [configure rclone for R2](https://developers.cloudflare.com/r2/examples/rclone/). Configure the same remote name on both hosts. Set `type = s3`, `provider = Cloudflare`, the bucket's S3 endpoint and `no_check_bucket = true` for object-scoped credentials. Use separate [bucket-scoped credentials](https://developers.cloudflare.com/r2/api/tokens/) for the writer and recovery host. Configure retention at the provider and test it before relying on the archive.

Run `mise run stack backup` and `mise run stack backup-status` on the writer. Transfer the independent receipt through a trusted channel and run the recovery check above on the other machine. Confirm project counts and bytes against the original inventory. Repeat with disposable fixtures after credential rotation. The automated stack test uses an authenticated loopback S3 server. Live R2 recovery remains a deployment check.

### Test a new archive destination without customer data

Run a synthetic backup before onboarding a tenant or after rotating storage credentials. The writer creates a private PostgreSQL cluster and one PGArbor file with a random marker. It uses the regular dump, encryption, upload and read-back path. No stack, database credentials or customer files are needed. Run as a non-root user with encrypted temporary storage. Use a separate test bucket, an absolute rclone configuration path and the same remote name on both machines.

On the recovery host, create a fresh test identity and send only the public recipient file to the writer. Use a private directory and new filenames for every drill.

```sh
umask 077
mise exec age@1.4.0 -- age-keygen -o "$HOME/private/test-key"
mise exec age@1.4.0 -- age-keygen -y "$HOME/private/test-key" > "$HOME/private/recipient.txt"
```

On the writer, replace the example remote and bucket. Remote destinations require the literal prefix `canary`. For a local test, use the same absolute archive directory on both sides instead of a remote.

```sh
umask 077
export RCLONE_CONFIG="$HOME/private/write.conf"
export PGARBOR_RECIPIENT="$(cat "$HOME/private/recipient.txt")"
mise run platform archive-canary vault:pgarbor-test/canary > "$HOME/private/canary.json"
```

Transfer the successful receipt through a trusted channel. Run the following on the recovery host with read-only storage credentials.

```sh
export RCLONE_CONFIG="$HOME/private/read.conf"
export PGARBOR_ARCHIVE=vault:pgarbor-test/canary
export PGARBOR_IDENTITY="$HOME/private/test-key"
mise run platform restore-check "$HOME/private/canary.json"
```

Require a successful exit, `canaryRowVerified: true` and a matching object and digest. The check decrypts into a new cluster, compares the ownership inventory, verifies the database file and executes a query to match its marker to the original project ID. A canary cannot be recorded as a successful customer restore. Run a separate [project drill](#test-recovery-on-a-separate-host) for actual coverage.

The command leaves the encrypted object in the test bucket. Retire only the exact object named in the receipt according to your retention policy. Check the test prefix for incomplete uploads after failures. Never grant deletion rights to the recovery host.

### Record a successful restore

On the isolated recovery machine, save the JSON output of the drill to a fresh private file. Keep the original report and log for auditing.

```sh
umask 077
mise run platform restore-check "$HOME/private/latest-backup.json" > "$HOME/private/drill-result.json"
```

Transfer only the successful result through an authenticated operator channel. Keep the recovery key and read-only storage credentials on the recovery machine. On the stack host, verify provenance and copy the result to a file owned by the stack operator with mode 0600. Then run

```sh
mise run stack record-restore "$HOME/private/drill-result.json"
mise run stack backup-status
```

The first command records the operator's assertion. It checks archive identity, checksum, timing, project count and byte count against the receipt current when the drill started. The report has no digital signature. Accept it only from a trusted operator. The second command rechecks the latest stored ciphertext. Recording a drill cannot refresh an overdue archive or clear a failed checksum.

#### When a backup rotates during recovery

Keep scheduled backups running. For example, if a drill of archive A starts at 10:02 UTC, B is verified at 10:05 and C at 10:10, the writer can still record A's result at 10:15. Only A receives restore evidence. **Teams** shows C as tested only after a separate successful drill of C. A new drill of A starting at or after 10:05 is ineligible for the active restore deadline. Use the [monthly history](#measure-monthly-recovery-drills) to track deliberate historical restores.

- Synchronize both clocks. Verification time defines the start of each archive's window. Retain the original bytes of all intervening private `pgarbor-*.dump.age.json` receipts until outstanding reports arrive. Each new receipt links to the preceding receipt by object name and SHA-256 within one origin, issuer, archive and recipient. Missing, altered or inaccessible links stop the lookup. An older receipt without a link can still be the endpoint. Run a fresh drill after changing the recovery configuration.
- The latest completion time controls the restore deadline. Delivering an older result again cannot move that deadline backwards. A repeated report can repair missing per-archive evidence. The writer can record results with PostgreSQL stopped.
- If two recorders overlap, retry after the first exits. A crash can leave an empty `record-restore.lock` directory in the private stack home. Confirm that no recorder is running before removing that empty directory with `rmdir`. Replay the trusted report and check `mise run stack backup-health`.

## Check storage before a recovery incident

Run `mise run stack storage-health` as the stack account. Set `PGARBOR_STACK_HOME` to the same private directory used by the stack. The command checks available space at the stack home, PostgreSQL data directory and write-ahead log directory. It works with PostgreSQL stopped and reads no database contents. The [recovery dashboard](#monitor-backups-and-restore-drills) samples the same measurements every ten seconds.

| Reading | Interpretation |
| --- | --- |
| `stack_available_bytes`, `data_available_bytes`, `wal_available_bytes` | Space available to an unprivileged writer at each path. Paths can share a volume. Never sum these readings. |
| Matching `_available_percent` fields | Available blocks as a share of total blocks, rounded down to two decimal places. Thresholds use the original counts. |
| `storage_pressure` | Highest level across known readings. Zero means normal, 1 means low and 2 means critical. |
| `storage_unknown` | Count of paths without a reliable reading. Each unavailable measurement is −1 and appears as unavailable in Grafana. |

The command exits nonzero for any pressure or unknown reading. Keep the three directories private and owned by the stack user. The check rejects symlinks at each of those paths. Check the expected mount is present separately, since an unmounted path can still be a valid directory. Monitor filesystem quotas, inodes, external tablespaces, Docker storage, archive capacity and off-host recovery space independently. Measure your own growth rate and provision headroom for peak writes, maintenance and recovery well before a threshold fires.

## Monitor backups and restore drills

Run `mise run stack backup-health` under the stack account for a local check. It prints six numeric fields and exits nonzero when backup or restore evidence is missing, invalid, failed or overdue. It reads private files, so it works while PostgreSQL is stopped. Continue scheduling `backup` and `backup-status` for the remote work. This check performs no network requests and cannot detect remote changes since the last read-back.

For continuous monitoring, set a dedicated `GF_SECURITY_ADMIN_PASSWORD` through your secret manager. Run `mise run stack monitor` in a separate supervised process with the same `PGARBOR_STACK_HOME`. Open [Recovery](http://127.0.0.1:3002/d/pgarbor-recovery) as admin. Set `PGARBOR_RECOVERY_PORT` to select another loopback port. Use one monitor per stack. This is independent of the [fleet dashboard](README.md#monitor-the-private-pilot) and needs no database network or credentials.

The host checks the private files every ten seconds. A read-only directory containing numeric gauges is the only stack data mounted into the exporter. The monitor runs a separate Prometheus, Grafana and Alertmanager project. External notifications are off by default. For operator delivery configure [the HTTPS webhook file](README.md#route-operator-alerts) before starting this monitor. Include the printed Compose project name when managing its containers. Test notification delivery with a disposable workspace before using it for on-call response.

| Alert | Action |
| --- | --- |
| StackStorageLow | A filesystem has at most 10% or 5 GiB available for 15 seconds. Check growth, verify mounts and schedule expansion. |
| StackStorageCritical | At most 2% or 1 GiB remains. Escalate immediately. Pause new work where possible, verify independent backups and increase capacity. Do not remove PostgreSQL data or WAL files. The alert does not pause writes. |
| StackStorageUnknown | A measurement has been unavailable for 15 seconds. Run `mise run stack storage-health` and check directory ownership, mode, mounts and monitor version. Other locations can still trigger pressure alerts. |
| BackupUnavailable | Run `mise run stack backup-status`. Check archive permissions, receipt binding, disk space and writer schedule. The earlier of the current and recorded `maxAgeHours` limits applies, measured from the start of the dump. |
| RestoreDrillOverdue | Run [a restore drill](#test-recovery-on-a-separate-host) and [record the result](#record-a-successful-restore). The default interval is seven days. Set `maxRestoreAgeHours` in `archive.json` to a whole number from 1 to 2160 to change it. |
| RecoveryMonitorStale | Check the host process, clock, textfile collector and scrape. Treat all displayed measurements as unknown while the source is stale. Monitor the host independently for complete outages. |

Recording a drill now saves `last-tested-backup.json` next to its private per-archive evidence. After upgrading, record a trusted drill for the latest backup to initialize this history. A newer backup preserves the previous drill deadline. Changing origin, issuer, recipient or archive destination requires a fresh drill. A recent drill demonstrates recovery of the tested snapshot only. Check individual files in team coverage.

For an isolated alert and dashboard drill run `mise run stack monitor-check`. It checks real filesystem readings, then simulates disk pressure and failed probes in a disposable process. It uses synthetic backup evidence, temporary containers and no operator destination. Run `mise run stack check` for the full encrypted backup and restore exercise.

## Check team coverage

In **Teams → Database projects**, owners and admins who belong to the team can expand the backup summary. Choose **Refresh projects** after an operator check. Times use UTC. Only ready projects count toward coverage.

| Console status | What it means |
| --- | --- |
| Backup coverage unavailable | The stack has no usable report for this origin and issuer. Run a new backup after upgrading from an older release. |
| Backup verified | All ready projects were in the archive and its most recent recorded checksum check passed within the policy window. |
| Partial backup | Some ready projects were missing from the archive. Expand the summary to identify them and run another backup. |
| Backup overdue | The archive has aged beyond the limit set when it was written. |
| Backup check failed | A subsequent receipt or storage check failed. Investigate with the operator before relying on the copy. |

Expand the summary to see **Restore tested** when an operator recorded a successful drill for this archive and at least one current team file matches. The time covers the entire archive. A failed checksum hides this result. Outside projects still require a new backup. The console exposes neither cross-team counts nor recovery credentials.

The report and the encrypted dump use the same PostgreSQL snapshot. A build completed later stays outside the archive until the next backup. The console matches the team, project ID and build generation. Queued and failed jobs have no ready image to recover.

The Next.js server reads local `coverage.json` and a per-archive check result from the private state directory. Protect these files with the receipts. Each team receives only the matching project IDs, timestamps and status. The console does not contact storage. Schedule `backup-status` to detect changes after upload. A green checksum alone cannot establish that decryption and restore will succeed.

## Run SQL on the private server

For a trusted pilot group using disposable fixtures, enable the optional runner on a dedicated host with Docker and Linux amd64 container support. Restart the stack with the following command.

```sh
PGARBOR_STACK_COMPUTE=docker mise run stack
```

The stack account needs local Docker access. The runner uses the account's default Docker configuration. It pulls the pinned [PGArbor image](scripts/compute.mjs) if absent. Keep the private directory path short enough for a Unix socket. To disable the runner, stop the stack and start it without the variable.

In **Teams**, choose **Run on server** next to a ready orchard project. Try the following two statements together. Then select just the last statement and press Cmd/Ctrl+Enter.

```sql
UPDATE varieties SET stock = 0;
SELECT sum(stock) AS total FROM varieties;
```

The first run returns zero. The second returns 269 because every run starts with the stored project. For edits you want to keep, use **Open in SQL** and save a local copy.

### Stop a server query

Choose **Stop query** or close the editor. The browser cancels its request. When the disconnect reaches Next.js, the route closes its private runner connection. The runner requests removal of just that job’s container and holds its slot until the Docker client exits. This is best effort. The original runtime deadlines still apply. An admitted request counts toward the allowance and a detected client disconnect records a separate outcome. A completion can win the race. Apply [migration 015](README.md#organization-ledger) before starting updated web processes.

Configure your HTTPS proxy to propagate client disconnects upstream. To verify the deployment, run `SELECT pg_sleep(7)` and choose **Stop query** once the container starts. Confirm that the container exits early, the attempt appears in Activity and a subsequent `SELECT 1` succeeds. The automated `mise run stack check` exercises this path through its own HTTPS proxy.

### Team allowance

The [team SQL guide](../site/content/docs/team-sql.md) explains the meter and the rolling window. Reading the allowance requires the same project access as a run. The console checks when the dialog opens, after submissions, at the next scheduled opening and every 30 seconds while visible. A reading reserves no capacity. A concurrent submission may fill the last slot. The hourly limit response includes HTTP 429 and a `Retry-After` delay in seconds. A busy runner also returns 429, but that admitted request consumes a slot.

### Monthly server run limits

Apply [migration 016](migrations/016-team-run-limits.sql) with the web processes drained. Verify the database and replace every web instance before enabling server traffic. Old web processes ignore monthly limits. Reload open consoles. Run `mise run stack check` with a disposable stack to exercise the owner control and race two requests for the final slot.

An organization owner on the team can [set a recurring team cap](../site/content/docs/team-sql.md#set-a-monthly-team-cap) of 0 to 22,320 admissions. Zero pauses new admissions until the setting changes. Null removes the optional limit. A rejected monthly request returns HTTP 429 without consuming capacity. An old revision returns 409. The UTC accounting month uses the start of the admission transaction, matching the event ledger even across a month boundary. A submission that waits for the team lock can therefore belong to the prior month.

Keep `pga_run_limits` and `pga_events` with the control database backups. The most recent revision for each organization and team records the effective limit. Earlier revisions retain the actor and timestamp. Runtime roles cannot modify or delete this history. The project image archive alone cannot restore these controls. Verify limits and reconcile admissions before resuming a recovered control database.

### How a run works

1. The Next.js route checks the session, origin, active organization, team membership, project access and admin or owner role. Each team has 30 admitted attempts per rolling hour. An admitted attempt counts even if the runner is busy or the SQL fails.
2. A separate local process accepts the snapshot and SQL over a Unix socket in the stack directory. The runner allows one active job per stack. It streams inputs over stdin into a new unprivileged container. The container has no host mounts, external network or database credentials. Its writable database directory is a 32 MiB memory filesystem. Docker limits the process to one CPU, 256 MiB memory and 32 processes.
3. The CLI runs the submitted statements on that copy. The engine gets eight seconds, with a separate 15-second Docker client deadline. Input is limited to 16 KiB of SQL. Keep the entire CLI response under 256 KiB, including earlier statements. The console displays up to 100 rows from the last statement. Use SQL limits for large results. The stop control does not extend these deadlines.
4. The route rechecks membership, role and project access before returning the result. **Activity → Server SQL** records requests and outcomes without SQL text or result rows. A missing outcome can indicate interrupted service or revoked access. Runner time and results are outside the current shadow invoice.

This feature uses the same trusted OS account as the control stack. Docker access is privileged and the containers share a kernel. Keep this pilot private to trusted testers. Do not expose it to arbitrary tenants or use it for authoritative data. It provides disposable request-scoped compute. Persistent connections, cancellation guarantees, independent host isolation and billable metering remain open.
