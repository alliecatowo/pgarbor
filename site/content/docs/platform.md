+++
title = "From local to production"
weight = 18
+++

**Use disposable development data today.** PGArbor is pre-alpha. Hosted environments are in development. Keep production data in a supported database with tested recovery.

## One change, three environments

| Environment | Workflow | Status |
|---|---|---|
| Local | Rehearse a change on an isolated branch, query both versions and keep a file for debugging. | Available |
| Review | Group related app, worker and API pull requests around one disposable database. Keep each revision independent. | Private prototype |
| Staging | Replay migrations against sanitized data, record query regressions and rehearse recovery. | Planned |
| Production | Run approved migrations under monitored conditions, with an independent restore path. | Blocked |

The useful handoff is a reproducible fixture. A reviewer should be able to download the exact database that failed CI, open it offline and hand a minimal case to an agent. Keep sensitive information out of fixtures. A branch contains its parent's data.

## What has to be true before production?

- **Compatibility.** Run your application's SQL and drivers against PostgreSQL and PGArbor. [Review known differences](@/docs/compatibility.md).
- **Recovery.** Store independent backups outside the failure domain. Restore into a fresh project, check the application and measure both downtime and data loss. A snapshot on the same disk cannot cover a lost volume.
- **Isolation.** Require encrypted connections, scoped identities, tenant isolation, resource budgets and audited access. The current wire server lacks TLS.
- **Operations.** Monitor errors, latency, disk growth, backup age and restore success. Page the team on sustained failures. Publish incident history and measured recovery targets before promising service levels.

## Bring your tools

The private control-plane work starts with OpenID Connect, Prometheus metrics, Grafana, OpenTelemetry traces and error reporting. The roadmap includes Datadog through a collector, Databricks exports and repository automation. These are separate from database query instrumentation. No production integration or hosted account is offered here.

[Compare proposed plans](@/pricing.md) · [Read the launch checklist](https://github.com/alliecatowo/pgarbor/blob/main/docs/COMMERCIAL.md)
