+++
title = "From local to production"
weight = 18
+++

**Use disposable development data today.** PGArbor is pre-alpha. Hosted environments are in development. Keep production data in a supported database with tested recovery.

## One change, four environments

| Environment | Workflow | Status |
|---|---|---|
| Local | Rehearse a change on an isolated branch, query both versions and keep a file for debugging. | Available |
| Review | Group related app, worker and API pull requests around one disposable database. Keep each revision independent. | Private prototype |
| Staging | Replay migrations against sanitized data, record query regressions and rehearse recovery. | Planned |
| Production | Run approved migrations under monitored conditions, with an independent restore path. | Blocked |

The useful handoff is a reproducible fixture. A reviewer should be able to download the exact database that failed CI, open it offline and hand a minimal case to an agent. Keep sensitive information out of fixtures. A branch contains its parent's data.

## Try the web console

Open the [PGArbor console](https://pgarbor-console.vercel.app/). Create a branch called `ticket-price`. Under **Examples**, choose **Raise one ticket price**, then run the SQL. Choose **Compare**, select `main` and the `shows` table. The two rows show the old and new prices. The SQL runs in your browser. Refreshing clears the session.

Choose **Files → Save .pga copy** before reloading to keep both branches. Verify the download and query it with the CLI.

```sh
pgarbor verify pgarbor-copy.pga
pgarbor exec pgarbor-copy.pga -b main -c 'SELECT price FROM shows WHERE id = 1'
pgarbor exec pgarbor-copy.pga -b ticket-price -c 'SELECT price FROM shows WHERE id = 1'
```

Expect 20 on main and 25 on ticket-price after one update. To continue, open **Files**, choose the saved file and select **Replace workspace**. The console checks the file in a new browser worker and opens main. Switch branches to return to your change. You can also open a verified project download from the private pilot.

Use trusted development files up to 16 MiB with a main branch and the default postgres login and database. The console works on a local copy. It leaves the original alone. A saved file includes all branches, roles, snapshots and potentially old data. Keep it private. SQL editor text and query history stay behind.

Run `mise run platform` from a checkout for the Next.js app on loopback. Hosted sign-in and shared databases are unavailable in the public sandbox.

## Run a private review locally

From a trusted checkout, install [mise](https://mise.jdx.dev/). Only run the operator app on a private development machine. Every local process with access to the console can act as the operator. Keep it on loopback.

```sh
mise install
mise run platform operator
```

Visit [the local team console](http://127.0.0.1:8732). Create a team, add a project, and enter a space-separated set of pull requests and a revision. This labels a real database fork. Choose **Restore to new project** to verify a separate copy. Observe the action times and status. The local console uses disposable files on the same machine.

To resolve live commit IDs, authenticate the GitHub CLI with read access. Set `PGARBOR_GITHUB_REPOS` to a space-separated allowlist like `org/web org/api` before starting the operator app. Paste a list such as `org/web#42 org/api#17` into **GitHub PRs**. Choose **Sync GitHub heads**. It reads metadata only and rejects open fork PRs. Sync again to detect changes. Syncing after any linked PR closes retires the current tracked branch, so export wanted data first. Previous revisions expire after 24 hours. Retire expired branches to reclaim preview slots.

[Identity and access setup](https://github.com/alliecatowo/pgarbor/tree/main/cloud#identity-rehearsal) · [Observability examples](https://github.com/alliecatowo/pgarbor/tree/main/cloud/ops) · [Platform roadmap](https://github.com/alliecatowo/pgarbor/blob/main/docs/PLATFORM.md)

## What has to be true before production?

- **Compatibility.** Run your application's SQL and drivers against PostgreSQL and PGArbor. [Review known differences](@/docs/compatibility.md).
- **Recovery.** Store independent backups outside the failure domain. Restore into a fresh project, check the application and measure both downtime and data loss. A snapshot on the same disk cannot cover a lost volume.
- **Isolation.** Require encrypted connections, scoped identities, tenant isolation, resource budgets and audited access. The current wire server lacks TLS.
- **Operations.** Monitor errors, latency, disk growth, backup age and restore success. Page the team on sustained failures. Publish incident history and measured recovery targets before promising service levels.

## Bring your tools

The private control-plane work starts with OpenID Connect, Prometheus metrics, Grafana, OpenTelemetry traces and error reporting. The roadmap includes Datadog through a collector, Databricks exports and repository automation. These are separate from database query instrumentation. No production integration or hosted account is offered here.

[Compare proposed plans](@/pricing.md) · [Read the launch checklist](https://github.com/alliecatowo/pgarbor/blob/main/docs/COMMERCIAL.md)
