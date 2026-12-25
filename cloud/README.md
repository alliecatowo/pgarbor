# PGArbor private operator tooling

The [customer console](../console/) uses Next.js. This Python service remains separate for local worker and policy exercises.

Source-available under [PolyForm Small Business](LICENSE). No public listener, live checkout, customer credentials or shared tenant storage. Use a trusted operator, an empty directory and disposable fixtures. Build the CLI from a checkout with `exec --command-stdin`.

```sh
mise exec -- cargo build --locked -p pgarbor-cli
export PGARBOR_BIN="$PWD/target/debug/pgarbor"
(cd cloud && uv run --locked python -m unittest discover -v)
python3 cloud/billing.py
# Optional read-only check using an authenticated Stripe CLI in the sandbox
python3 cloud/billing.py --check-sandbox
```

The integration test creates a workspace, forks a real file, isolates an update, verifies an offline export, denies a request under a different project ID, enforces project limits and expires the preview. SQLite records timings and file sizes for successful operations. Expiry denies subsequent use and soft-deletes the branch. Physical bytes and backups are not purged.

The catalog uses PGArbor-only sandbox lookup keys. The pricing check rejects live prices and mismatched amounts, currencies or recurrence. It cannot create subscriptions or accept payments.

This is a local operator library. Its caller is trusted. At the library layer there is no user authentication, hostile SQL isolation, cross-machine fencing, background reaper, durable job recovery, invoice ledger, regulated-data support or export retention service. The SQLite transaction cannot roll back a CLI side effect. Reconcile files after an interrupted operation before retrying. Project and preview counts and workspace capacity gate provisioning. See [commercial launch gates](../docs/COMMERCIAL.md).

## Private web console

From the repository root on macOS or Linux, run the console through mise.

```sh
mise run test platform
mise run platform operator
```

