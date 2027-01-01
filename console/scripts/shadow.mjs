// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { readFile, writeFile } from "node:fs/promises";
import { isDeepStrictEqual } from "node:util";
import plans from "../../cloud/plans.json" with { type: "json" };

const buildDimensions = [
  "measured_attempt_ms",
  "byte_seconds",
  "prepared_bytes",
];
const categories = ["compute", "storage", "transfer", "shared", "support"];
export const fields = (obj, keys) => {
  if (
    !obj ||
    typeof obj !== "object" ||
    Array.isArray(obj) ||
    !isDeepStrictEqual(Object.keys(obj).sort(), [...keys].sort())
  )
    throw Error("Unexpected or missing fields");
};
export function amount(value) {
  if (typeof value !== "string" || !/^(0|[1-9][0-9]{0,39})$/.test(value))
    throw Error("Use unsigned decimal strings");
  return BigInt(value);
}
export function round(n, d) {
  const magnitude = ((n < 0n ? -n : n) * 2n + d) / (2n * d);
  return String(n < 0n ? -magnitude : magnitude);
}

// Compare independent resource totals separately from actual allocated spend.
// Contributions use thousandths of a cent until the final display rounding.
// Promotional credits affect cash only. Margin tests use gross costs.
export function allocatedCash(input) {
  const costs = totalCost(input);
  let cash;
  if (Object.hasOwn(input, "cloudflare")) {
    const allocation = input.cloudflare;
    fields(allocation, ["cost_cents", "applied_credit_cents"]);
    const resources = ["compute", "storage", "transfer", "shared"];
    fields(allocation.cost_cents, resources);
    let gross = 0n;
    for (const resource of resources) {
      const share = amount(allocation.cost_cents[resource]);
      if (share > amount(input.cost_cents[resource]))
        throw Error("Cloudflare allocation exceeds gross " + resource);
      gross += share;
    }
    const credit = amount(allocation.applied_credit_cents);
    if (credit > gross) throw Error("Credit exceeds Cloudflare allocation");
    cash = {
      cloudflare_gross_cents: String(gross),
      cloudflare_credit_cents: String(credit),
      cloudflare_net_cents: String(gross - credit),
      allocated_monthly_cost_after_credit_cents: String(costs - credit),
    };
  }
  return cash;
}

export function shadow(report, input) {
  const dimensions = report.sql_runs
    ? [...buildDimensions, "measured_sql_ms"]
    : buildDimensions;
  const hasCloudflare = Object.hasOwn(input ?? {}, "cloudflare");
  fields(input, [
    "organization",
    "month",
    "plan",
    "term",
    "reference",
    "observed",
    "cost_cents",
    "explanations",
    ...(hasCloudflare ? ["cloudflare"] : []),
  ]);
  if (
    input.organization !== report.organization ||
    input.month !== report.month ||
    !["builder", "team"].includes(input.plan) ||
    !["month", "year"].includes(input.term) ||
    typeof input.reference !== "string" ||
    !/^[a-zA-Z0-9._-]{1,100}$/.test(input.reference)
  )
    throw Error("Check evidence scope, price and source reference");
  fields(input.observed, dimensions);
  fields(input.cost_cents, categories);
  const cash = allocatedCash(input);
  const blockers = [];
  if (!report.ended) blockers.push("open_period");
  for (const key of [
    "reconstructed_inputs",
    "missing_sizes",
    "untimed_publications",
  ])
    if (amount(report[key])) blockers.push(key);
  if (report.sql_runs && amount(report.unmeasured_sql_runs))
    blockers.push("unmeasured_sql_runs");
  const variance = Object.fromEntries(
    dimensions.map((k) => [
      k,
      String(amount(input.observed[k]) - amount(report[k])),
    ]),
  );
  const changed = dimensions.filter((k) => variance[k] !== "0");
  const notes = input.explanations;
  if (!notes || typeof notes !== "object" || Array.isArray(notes))
    throw Error("Expected explanation map");
  for (const [k, v] of Object.entries(notes))
    if (
      !changed.includes(k) ||
      typeof v !== "string" ||
      !v.trim() ||
      v.length > 500
    )
      throw Error("Invalid variance explanation");
  for (const k of changed)
    if (!Object.hasOwn(notes, k)) blockers.push("unexplained_" + k);

  const plan = plans[input.plan];
  const projection = project([input]);
  return {
    version: 1,
    billable: false,
    currency: "USD",
    amount_due_cents: "0",
    lookup_key: plan.product + "_" + input.term,
    term_price_cents: String(plan[input.term]),
    ...projection,
    ...(hasCloudflare ? { cash } : {}),
    blockers,
    variance,
    ledger: report,
    evidence: input,
  };
}

