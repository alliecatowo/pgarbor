# PGArbor platform · delivery plan

**Promise to test** — A team can reproduce a failed migration offline, review it across repositories, and test recovery before promotion. The file outlives a preview and a subscription. A shared service earns its fee by keeping that workflow private, observable and recoverable.

**Use today** — disposable local fixtures. The [Next.js console](../console/) runs SQL in the browser. A private deployment adds identity, team projects, review links and [optional native SQL runs](../console/STACK.md#run-sql-on-the-private-server). The [recovery drill](../console/README.md#recover-private-projects) restores snapshots into a separate cluster. Off-site durability still needs verification. Keep authoritative production data on an established service.

## Competitive inventory

Read against the [Neon product tour](https://neon.com/docs/introduction), [plan comparison](https://neon.com/pricing), [organization guide](https://neon.com/docs/manage/organizations), [branch guide](https://neon.com/docs/guides/branching-intro) and [monitoring guide](https://neon.com/docs/introduction/monitoring). The first column groups the comparison surface. The middle column describes PGArbor today. The last column gives our own acceptance tests. Verify changing plan restrictions before a sales comparison.

| Platform surface | PGArbor now | Next proof |
|---|---|---|
| Managed Postgres, SQL compatibility and extensions | Independent Rust engine with a PostgreSQL 18.7 oracle | Run customer fixtures against both engines. Publish differences, extension coverage and unsupported SQL before migration. |
| Projects, databases, roles, regions and connection details | Single-file projects, local wire listener | Regional placement and rotation of scoped credentials. Fail a network policy test before exposing a DSN. |
| Compute sizing, autoscaling, suspend and resume | One disposable container per private SQL request with CPU, memory, process, time and output limits | Measure wake latency, queue time and idle cost. Bound CPU, memory, disk and concurrency before sharing hosts. |
| Pooled and direct clients, serverless drivers | CLI, embedded bindings and partial wire compatibility | Verify transaction pinning and cancellation under pool exhaustion. Publish supported driver versions. |
| Read replicas and availability | No managed replicas | Fence old writers before failover. Prove ordering, lag alarms, split-brain handling and recovery after zone loss. |
| Branches, protected parents and lifecycle | Copy-on-write branches, local TTL checks and manual retirement | Create sanitized previews by revision. Prohibit parent writes. Automate cleanup and prove physical reclaim. |
| History, snapshots, restore and schema inspection | Branch diff, local snapshots and [encrypted project recovery drill](../console/README.md#recover-private-projects) | Off-host encrypted backups, continuous replay, point-in-time recovery and independently verified cutover. |
| Web SQL, table browser and query history | Local console, browser lab and opt-in server SQL on team snapshots | Redact results in support views, cancel expensive queries and retain access history per workspace. |
| Monitoring, query analysis, metrics and logs | Control actions, activity, SQL p95, missing outcomes and [backup and restore deadlines](../console/STACK.md#monitor-backups-and-restore-drills) | Database load, lock waits, buffer hits, WAL pressure, disk headroom and query fingerprints without literal values. |
| Datadog, Grafana and OpenTelemetry | [Private pilot monitoring](../console/README.md#monitor-the-private-pilot) with OpenTelemetry, Prometheus, Grafana and [operator webhooks](../console/README.md#route-operator-alerts). [Optional Datadog US1 relay](../console/README.md#send-fleet-metrics-to-datadog) for fleet gauges with isolated intake tests | Prove end-to-end delivery, backpressure and redaction with isolated tenant destinations. |
| Organizations, membership and delegated access | [Verified invitations, organization roles, team assignments and revocation](../console/README.md#invite-and-manage-teammates), [self-service session review and sign-out](../console/README.md#review-account-sessions), GitHub or [workplace OIDC sign-in](../console/README.md#workplace-sign-in-with-openid-connect) across [isolated customer domains](../console/README.md#multiple-customer-domains) and CI workload identity | Self-service issuer onboarding, directory sync, SAML broker, MFA policy, expiring service identities, revocation and immutable actor history. |
| Private networking, IP rules and compliance | Loopback only | TLS, private endpoints, KMS envelope keys, audit retention, residency controls, deletion evidence and independent review. No certification claims. |
| Metering, budgets, usage notifications and support | Sandbox prices, [owner-managed team slots](../console/README.md#activate-projects-for-a-team) and organization usage records | Reconcile a shadow invoice after retries, warn at 80%, enforce caps and preserve export. Establish on-call costs. |
| API, CLI, infrastructure automation and integrations | Local SDKs, CLI and MCP | Publish versioned control API and OpenAPI clients. Add Terraform reconciliation, preview checks and least-privilege tokens. |
| Agent tooling | Read-only MCP, CLI skill | Budget per run, revision-bound branch credentials, policy-gated changes, human approval of destructive actions and reproducible transcripts. |
| Identity for apps, data APIs and realtime | Control-plane login only | Keep customer application identity separate. Evaluate branch-safe auth fixtures, policy-enforced APIs and ordered change streams after isolation. |
| Object storage, functions and AI gateway | Outside first release | Integrate existing services first. Only build a primitive after repeated customer demand and a costed isolation design. |
| Migration, logical replication and analytics | File export and aggregate activity export | Test import, schema mapping, row counts, resumability, CDC checkpoints and reconciliation to a warehouse. |

## One environment for many repositories

The [GitHub fixture action](../.github/actions/fixture/README.md) now gives a trusted main-branch workflow a verified database in runner scratch space. It forks the successful same-repository PR revision locally, accounts for the export and cleans up after the job. The Next.js pilot also supports [multi-repository review links](../console/README.md#multi-repository-review-links). Reviewers share pinned PR heads, a starting snapshot and an optional SQL file. [Preview SQL](../console/README.md#preview-a-migration) tests the proposed script on a disposable browser branch and shows public column changes before adoption. Each gets a separate browser branch. Changes and closures are checked on open. The [GitHub App integration](../console/README.md#github-app-and-review-cleanup) adds operator-bound private repositories, signed change and closure reconciliation and scheduled cleanup. Self-service installations and persistent shared compute remain open.

The Octeto-inspired target is an environment per change set. Example: a web PR consumes an API PR that changes a queue worker and its schema. Model a manifest with repository IDs, immutable commit SHAs, service dependency edges, migration checksums, sanitized seed ID, tenant, owner, expiry and spend cap. The local operator can [resolve GitHub revisions](../cloud/README.md#resolve-github-revisions) for allowlisted repos. It forks a database and retires the tracked preview on manual reconciliation. App builds and webhook automation are pending.

1. **Commit A · reconcile GitHub events.** Authenticate installations by tenant. Verify signed deliveries, reject forks by default, deduplicate event IDs, resolve exact heads and require explicit approval before executing repository code. A PR edited during build must never inherit a stale green result.
2. **Commit B · allocate the graph.** Topologically sort dependencies, reject cycles, assign isolated compute and DNS, inject short-lived credentials per service, then run migrations once. Static previews on Vercel today are for the PGArbor site only.
3. **Commit C · review as a team.** Link the UI, SQL, schema changes, traces and test results from a single check. Give an agent a disposable child branch and enforce cost and time ceilings. A reviewer can download a sanitized reproduction with engine and migration versions.
4. **Commit D · stage.** Rebuild signed artifacts by digest. Reapply versioned migrations to a clean staging restore. Never promote test rows. Measure query regression, resource growth and rollback time against production-like traffic.
5. **Commit E · retire.** Revoke links and credentials first. Tear down workers and routes, then branches. Reconcile orphaned resources on a timer. Preserve audit history, measured bytes and backup expiration. Demonstrate a missed close event still converges.

## Production trust gates

| Gate | Evidence required before paid production |
|---|---|
| Durability | Crash, disk-full, torn-write, version-upgrade and corruption drills. Verify every acknowledged commit or explicitly bound data loss. |
| Recovery | Encrypted off-site backups with immutable retention, separate restore credentials, key recovery and restore canaries. A clean cluster must pass application invariants. |
| Service objectives | Proposed pilot targets of ≤5 minutes data loss and ≤30 minutes to restore on a defined fixture. Measure p95 and worst case across monthly drills. These are targets with no current SLA. |
| Incident command | Freeze writes, preserve evidence, select a timestamp, restore separately, replay to the boundary, verify checksums and business invariants, approve cutover with two operators, keep the prior copy isolated, notify customers and publish the timeline. |
| Security and privacy | Test cross-tenant denials on every route, export and metric. Rotate keys, revoke sessions, validate backups, test deletion requests and document subprocessors. |
| Operations | Alert on storage pressure, stalled backup, recovery lag, error budget burn, and failed exports. Route to an accountable person with runbooks, escalation and a status page. Drill alert delivery. |
| Economics | Meet [contribution targets](COMMERCIAL.md) after counting cold starts, retained bytes, support, telemetry ingestion, backup restore bandwidth and standby capacity. Price production separately from the proposed development plans. |

## Integration order

1. **Ship with the operator.** [Run the worker monitoring stack](../console/README.md#monitor-the-private-pilot). Check the Grafana panels, OTLP delivery and Prometheus alerts. Run the [Sentry server delivery drill](../console/README.md#report-server-errors-to-sentry) and verify the operator notification before rollout. Keep customer SQL, subjects and project IDs out of exported signals.
2. **Connect tenant destinations.** Validate credentials and ownership independently, store secrets outside the app, cap retries and buffer size, and let customers revoke delivery. Use the [Datadog collector exporter](https://docs.datadoghq.com/opentelemetry/setup/collector_exporter/) and a Grafana Cloud destination. Test partial outages without blocking database commits.
3. **Warehouse handoff.** Land one immutable JSON file per closed UTC interval into a governed volume. Use [Databricks Auto Loader](https://docs.databricks.com/aws/en/ingestion/cloud-object-storage/auto-loader/) with explicit schema, checkpointing and duplicate-window detection. The sample aggregates operator activity only. Customer data export needs separate consent and isolation.
4. **Collaborate.** Add GitHub, GitLab, Vercel, Slack, PagerDuty, incident webhooks and Terraform one at a time. Test installation, revocation, idempotent retries, rate limits and tenant boundaries for each. Track the [ChatGPT app](https://github.com/alliecatowo/pgarbor/issues/240) alongside CLI and MCP workflows.
