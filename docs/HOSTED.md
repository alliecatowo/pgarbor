# PGArbor Cloud · product proposal and commit plan

**Free hosted pilot.** The public Next.js app includes a browser playground, account signup, private cloud saves, isolated SQL execution, team workflows and [usage reports](https://pgarbor.vercel.app/docs/platform/#track-account-usage). The [private stack](../console/STACK.md) supports signed-in team snapshots, disposable SQL runs and an [operator-controlled export window](../console/STACK.md#pause-project-operations). The local dashboard runs on loopback. Always-on database endpoints, paid subscriptions and a service guarantee remain future work.

## Hosted preview milestone

The free service supports two [private database previews](https://pgarbor.vercel.app/docs/platform/#database-previews) per project. Up to three repositories can provision independent PR copies and retire them on close. SQL access is an independent permission. Owners can request a [review of a pinned revision](https://pgarbor.vercel.app/docs/platform/#review-a-preview) from accepted teammates. Reviewer queries use their own account allowance and discard writes. A new revision clears decisions. Previews last up to one day. Each account can now consume up to 2 MiB more active image storage before provider retention and indexes. Include those bytes and preview creation writes in the cost model. Owners can test ordered files from several checkouts together. Budget up to one additional 1 MiB candidate per account, one candidate write per successful test and another image write on promotion. At 120 tests a day the write volume can reach 120 MiB per account before promotions, indexes and page overhead. Measure provider row writes, storage and cleanup under load before raising the cap. An optional manual GitHub job can now deliver up to 32 KiB per preview from a pinned PR commit. Budget two batches per free account and measure replacement writes. Each promoted batch keeps one exportable receipt for the current revision. Sharing it with reviewers requires a separate opt-in. Measure reconciliation between receipts, SQL activity and provider usage before treating exports as audit evidence.

## The first thing worth paying for

**Give every pull request a database you can take home.** Start with small teams that need to share a reproducible SQL change with a reviewer, CI job or coding agent. Today a developer can branch a file locally. A managed service earns its keep when a teammate can open the exact branch, check the migration, and download a working file without coordinating a database server.

The first demo should fit in a pull request review.

1. Create an organization and an orchard project with a disposable seed. Record the engine revision and a named snapshot.
2. Request a preview for PR 42. The project owner sees a branch URL, expiry, storage usage and a link to the SQL editor.
3. Update Maple from 8 to 18. A reviewer opens the preview, checks the new value and sees 8 on main. They can inspect a schema comparison separately.
4. Download a standalone preview file, verify it with a matching local CLI and query it offline. Nothing in this flow applies changes to main.
5. Close the PR. Revoke access, expire the preview, reclaim eligible pages and show what backup retention still covers.

**Validate before building billing.** Recruit five design partners with disposable fixtures. Observe their current setup, time to first successful query, a second teammate's first query, preview reuse after seven days, export success and cost per active project. Continue to a paid pilot if three teams independently repeat the workflow and at least two agree to pay within a measured cost envelope. Record objections even when the answer is no.

## Local software and paid service

| Model | Reference | Decision for PGArbor |
|---|---|---|
| Open local software plus managed hosting | [Supabase self-hosting](https://supabase.com/docs/guides/self-hosting) and [managed plans](https://supabase.com/pricing) | Apply [PolyForm Small Business](../LICENSING.md) to new first-party work. Preserve earlier grants. Publish client protocols and usage examples. Require no account for local work. |
| Usage-based database hosting | [Neon pricing examples](https://neon.com/pricing) | Measure active compute and storage separately. Show estimates before fork and restore. Charge for shared physical storage once. |
| Source-available enterprise licensing | [Cockroach Labs' licensing announcement](https://www.cockroachlabs.com/blog/enterprise-license-announcement/) | This model can monetize self-managed installations but introduces license administration for local users. Confirm ownership before offering additional commercial rights. |

Separate hosted operations from the public repository. The managed scheduler, fleet credentials, billing integration and incident tooling belong in a service repository. Keep public API schemas, generated clients, local adapters and file compatibility tests here. A contributor must be able to build and test the dashboard offline after dependency installation. Review new dependencies and preserve third-party notices. No cloud-only file format or export paywall.

### Pricing hypotheses to test

The [commercial roadmap](COMMERCIAL.md) and [sandbox catalog](../cloud/plans.json) define the current offers. The [local prototype](../cloud/) exercises the first steps offline.

| Offer | Included experience | Limit |
|---|---|---|
| Local | Engine, console, bindings and all local branch operations | User's machine |
| Builder | Two projects, five previews, one member | Test $12 per month or $120 per year |
| Team pilot | Shared projects, PR previews, backup retention, roles and audit history | Test $29 per workspace per month with an included usage budget and hard stop |
| Larger teams, later | SSO, policy, dedicated placement, longer retention and contracted support | Quote after reliability and support costs are measured |

These are interview prompts. Before selling, calculate monthly cost per workspace from worker seconds, allocated volume GB-hours, retained backup bytes, egress, shared infrastructure and support. At a hypothetical 70% gross margin, a $29 plan allows $8.70 in monthly cost. Benchmark ten forks with zero writes and ten with divergent writes. Track how long deleted pages remain allocated. Keep compaction overhead and idle fleet reserve in the cost model. Display remaining budget, warn at 80%, block new compute at 100%, and preserve a bounded export and deletion path. Never silently start charging.

## Deployment shape

- **Public surface.** The Next.js deployment on Vercel serves marketing, docs, the playground and the console. A same-origin gateway fronts the Cloudflare Worker. A separate private Worker runs SQL without database credentials. The local Node bridge accepts a private launch URL and executes CLI commands. It must stay local.
- **Control plane.** A service backed by managed PostgreSQL owns organizations, memberships, projects, branch IDs, leases, operations, snapshots, audit events and usage. Scope every lookup by organization. Distinguish platform memberships from SQL roles. Store secret references separately. No raw SQL, credentials or result rows in analytics.
- **Data plane.** Start in one region with one isolated worker and durable volume per project. One process owns the file and opens branch-bound sessions via the embedded API. Keep the sync engine unchanged. Run the worker outside the web request lifecycle. Enforce CPU, memory, disk and session ceilings. Keep filesystem access project-local and restrict outbound connectivity. Treat uploaded files and user SQL as untrusted. Begin with service-created fixtures only.
- **Ownership.** Use a generation number and storage-enforced exclusive attachment. On lost ownership, stop routing and fence the old writer before resuming. A timed-out lease alone never authorizes a second writer. If fencing cannot be proven, stay unavailable. Restore to a new volume and verify before switching traffic.
- **Connectivity.** Start with console queries. Add a TLS-terminating PostgreSQL gateway only after project and branch authorization, per-session revocation and isolation tests pass. The engine listener remains private. Bind the route to the authorized branch and keep the PostgreSQL database name independent.
- **Recovery.** A branch snapshot shares the project failure domain. Make separate encrypted backups from a quiesced, closed file at a recorded revision. Store a manifest with format version, digest and retention. Restore in isolation, run verification and compare known queries on every branch. Publish only measured recovery windows. Never copy an actively written file.

## Commit sequence

Each row is a reviewable commit with a completion check. Start with a local fake control plane and the real engine. Keep production credentials, spend and public endpoints disabled throughout the prototype. Any engine contract change requires an amendment in `contracts/amendments/` first.

| # | Commit | Proof required |
|---|---|---|
| 01 | `docs: define preview lifecycle and ownership` | Document project, branch and logical database identity, data retention, threat model and owner/operator responsibilities. Walk through PR 42 and expiry with a design partner. |
| 02 | `refactor(console): extract local data adapter` | Separate state and HTTP transport from the UI. Exercise files, query results, snapshots, schema diff, error codes and large integers with the existing dashboard suite. |
| 03 | `feat(api): publish versioned project and operation schemas` | Define create, fork, query, snapshot, export, expire and operation polling. Replay identical requests with an idempotency key. Reject reused keys with different payloads. Keep names separate from immutable IDs. |
| 04 | `feat(control): add org membership and audit log` | Migrations and role matrix cover owner, editor and viewer. Test revoked access and cross-organization denials for every resource. A viewer cannot submit arbitrary SQL. |
| 05 | `feat(worker): run one isolated project on a volume` | Create a disposable project from a seed, persist it across restart, and reject duplicate writers. Exercise disk exhaustion, worker death and storage fencing before automatic recovery. |
| 06 | `feat(control): reconcile branch operations` | Persist pending, running, succeeded and failed states. Deliver the same job twice and restart after a fork before acknowledgement. Observe exactly one branch. |
| 07 | `feat(console): connect hosted editor to branch sessions` | Run the 8 → 18 scenario as two users. Enforce limits, show transaction state and cancel long work. Confirm expired sessions cannot reconnect. |
| 08 | `feat(portability): export a verified standalone file` | Reopen the export offline with a pinned CLI, verify checksums and compare schema, rows and sequence state. Expire download links and remove temporary artifacts. |
| 09 | `feat(recovery): back up and restore a project` | Restore multiple branches to a new volume. Measure data loss and recovery time, reject damaged backups, and demonstrate rollback to the prior volume. |
| 10 | `feat(previews): reconcile PR events and TTLs` | Use narrowly scoped repository installation permissions. Reconcile duplicate and out-of-order open, sync and close events. Give untrusted forks no database credentials. Verify expiry without a close event. |
| 11 | `feat(gateway): add branch-scoped TLS connections` | Test psql and one application fixture, certificate validation, cancellation, credential rotation and branch revocation. Keep the gateway private until reviewed. |
| 12 | `feat(usage): record compute and unique storage` | Reconcile an append-only usage ledger against infrastructure totals. Duplicate events leave balances unchanged. Test budget enforcement and export under suspension. |
| 13 | `feat(billing): shadow workspace invoices` | Use provider test mode. Reconcile a full billing cycle including delayed and duplicate webhooks, refunds, cancellation and failed payments. No live charges. |
| 14 | `ops: rehearse private pilot and rollback` | Test restore, regional outage, user deletion, retention expiry, incident communications and emergency shutdown. Roll back the console independently of file format. Review pilot evidence before inviting more teams. |

### Release gates

- **Internal demo after 08.** Synthetic data only. Record end-to-end latency and export fidelity. If the worker loses ownership or exports disagree, freeze new projects and preserve evidence.
- **Private development pilot after 12.** Require independent isolation review, successful restore drills, support coverage and explicit limits. Publish an engine revision matrix and known gaps. Roll back by disabling provisioning and preserving exports.
- **Paid preview after 14.** Require approved terms, privacy and deletion policy, an accurate shadow invoice, viable measured costs and explicit customer consent. Avoid production workload claims until the separate [parity](PARITY.md), durability and operational gates are met.