function totalCost(input) {
  return categories.reduce((sum, k) => sum + amount(input.cost_cents[k]), 0n);
}

// Annualize each subscription in thousandths of a cent before summing.
// Monthly terms incur twelve processor fees, annual terms only one.
export function annualTotals(inputs) {
  let gross = 0n,
    processor = 0n,
    costs = 0n;
  for (const input of inputs) {
    costs += totalCost(input);
    if (input.plan === "free" && input.term === null) continue;
    const payments = input.term === "year" ? 1n : 12n;
    const price = BigInt(plans[input.plan][input.term]);
    gross += price * 1000n * payments;
    processor += (price * 36n + 30000n) * payments;
  }
  return { gross, processor, costs };
}

const marginTarget = (multiplier) => (multiplier === 1n ? 7000n : 5000n);

// Additional whole cents of recurring monthly spend allowed before either
// margin target fails. A negative balance is the minimum cost reduction.
export function costHeadroom(inputs) {
  const { gross, processor, costs } = annualTotals(inputs);
  if (!gross) return null;
  const limit = (multiplier) => {
    const budget =
      gross * (10000n - marginTarget(multiplier)) - processor * 10000n;
    const unit = 10000n * 12000n * multiplier;
    return budget >= 0n ? budget / unit : (budget - unit + 1n) / unit;
  };
  const base = limit(1n),
    stress = limit(2n);
  return String((base < stress ? base : stress) - costs);
}

export function project(inputs) {
  const { gross, processor, costs } = annualTotals(inputs);
  function model(multiplier) {
    const contribution = gross - processor - costs * 12000n * multiplier;
    const threshold = marginTarget(multiplier);
    return {
      monthly_contribution_cents: round(contribution, 12000n),
      margin_bps: gross ? round(contribution * 10000n, gross) : null,
      target_bps: String(threshold),
      meets_target: gross > 0n && contribution * 10000n >= threshold * gross,
    };
  }
  return {
    monthly_revenue_cents: round(gross, 12000n),
    estimated_monthly_fee_cents: round(processor, 12000n),
    allocated_monthly_cost_cents: String(costs),
    base: model(1n),
    double_cost: model(2n),
  };
}

const read = async (path) => JSON.parse(await readFile(path, "utf8"));

export async function verified(report, input, output) {
  const result = shadow(report, await read(input));
  if (result.blockers.length) throw Error("Resolve blockers before verifying");
  if (
    !isDeepStrictEqual(JSON.parse(JSON.stringify(result)), await read(output))
  )
    throw Error("Baseline differs from current ledger, pricing or evidence");
  return result;
}

export async function reconcile(report, filenames) {
  const [input, mode, output, directory, keyFile] = filenames;
  if (filenames.length === 1) return shadow(report, await read(input));
  if (
    !(filenames.length === 5 && mode === "export") &&
    (filenames.length !== 3 || !["close", "verify"].includes(mode))
  )
    throw Error("Use close, verify or export with matching arguments");
  let result;
  if (mode === "close") {
    result = shadow(report, await read(input));
    if (result.blockers.length) throw Error("Resolve blockers before closing");
    await writeFile(output, JSON.stringify(result, null, 2) + "\n", {
      flag: "wx",
      mode: 0o600,
    });
  } else {
    result = await verified(report, input, output);
  }
  if (mode === "export") {
    const { publishMonth } = await import("./warehouse.mjs");
    return {
      operation: mode,
      billable: false,
      ...(await publishMonth(result, directory, keyFile)),
    };
  }
  return {
    operation: mode,
    organization: report.organization,
    month: report.month,
    billable: false,
    matched: true,
  };
}
