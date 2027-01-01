// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { readFile } from "node:fs/promises";
import { pathToFileURL } from "node:url";
import { verifiedPortfolio } from "./hosted-portfolio.mjs";
import { amount, annualTotals, fields, round } from "./shadow.mjs";

// 12 months x 10,000 basis points. One monthly cent equals 120,000 units.
// This also represents annual thousandths of a cent exactly (multiply by 10).
const unit = 120000n;

export async function economics(manifest, baseline, scenario, now) {
  const { summary, inputs } = await verifiedPortfolio(manifest, baseline, now);
  fields(scenario, [
    "cohort_copies",
    "monthly_fixed_cents",
    "acquisition_cents",
    "monthly_churn_bps",
    "annual_nonrenewal_bps",
  ]);
  const copies = amount(scenario.cohort_copies);
  const fixed = amount(scenario.monthly_fixed_cents) * unit;
  const cac = amount(scenario.acquisition_cents);
  const churn = amount(scenario.monthly_churn_bps),
    lapse = amount(scenario.annual_nonrenewal_bps);
  if (copies === 0n || churn > 10000n || lapse > 10000n)
    throw Error("Invalid scale or attrition rate");
  const monthly = BigInt(inputs.filter((i) => i.term === "month").length);
  const annual = BigInt(inputs.filter((i) => i.term === "year").length);
  const paid = monthly + annual;
  const free = BigInt(inputs.length) - paid;
  const { gross, processor, costs } = annualTotals(inputs);
  const replacements = monthly * churn * 12n + annual * lapse;
  const spend = cac * replacements;
  function model(multiplier) {
    const contribution = (gross - processor) * 10n - costs * unit * multiplier;
    const retained = contribution - spend;
    const beforeAcquisition = contribution * copies - fixed;
    const surplus = retained * copies - fixed;
    // Require at least one cohort and positive contribution after replacements.
    const needed =
      retained > 0n && paid > 0n
        ? fixed === 0n
          ? 1n
          : (fixed + retained - 1n) / retained
        : null;
    return {
      monthly_direct_contribution_cents: round(contribution * copies, unit),
      monthly_surplus_cents: round(surplus, unit),
      covers_costs: needed !== null && surplus >= 0n,
      break_even:
        needed === null
          ? null
          : {
              cohort_copies: String(needed),
              paid_accounts: String(paid * needed),
              free_accounts: String(free * needed),
            },
      // Floor budgets, including fractional cents, before comparing whole-cent spend.
      max_replacement_cac_cents:
        replacements && beforeAcquisition >= 0n
          ? String(beforeAcquisition / (replacements * copies))
          : null,
      simple_three_month_cac_cents:
        paid && contribution > 0n
          ? String((3n * contribution) / (paid * unit))
          : null,
    };
  }
  const base = model(1n),
    double_cost = model(2n);
  return {
    format: "pgarbor-hosted-economics-v1",
    month: summary.month,
    billable: false,
    amount_due_cents: "0",
    assumptions: scenario,
    paid_accounts: String(paid * copies),
    free_accounts: String(free * copies),
    monthly_revenue_cents: round(gross * 10n * copies, unit),
    monthly_replacement_spend_cents: round(spend * copies, unit),
    base,
    double_cost,
    blockers: [
      ...(!paid ? ["no_paid_accounts"] : []),
      ...(!summary.meets_margin_targets ? ["direct_margin"] : []),
      ...(!base.covers_costs ? ["base_cost_coverage"] : []),
      ...(!double_cost.covers_costs ? ["stress_cost_coverage"] : []),
      ...(base.simple_three_month_cac_cents === null ||
      cac > BigInt(base.simple_three_month_cac_cents)
        ? ["three_month_payback"]
        : []),
    ],
  };
}
if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  try {
    const [manifest, baseline, scenario, mode = "report", ...extra] =
      process.argv.slice(2);
    if (!scenario || !["report", "gate"].includes(mode) || extra.length)
      throw Error();
    const report = await economics(
      manifest,
      baseline,
      JSON.parse(await readFile(scenario, "utf8")),
    );
    console.log(JSON.stringify(report, null, 2));
    if (mode === "gate" && report.blockers.length) process.exitCode = 1;
  } catch {
    console.error(
      "Could not verify the closed month or scenario. Check hosted-portfolio verify and the assumptions file.",
    );
    process.exitCode = 2;
  }
}
