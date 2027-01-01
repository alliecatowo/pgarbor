# PGArbor commercial roadmap

**Decision for the first pilot:** sell managed, disposable development databases to teams that run migrations in pull requests. A reviewer should be able to open a branch, see a change and take an independently verified file offline. The first customer should already spend time coordinating test databases. Production hosting and uptime guarantees come later.

## Why customers would pay

| Alternative | Why teams choose it | What to prove in a head-to-head pilot |
|---|---|---|
| [Neon](https://neon.com/pricing) | Managed Postgres, branching and metered compute | Can a reviewer download one branch, disconnect, and reproduce the problem with no server? Measure total time and cost for 20 reviews. |
| [Supabase](https://supabase.com/pricing) | Integrated backend, Pro from $25/month and team controls | Sell the database review workflow to teams with existing authentication and storage. Avoid building a second backend platform. |
| [Turso](https://turso.tech/pricing) | Embedded database developer experience | Measure migration changes needed for an existing PostgreSQL-oriented app. Document every unsupported query and difference. |
| Local Postgres containers | Familiar behavior, no new subscription | Compare setup time, disk footprint, stale environments, support minutes and CI cost against the team's current stack. If native PostgreSQL behavior is essential, recommend that stack. |

Use a matching application fixture and publish the scripts, hardware, sample size and failures. No performance claim until measured. The defensible product is reliable operations, portable artifacts and tight development workflows. Earlier open releases can still be forked.

## Offers to test

USD per workspace. **Coming soon**. No card collection, paid signup or current hosting commitment. These are spending limits to validate with pilots. No automatic overage billing.

| Plan | Monthly / annual | Included | Customer outcome |
|---|---:|---|---|
| Local | $0 for qualifying use | CLI, dashboard, SDKs, local files | Develop offline and export without a subscription |
| Builder | $12 / $120 | 1 member, 2 projects, 5 previews, 30 compute hours, 2 GB storage, 2 GB outbound, 3-day backup retention | One person can share a reproducible preview and recover a mistaken change |
| Team | $29 / $290 | 5 members, 5 projects, 15 previews, 80 compute hours, 5 GB storage, 5 GB outbound, 7-day retention | PR automation, branch access, audit trail, spending caps and restore drills |
| Commercial | Quote after discovery | Separate software rights and optional managed support | Negotiate redistribution, deployment, support and procurement needs explicitly |

The private pilot already lets owners [cap monthly server runs](../console/STACK.md#monthly-server-run-limits) across one team’s projects. That count cannot establish a compute-hour or dollar ceiling. Measure build and SQL duration separately and reconcile other teams, storage and exports before offering a paid spend cap.

Monthly allowance reset applies to annual plans too. Meter active worker time and measured physical storage, including space retained by deleted branches. Define a compute hour against a fixed worker size before a pilot. Never multiply shared storage by logical branch count. Warn at 80%, stop additional provisioning at 100%, preserve an export window, and require a human upgrade decision. Do not promise free perpetual cloud storage.

## Will it make money?

Run `python3 cloud/billing.py`. Model a US domestic card at [2.9% + $0.30](https://stripe.com/pricing) plus [0.7% Billing](https://stripe.com/billing/pricing). Confirm the actual account, geography and payment mix before launch. Illustrative infrastructure costs are $0.025 per active worker hour, $0.18 per GB-month including backups, $0.08 per GB outbound and $0.35 per workspace for shared operations. Support reserve is $0.50 Builder and $1.50 Team. None of these infrastructure assumptions is a vendor quote. Replace them with billed amounts, idle capacity, restore traffic and loaded support time.

| Per workspace month | Revenue | Direct costs | Contribution | Margin | Double resource and support cost |
|---|---:|---:|---:|---:|---:|
| Builder monthly | $12.00 | $2.85 | $9.15 | 76.2% | 61.5% |
| Builder annual | $10.00 | $2.51 | $7.50 | 75.0% | 57.3% |
| Team monthly | $29.00 | $6.49 | $22.51 | 77.6% | 61.1% |
| Team annual | $24.17 | $6.05 | $18.12 | 75.0% | 55.1% |

At 70% Builder and 30% Team, all monthly, weighted contribution is $13.16. At $5,000 monthly fixed operating expense, break-even is 381 paid workspaces using unrounded contributions. A three-month acquisition payback caps blended acquisition cost near $39. These calculations exclude tax, refunds, chargebacks, bad debt, credits, currency conversion and churn. They estimate contribution and a scenario for fixed-cost coverage, not profit. At $60/hour the Team support allowance buys 90 seconds per workspace per month. If measured support exceeds that budget, automate onboarding or reprice before expansion.

### Archive costs and credits

For [R2 recovery checks](../console/STACK.md#use-cloudflare-r2-for-the-archive), record retained ciphertext bytes over time, uploads, read-backs, restore reads and failed retries. Allocate the full [provider cost](https://developers.cloudflare.com/r2/pricing/) to the plan and include recovery-host compute and operator time. Track promotional credits separately in cash forecasts after checking program eligibility, balance and expiration. Record applied Cloudflare credits in the [monthly operator report](../console/README.md#compare-a-month-against-provider-costs). [Reconcile the cohort](../console/README.md#reconcile-a-cloudflare-statement) to the statement by resource category and applied credit before accepting a monthly margin report. Both margin tests use the full cost so they still apply after credits expire.

## License boundary

Adopt [PolyForm Small Business 1.0.0](https://polyformproject.org/licenses/small-business/1.0.0) prospectively for new first-party work across the engine, SDKs, tools, plugins and hosted code. Describe it as source-available. The company test includes controlled affiliates, fewer than 100 employees and contractors, and less than USD 1 million of prior-tax-year revenue adjusted from 2019 dollars using the license's CPI rule. Do not assume that all hobby, education, public-sector or nonprofit uses qualify.

Preserve prior [MIT](../LICENSE-MIT) and [Apache](../LICENSE-APACHE) grants and third-party notices. A source-available change cannot reclaim rights previously granted. Cloud subscriptions cover a service. They do not automatically extend software rights. Before selling any other license, audit contribution provenance, establish a contributor agreement that permits commercial licensing, verify rights to existing contributions and reference data, and have counsel review terms, entity ownership, trademarks and distribution. Decide separately whether to grant personal-use rights. Do not offer rights the company cannot grant.

## Reconcile the pilot

The Next.js console compares these allowances in **Teams**. To update prices, change [the catalog](../cloud/plans.json), run `cd console && mise exec -- node scripts/catalog.mjs --generate`, review the public fields and reconcile the sandbox and marketing page. The platform build checks for drift in the generated console catalog. The calculator sends no inputs to Stripe.

The [private Stripe sandbox receiver](../console/README.md#stripe-sandbox-subscription-events) shows a test timeline for explicitly paired organizations and subscriptions. Validate event delivery, duplicates and cancellations against the sandbox. [Compare the latest signed state with each configured test subscription](../console/README.md#reconcile-stripe-sandbox-subscriptions) and investigate missing or ambiguous history. Before accepting money, reconcile current subscription and invoice state independently, handle payment retries and refunds, and demonstrate that stale events cannot re-enable a suspended account. Test events have no effect on entitlements.

For the free service, start with [account usage](https://pgarbor.vercel.app/docs/platform/#track-account-usage). Reconcile admitted requests against the daily cap and compare sampled database bytes to the provider’s storage report. The sample count exposes missing hours. Identical copies count separately. A request may use very different amounts of CPU, and samples miss short-lived data. Use the [hosted shadow report](../console/free/README.md#compare-hosted-usage-with-costs) to reconcile measured SQL CPU, admissions and prepared response bytes against independent measurements. Compare actual egress separately because compression, interrupted downloads and network overhead affect transfer costs. Before charging, account separately for gateway and monitoring overhead, database writes, transfer bytes and backup costs. Validate those measurements against provider totals and account for shared infrastructure separately. Keep checkout disabled until that reconciliation passes.

Use [monthly usage](../console/README.md#monthly-usage) to check prepared export bytes, file storage over time and successful build durations. Reconcile each project ID with the worker log and an independent download. The report only covers currently visible teams. Never use it to charge a customer.

Use the [organization ledger](../console/README.md#organization-ledger) for operator reconciliation across membership changes. It captures snapshot sizes, prepared exports and worker attempts including failed retries. Each attempt is keyed by project, job and attempt number. Check reconstructed history separately. Before a shadow invoice, account for interrupted builds, idle reservations, backup overhead, actual transfer and deletion. Reconcile with provider statements and freeze each closed month. Investigate any unexplained variance before enabling checkout.

Use the [sandbox invoice check](../console/README.md#check-the-latest-sandbox-invoice) to compare one ordinary renewal before and after a test payment retry. Record outstanding discrepancies separately from the usage ledger. A matching latest invoice covers only that period. Run the [sandbox renewal cycle check](../console/README.md#check-a-sandbox-renewal-cycle) to compare the initial invoice and every renewal on the same plan. A successful retry must leave no earlier period unsettled. Run the [payment and reversal check](../console/README.md#check-sandbox-payments-and-reversals) against dedicated sandbox records, including a partial refund, a pending refund and a dispute. Confirm each discrepancy against provider records. Use the [sandbox charge balance report](../console/README.md#check-sandbox-charge-balances) to separate pending amounts from available funds and compare charge fees with the model. Keep separately assessed fees, actual reversal handling, payout reconciliation and the full design-partner invoice cycle as launch gates.

### Monthly margin review

[Compare a month against provider costs](../console/README.md#compare-a-month-against-provider-costs) for each pilot organization. Run the proposed plan against allocated compute, storage, transfer, operations and support. Document unit differences, save a private baseline, then verify it after provider settlement. Investigate any change. Missing a margin target is a business result to record even when the usage agrees. For the cohort, divide total contribution by total recognized revenue before rounding. Averaging organization percentages would overweight smaller plans.

A passing comparison still needs a human check of allocations and price eligibility, independent retention of records and a full cycle with real design partners. The operator command has no payment capability.

### What can the free tier cost?

Run the [hosted portfolio report](../console/free/README.md#reconcile-a-hosted-month) on a settled month. Include the free accounts that consume resources without paying. Compare the measured deployment with pricing scenarios using separate manifests. Keep applied credits out of both margin tests.

This sensitivity test assumes one monthly Builder, one annual Team, and $2.12 monthly cost per account including support. It uses the proposed processing allowance above. The inputs are synthetic. Monthly recognized revenue stays at $36.17 rounded.

| Free accounts | Monthly costs | Base margin | Double-cost margin | Additional monthly spend allowed |
| ---: | ---: | ---: | ---: | ---: |
| 0 | $4.24 | 83.78% | 72.05% | $3.98 |
| 1 | $6.36 | 77.92% | 60.33% | $1.86 |
| 2 | $8.48 | 72.05% | 48.61% | $0.26 reduction required |

With two free accounts the base case passes, but the stress test fails. At this paid mix and paid-account cost, the free pair can consume at most $3.98 total per month. Measure the actual cost of inactive saves, preview churn and support before widening enrollment. Repeat with observed conversion and annual-plan uptake. No forecast here establishes realized profit.

### Test the upgrade mix before expanding enrollment

Run [usage-based allocation](../console/free/README.md#allocate-a-settled-statement-by-usage) on the settled study. Inspect gross costs by plan and the conversion counts for each subscription term. A portfolio can meet its targets while a high-usage segment loses money. Check that segment separately, including the cost of longer retention and support after upgrade.

For an initial comparison, take three free accounts costing $2.12 each per month, with no other subscribers. At a fixed $6.36 monthly cost the two margin tests require three Builder upgrades on either term, one monthly Team upgrade or two annual Team upgrades. Each option is a separate scenario. The difference comes from the annual discount and payment frequency. The [operator test](../console/scripts/hosted-portfolio-check.mjs) checks these counts against the catalog. Replace the example with a closed study before deciding whether to widen enrollment.

### Can the pilot cover overhead after replacing lost accounts?

Run the [verified acquisition and break-even check](../console/free/README.md#check-acquisition-costs-and-break-even-scale) before widening enrollment. The [regression fixture](../console/scripts/hosted-portfolio-check.mjs) uses one monthly Builder, one annual Team and one free account, each with $2.12 of direct costs. Test 200 copies with $5,000 monthly overhead, $30 acquisition cost, 3% monthly churn and 24% annual nonrenewal. This models 400 paying accounts, 200 free accounts and ten replacements each month.

| Projected monthly result | Base | Double allocated costs |
|---|---:|---:|
| Recognized revenue | $7,233.33 | $7,233.33 |
| Contribution after fees and direct costs | $5,635.93 | $4,363.93 |
| Replacement spending | $300 | $300 |
| Surplus after overhead and replacements | $335.93 | −$936.07 |
| Break-even paid accounts at this exact mix | 376 | 494 |
| Free accounts at that scale | 188 | 247 |

Both direct margin targets pass in this example. The stress case still fails to fund overhead. At 400 paid accounts it falls short even with zero acquisition spend. Before expanding, measure whether support and idle capacity can come down. Model the next capacity step separately before treating 494 paid accounts as attainable. The base case allows $42.26 for simple three-month payback and $63.59 per replacement for cost coverage. Use the tighter budget and test again with actual renewals. These are synthetic sensitivity checks.

### Validate demand before counting conversions

Review [active pricing preferences](../console/free/README.md#paid-pilot-interest) by workflow and proposed term price. Each personal account can keep one revocable choice. The count can overrepresent a team with several accounts. Use it to choose which workflow and price to test in a consented pilot. Keep historical price groups separate. Never substitute this signal for unique design partners, observed repeat use, interviews or a paid conversion. The form grants no marketing consent.

## Launch gates in order

1. **Internal rehearsal.** Run [the prototype](../cloud/README.md) with generated data. Record provisioning time, cancellation, expiry, export and actual allocated bytes. The local SQLite ledger is for experiments.
2. **Private network pilot.** Retest [TLS #235](https://github.com/alliecatowo/pgarbor/issues/235) on the deployed endpoint. Verify isolated worker placement, fenced ownership, identity, SQL roles, per-branch revocation, audit redaction and independent review before accepting remote users. Enforce resource ceilings. Track [memory #238](https://github.com/alliecatowo/pgarbor/issues/238). Repeat [space reclamation #234](https://github.com/alliecatowo/pgarbor/issues/234) under the proposed retention schedule. The TLS and reclamation issues are closed. Their deployment checks remain separate.
3. **Recovery and correctness.** Restore an encrypted, off-worker backup onto a fresh volume. Measure loss and recovery time, stop stale writers, test billing-system failure and demonstrate export under suspension. Track [recovery #190](https://github.com/alliecatowo/pgarbor/issues/190), [upstream tests #188](https://github.com/alliecatowo/pgarbor/issues/188) and [client checks #189](https://github.com/alliecatowo/pgarbor/issues/189). Limit support to demonstrated development workflows.
4. **Demand and economics.** Five design partners, three repeat reviews within a week, two willing to pay, one full shadow invoice cycle, realized direct margin at least 70% across a realistic mix and at least 50% under double cost. If demand fails, interview dropouts. If margin fails, reduce idle compute and tighten allowances before changing price.
5. **Paid preview.** Require approved terms, privacy and retention policy, abuse response, tax treatment, cancellation and deletion flows, on-call ownership and reconciliation of payment retries, signed event delivery and reversals. Keep live Stripe disabled until separate authorization. Review churn, support time, conversion, gross margin and contribution every month.