Visit [the loopback console](http://127.0.0.1:8732). Local mode trusts all processes on the machine as one operator. Never expose it through a tunnel or proxy. Select a new team, add a project, enter space-separated references such as `org/web#2 org/api#7` and supply a revision. Repeating the same set and revision reuses the branch. Each new preview lasts 24 hours. Retire expired branches to reclaim slots. These references are labels. No GitHub credentials, checkout or app deployment are involved.

**Usage** totals successful CLI calls recorded in committed transactions by completion month (UTC). Current project file allocation uses filesystem blocks once per project, including soft-deleted data. This estimate excludes exports, controller metadata and backups, and can double count cloned extents. Egress is unknown. The console warns at 80% and stops new projects, restores and forks once either limit is reached. A single operation can overshoot. This is admission control, not a disk or runtime sandbox. Owners can download a simulated monthly report. No payment is taken.

**Download** gives owners a verified file for main or an available preview even at capacity. The temporary path is removed before streaming on POSIX. Keep free scratch space for exports. The activity log records preparation, not receipt by the client.

**Restore to new project** exports the current preview, verifies the copy and restores into a separate file. This consumes a project slot. It cannot recover historical writes or a lost disk. Use a disposable workspace. Record and reconcile orphaned files after interruptions.

## Identity rehearsal

Omit `--local` to require OIDC. Use a separate, disposable root for each identity realm. Set OIDC_ISSUER to the exact HTTPS issuer, OIDC_CLIENT_ID, OIDC_CLIENT_SECRET, PUBLIC_ORIGIN (HTTPS origin without a path), and OIDC_TEAM_CREATORS (a JSON array of allowed subject strings). Register `PUBLIC_ORIGIN/callback` with the provider. Use a trusted, private TLS terminator preserving Host. This is a single-process development server with ephemeral session signing keys. Do not give it customer traffic. Provider configuration still requires a live sign-in test.

Membership uses immutable issuer and subject pairs. Owners grant and revoke subjects, run restores and retire previews. Editors create projects and previews. Viewers see activity and membership. The five-member quota includes the owner. Team data lives under separate directories in one process. This is application-level separation only. Add isolated workers, rate limits, enforced revocation, immutable audit storage and external recovery before multi-tenant use.

## Observe a rehearsal

- Set PGARBOR_METRICS_TOKEN to a private random value and supply the same value via the Prometheus credentials file. No token disables access. See [scrape config](ops/prometheus.yml), [alert rules](ops/alerts.yml) and [Grafana import](ops/grafana.json). These measure control actions in one process. Counters reset on restart. Configure Alertmanager routing separately.
- Set OTEL_SERVICE_NAME and OTEL_EXPORTER_OTLP_ENDPOINT to send action spans to an approved OTLP/HTTP collector. For Datadog configure DD_SITE and DD_API_KEY on the collector only. See [collector example](ops/collector.yml). Optional SENTRY_DSN enables generic failure messages. No automatic request capture is enabled.
- Run `python ops/export.py ROOT START END` with Unix seconds for a half-open UTC interval to emit aggregate JSON Lines. Write a unique immutable file for each non-overlapping window. The [Databricks example](ops/databricks.sql) assumes you have moved these files to a governed volume. No external delivery is enabled by default.

Review [the platform inventory and trust gates](../docs/PLATFORM.md) before planning a pilot.

## Resolve GitHub revisions

In local operator mode only, set `PGARBOR_GITHUB_REPOS` to a space-separated list of trusted repositories such as `org/web org/api` before launch. Authenticate the GitHub CLI for read access to those repositories. **Sync GitHub heads** accepts a set like `org/web#42 org/api#8`. It reads GitHub metadata, rejects open fork PRs, records exact commit IDs, and creates one database preview. It never fetches or executes application code.

Sync the same set again to check for changes. An unchanged active set reuses its branch. New commits get a new branch from main. Previous revisions retain their 24-hour lifetime. If any PR closes, syncing soft-deletes the current tracked preview, so export wanted data first. Reopening creates a fresh branch. This is a manual reconciliation against sequential API reads. Revisions can change during the request. There is no webhook or background watcher. The OIDC app cannot use the operator's GitHub credentials.

## Organizations and teams

Organization owners manage the directory and create teams. Select the organization to view the directory, or a team to manage its projects. Existing installations assign each legacy team to its own organization at startup. Team IDs and files remain in place. Use separate roots for local and OIDC modes.

Joining an organization confers no project access. An owner can add a person to a team and the directory together. Revoking a team role leaves other teams alone. Removing an organization member deletes all of their team grants in that organization in the same transaction. It takes effect on subsequent requests. There is no ownership transfer yet. Each team has an independent plan and limits. Organizations have no shared invoice or pooled allowances.

## GitHub workload identity

In OIDC mode only, an operator can set PGARBOR_WORKLOADS to a JSON object keyed by the team ID. Replace every example value. The organization and team IDs are visible in the owner console.

```json
{
  "11111111111111111111111111111111": {
    "org": "22222222222222222222222222222222",
    "repository": "example/maple",
    "repository_id": "123",
    "repository_owner_id": "456",
    "workflow": "usage.yml",
    "environment": "ops",
    "sub": "repo:example@456/maple@123:environment:ops"
  }
}
```

Use the exact [GitHub subject format](https://docs.github.com/en/actions/reference/security/oidc) for the repository. Protect the environment and main branch. Grant only the approved manual job `id-token: write`. Request the exact audience `PUBLIC_ORIGIN/api/teams/TEAM_ID/usage` and send the short-lived token in the Authorization bearer header to GET that URL over private HTTPS. Never log it. The verifier uses GitHub's published keys, checks issuer, audience, time window, IDs, subject, workflow, main ref, manual event and environment. The endpoint returns only the aggregate usage simulation. It cannot issue sessions, read SQL, download files or change resources. Remove the policy and restart to revoke access. Tokens remain reusable until expiry within the allowed scope. This is a read-only development integration.

Run **Verify GitHub workload identity** manually on main to test the repository's own GitHub-issued identity. The job creates a throwaway app inside the runner. It deploys nothing and needs no stored application secret. Add gateway rate limits, isolated workers, identity audit retention and revocation tests before remote use.
