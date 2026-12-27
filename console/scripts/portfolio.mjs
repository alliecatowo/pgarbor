// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { isAbsolute } from "node:path";
import { amount, fields, project, verified } from "./shadow.mjs";

const resources = ["compute", "storage", "transfer", "shared"];

export async function portfolio(manifest, readLedger) {
  fields(manifest, ["month", "reference", "cloudflare", "accounts"]);
  const { month, reference, cloudflare, accounts } = manifest;
  if (
    typeof month !== "string" ||
    !/^[1-9]\d{3}-(0[1-9]|1[0-2])$/.test(month) ||
    typeof reference !== "string" ||
    !/^[a-zA-Z0-9._-]{1,100}$/.test(reference) ||
    !Array.isArray(accounts) ||
    !accounts.length
  )
    throw Error("Invalid portfolio scope");
  fields(cloudflare, ["cost_cents", "applied_credit_cents"]);
  fields(cloudflare.cost_cents, resources);
  const organizations = new Set();
  const totals = { compute: 0n, storage: 0n, transfer: 0n, shared: 0n };
  let credit = 0n;
  const inputs = [];
  for (const account of accounts) {
    fields(account, ["organization", "evidence", "baseline"]);
    const { organization, evidence, baseline } = account;
    if (
      typeof organization !== "string" ||
      !organization.trim() ||
      !isAbsolute(evidence) ||
      !isAbsolute(baseline)
    )
      throw Error("Invalid account");
    if (organizations.has(organization)) throw Error("Duplicate organization");
    organizations.add(organization);
    const report = await readLedger(organization, month);
    const result = await verified(report, evidence, baseline);
    inputs.push(result.evidence);
    if (result.cash) {
      for (const key of resources)
        totals[key] += amount(result.evidence.cloudflare.cost_cents[key]);
      credit += amount(result.cash.cloudflare_credit_cents);
    }
  }
  const mismatches = resources.filter(
    (k) => totals[k] !== amount(cloudflare.cost_cents[k]),
  );
  if (credit !== amount(cloudflare.applied_credit_cents))
    mismatches.push("applied_credit_cents");
  if (mismatches.length)
    throw new StatementMismatch(
      "Cloudflare allocation mismatch in " + mismatches.join(", "),
    );
  const gross = Object.values(totals).reduce((a, b) => a + b, 0n);
  const projection = project(inputs);
  return {
    version: 1,
    month,
    reference,
    organizations: inputs.length,
    billable: false,
    currency: "USD",
    amount_due_cents: "0",
    ...projection,
    cash: {
      cloudflare_gross_cents: String(gross),
      cloudflare_credit_cents: String(credit),
      cloudflare_net_cents: String(gross - credit),
      allocated_monthly_cost_after_credit_cents: String(
        BigInt(projection.allocated_monthly_cost_cents) - credit,
      ),
    },
  };
}

export class StatementMismatch extends Error {}
