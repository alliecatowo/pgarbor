// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { readFile, writeFile } from "node:fs/promises";
import { dirname, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";
import { closedUsage, hostedShadow } from "./hosted-shadow.mjs";
import { settlement, StatementMismatch } from "./portfolio.mjs";
import {
  unallocated,
  allocateUsage,
  sensitivity,
} from "./hosted-allocation.mjs";
import {
  allocatedCash,
  amount,
  costHeadroom,
  fields,
  project,
} from "./shadow.mjs";

const json = async (path) => JSON.parse(await readFile(path, "utf8"));
const label = (value) =>
  typeof value === "string" && /^[A-Za-z0-9._-]{1,100}$/.test(value);
class Incomplete extends Error {}

async function reconcile(path, mode = "report", baseline, now = Date.now()) {
  if (
    !path ||
    !(
      (["report", "gate"].includes(mode) && baseline === undefined) ||
      (["close", "verify"].includes(mode) && baseline)
    )
  )
    throw Error(
      "Usage: mise run hosted-portfolio manifest.json [report|gate|close FILE|verify FILE]",
    );
  const manifest = await json(path);
  const automatic = manifest?.allocation_policy === "usage-v1";
  fields(manifest, [
    ...(automatic ? ["allocation_policy"] : []),
    "reference",
    "month",
    "accounts",
    "cloudflare",
    "cost_cents",
  ]);
  const { reference, month, accounts, cloudflare } = manifest;
  if (!label(reference) || !Array.isArray(accounts) || !accounts.length)
    throw Error("Invalid portfolio scope");
  const load = (file) => {
    if (typeof file !== "string" || !file.trim())
      throw Error("Expected a file path");
    return resolve(dirname(path), file);
  };
  const ids = new Set(),
    refs = new Set(),
    records = [];
  for (const [i, account] of accounts.entries()) {
    if (!automatic) fields(account, ["evidence", "usage"]);
    if (
      !Array.isArray(account.usage) ||
      account.usage.length < 1 ||
      account.usage.length > 31
    )
      throw Error("Supply 1 to 31 usage files per account");
    const evidence = automatic
      ? unallocated(account, month)
      : await json(load(account.evidence));
    if (evidence?.month !== month)
      throw Error("Allocation month differs from statement");
    if (ids.has(evidence.report_id) || refs.has(evidence.reference))
      throw Error("Duplicate account or allocation reference");
    ids.add(evidence.report_id);
    refs.add(evidence.reference);
    const csv = await Promise.all(
      account.usage.map((file) => readFile(load(file), "utf8")),
    );
    const report = hostedShadow(evidence, csv, now);
    if (report.blockers.length)
      throw new Incomplete(
        "Account " + (i + 1) + " blocked by " + report.blockers.join(", "),
      );
    // Close the day-level evidence too. Monthly totals can mask offsetting changes.
    const days = closedUsage(csv, now).rows.filter((row) =>
      row.day_utc.startsWith(month + "-"),
    );
    records.push({ evidence, report, days });
  }
  records.sort((a, b) =>
    a.evidence.report_id < b.evidence.report_id ? -1 : 1,
  );
  if (automatic) {
    allocateUsage(records, manifest);
    for (const row of records) {
      // Only the cash and margin projections depend on the allocation.
      row.report = {
        ...row.report,
        ...project([row.evidence]),
        cash: allocatedCash(row.evidence),
      };
    }
  }
  const inputs = records.map((r) => r.evidence);
  const totals = settlement(inputs, cloudflare);
  const categories = ["compute", "storage", "transfer", "shared", "support"];
  fields(manifest.cost_cents, categories);
  const byCategory = (members) =>
    Object.fromEntries(
      categories.map((key) => [
        key,
        String(
          members.reduce(
            (sum, input) => sum + amount(input.cost_cents[key]),
            0n,
          ),
        ),
      ]),
    );
  const allocated = byCategory(inputs);
  const mismatch = categories.filter(
    (key) => amount(manifest.cost_cents[key]) !== BigInt(allocated[key]),
  );
  if (mismatch.length)
    throw new StatementMismatch(
      "Total cost allocation mismatch in " + mismatch.join(", "),
    );
  const mix = {};
  for (const plan of ["free", "builder", "team"]) {
    const members = inputs.filter((input) => input.plan === plan);
    if (members.length)
      mix[plan] = {
        accounts: members.length,
        annual_subscriptions: members.filter((input) => input.term === "year")
          .length,
        ...(automatic ? { cost_cents: byCategory(members) } : {}),
        ...project(members),
      };
  }
  const summary = {
    format: "pgarbor-hosted-portfolio-v1",
    ...(automatic
      ? {
          allocation_policy: manifest.allocation_policy,
          sensitivity: sensitivity(inputs, mix.free),
        }
      : {}),
    reference,
    month,
    accounts: inputs.length,
    cost_cents: manifest.cost_cents,
    mix,
    ...totals,
    monthly_cost_headroom_cents: costHeadroom(inputs),
    meets_margin_targets:
      totals.base.meets_target && totals.double_cost.meets_target,
  };
  const snapshot = { summary, cloudflare, records };
  if (mode === "close") {
    await writeFile(baseline, JSON.stringify(snapshot, null, 2) + "\n", {
      flag: "wx",
      mode: 0o600,
    });
  } else if (
    mode === "verify" &&
    !isDeepStrictEqual(snapshot, await json(baseline))
  ) {
    throw new Incomplete(
      "Baseline differs from current usage, allocations, pricing or statement",
    );
  }
  return { summary, inputs };
}

// Reuse the exact in-memory allocations compared against the closed baseline.
// The public report must never include the private account evidence.
export async function hostedPortfolio(path, mode = "report", baseline, now) {
  const { summary } = await reconcile(path, mode, baseline, now);
  return { operation: mode, ...summary };
}

export async function verifiedPortfolio(path, baseline, now) {
  return reconcile(path, "verify", baseline, now);
}
if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  try {
    const [path, mode, baseline, ...extra] = process.argv.slice(2);
    if (extra.length) throw Error("Unexpected arguments");
    const report = await hostedPortfolio(path, mode, baseline);
    console.log(JSON.stringify(report, null, 2));
    if (mode === "gate" && !report.meets_margin_targets) process.exitCode = 1;
  } catch (error) {
    console.error(
      error instanceof SyntaxError || error.code || error instanceof TypeError
        ? "Could not read inputs or create a new baseline"
        : error.message,
    );
    process.exitCode =
      error instanceof Incomplete || error instanceof StatementMismatch ? 1 : 2;
  }
}
