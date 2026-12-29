// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { amount, fields, costHeadroom } from "./shadow.mjs";
import { StatementMismatch } from "./portfolio.mjs";

const resources = ["compute", "storage", "transfer", "shared"];

// A provisional zero infrastructure allocation lets the existing reconciliation
// checks reject incomplete or inconsistent usage before any costs are assigned.
export function unallocated(account, month) {
  fields(account, [
    "reference",
    "report_id",
    "plan",
    "term",
    "observed",
    "support_cents",
    "usage",
  ]);
  const { reference, report_id, plan, term, observed, support_cents } = account;
  const zero = Object.fromEntries(resources.map((key) => [key, "0"]));
  return {
    reference,
    report_id,
    plan,
    term,
    month,
    observed,
    cost_cents: { ...zero, support: support_cents },
    cloudflare: { cost_cents: zero, applied_credit_cents: "0" },
  };
}

// Largest remainders, with input sorted by report ID for deterministic ties.
// All intermediates are integers, including for statements beyond 2^53 cents.
function split(total, weights, key) {
  if (!total) return weights.map(() => 0n);
  const sum = weights.reduce((a, b) => a + b, 0n);
  if (!sum)
    throw new StatementMismatch("No measured basis for " + key + " costs");
  const shares = weights.map((w) => (total * w) / sum);
  const outstanding = total - shares.reduce((a, b) => a + b, 0n);
  const order = weights
    .map((w, i) => ({ i, remainder: (total * w) % sum }))
    .sort((a, b) =>
      a.remainder === b.remainder
        ? a.i - b.i
        : a.remainder > b.remainder
          ? -1
          : 1,
    );
  for (let i = 0; i < outstanding; i++) shares[order[i].i]++;
  return shares;
}

export function allocateUsage(records, statement) {
  const { cost_cents, cloudflare } = statement;
  fields(cost_cents, [...resources, "support"]);
  fields(cloudflare, ["cost_cents", "applied_credit_cents"]);
  fields(cloudflare.cost_cents, resources);
  const gross = records.map(() => 0n);
  for (const row of records) {
    const { coverage } = row.report;
    row.weights = {
      compute: String(coverage.sql_cpu_ms),
      storage: String(
        row.days.reduce(
          (sum, d) =>
            sum + BigInt(d.storage_samples) * BigInt(d.mean_image_bytes),
          0n,
        ),
      ),
      transfer: coverage.response_bytes,
      shared: "1",
    };
  }
  for (const key of resources) {
    const provider = amount(cloudflare.cost_cents[key]);
    const others = amount(cost_cents[key]) - provider;
    if (others < 0n)
      throw new StatementMismatch("Cloudflare exceeds total " + key + " costs");
    const weights = records.map((row) => amount(row.weights[key]));
    // Split the provider and the remainder separately. Rounding gross and
    // provider shares independently can assign more than an account's gross.
    const cf = split(provider, weights, key);
    const rest = split(others, weights, key);
    records.forEach(({ evidence }, i) => {
      gross[i] += cf[i];
      evidence.cloudflare.cost_cents[key] = String(cf[i]);
      evidence.cost_cents[key] = String(cf[i] + rest[i]);
    });
  }
  const credit = amount(cloudflare.applied_credit_cents);
  if (credit > gross.reduce((a, b) => a + b, 0n))
    throw new StatementMismatch("Credit exceeds Cloudflare costs");
  const credits = split(credit, gross, "credit");
  records.forEach(({ evidence }, i) => {
    evidence.cloudflare.applied_credit_cents = String(credits[i]);
  });
}

// Sensitivity only. Hold all observed costs fixed while changing subscriptions.
// Both margin tests are monotone for each proposed price and payment frequency.
export function sensitivity(inputs, free) {
  const count = free?.accounts ?? 0;
  const headroom = costHeadroom(inputs);
  const freeCost = BigInt(free?.allocated_monthly_cost_cents ?? 0);
  const additional =
    headroom === null || !freeCost
      ? null
      : String(
          BigInt(headroom) <= 0n
            ? 0n
            : (BigInt(headroom) * BigInt(count)) / freeCost,
        );
  function needed(plan, term) {
    if (headroom !== null && BigInt(headroom) >= 0n) return 0;
    let lo = 1,
      hi = count + 1;
    while (lo < hi) {
      const mid = Math.floor((lo + hi) / 2);
      let left = mid;
      const scenario = inputs.map((row) => {
        if (row.plan !== "free" || !left) return row;
        left--;
        return { ...row, plan, term };
      });
      if (BigInt(costHeadroom(scenario)) >= 0n) hi = mid;
      else lo = mid + 1;
    }
    return lo > count ? null : lo;
  }
  return {
    additional_free_at_mean_cost: additional,
    conversions_at_fixed_cost: {
      builder: {
        month: needed("builder", "month"),
        year: needed("builder", "year"),
      },
      team: { month: needed("team", "month"), year: needed("team", "year") },
    },
  };
}
