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
  "PGARBOR_OIDC_CLIENT_SECRET": "replace-with-client-secret"
}
```

4. Run `mise run stack` from the repository root. Keep the terminal open. Visit your HTTPS origin, choose **Teams**, sign in, create an organization and copy its **Organization ID**.
5. From a second terminal in the checkout, run `mise run stack capacity ORG_ID 1` with that ID. Choose **Refresh capacity → Enable projects → New project**. Once the worker finishes, choose **Open in SQL**. Capacity is per organization and starts at zero. Only grant slots to organizations you recognize.

## Operate the pilot

- Ctrl+C stops the console, worker and database. Run the same command to restart. Updates apply migrations during startup. Take and verify a backup before updating.
- The account owns all three processes. Separate web, worker and migration database roles limit SQL permissions. The OS account and its filesystem are one trust boundary. Keep untrusted code and users off this host.
- Protect the whole state directory, including generated `keys.json`, the issuer configuration and `postgres/`. Keep encrypted offline copies while stopped. Never copy a live PostgreSQL data directory as a backup. Replacing the issuer or origin in place fails the tenant binding check.
- To override defaults, export `PGARBOR_STACK_HOME` (absolute private directory), `PGARBOR_STACK_PORT` (3019) or `PGARBOR_STACK_DB_PORT` (55439) consistently in both terminals. Use distinct ports per stack.
- This pilot runs a single worker and stores team snapshots. It has no high availability, built-in scheduling, live billing or hosted SQL endpoints. For dedicated infrastructure and optional GitHub integrations see the [operator guide](README.md#team-project-pilot).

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

## Check team coverage

In **Teams → Database projects**, owners and admins who belong to the team can expand the backup summary. Choose **Refresh projects** after an operator check. Times use UTC. Only ready projects count toward coverage.

| Console status | What it means |
| --- | --- |
| Backup coverage unavailable | The stack has no usable report for this origin and issuer. Run a new backup after upgrading from an older release. |
| Backup verified | All ready projects were in the archive and its most recent recorded checksum check passed within the policy window. |
| Partial backup | Some ready projects were missing from the archive. Expand the summary to identify them and run another backup. |
| Backup overdue | The archive has aged beyond the limit set when it was written. |
| Backup check failed | A subsequent receipt or storage check failed. Investigate with the operator before relying on the copy. |

The report and the encrypted dump use the same PostgreSQL snapshot. A build completed later stays outside the archive until the next backup. The console matches the team, project ID and build generation. Queued and failed jobs have no ready image to recover.

The Next.js server reads local `coverage.json` and a per-archive check result from the private state directory. Protect these files with the receipts. Each team receives only the matching project IDs, timestamps and status. The console does not contact storage. Schedule `backup-status` to detect changes after upload. A green checksum alone cannot establish that decryption and restore will succeed.
