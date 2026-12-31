// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { checkPayments } from "./sandbox-payments.mjs";
import { invoiceCheck, cycleCheck } from "./sandbox-invoice.mjs";
import { execFileSync } from "node:child_process";
import { isDeepStrictEqual } from "node:util";
import { pathToFileURL } from "node:url";
import { controlPool } from "../lib/auth.ts";
import { directoryForHosts } from "../lib/tenants.ts";
import { scope, subscriptionState } from "../lib/sandbox-events.ts";

// Never enumerate a shared account. Use the signed-in test profile only.
// Keep database credentials, webhook secrets, CLI output and errors private.
function retrieve(id, invoices) {
  return stripe([
    "subscriptions",
    "retrieve",
    id,
    "--color",
    "off",
    ...(invoices
      ? ["--expand", "latest_invoice", "--stripe-version", "2026-12-16.endive"]
      : []),
  ]);
}
function listInvoices(binding) {
  return stripe([
    "invoices",
    "list",
    "--customer",
    binding.customer,
    "--subscription",
    binding.subscription,
    "--limit",
    "100",
    "--color",
    "off",
    "--stripe-version",
    "2026-12-16.endive",
  ]);
}
function paymentList(id) {
  return stripe([
    "invoice_payments",
    "list",
    "--invoice",
    id,
    "--limit",
    "2",
    "--expand",
    "data.payment.payment_intent.latest_charge",
    "--color",
    "off",
    "--stripe-version",
    "2026-12-16.endive",
  ]);
}
function refundList(id) {
  return stripe([
    "refunds",
    "list",
    "--charge",
    id,
    "--limit",
    "1",
    "--color",
    "off",
    "--stripe-version",
    "2026-12-16.endive",
  ]);
}
function balanceTransaction(id) {
  return stripe([
    "balance_transactions",
    "retrieve",
    id,
    "--color",
    "off",
    "--stripe-version",
    "2026-12-16.endive",
  ]);
}
function stripe(args) {
  const { HOME, PATH } = process.env;
  return JSON.parse(
    execFileSync("stripe", args, {
      env: { HOME, PATH },
      stdio: ["ignore", "pipe", "pipe"],
      encoding: "utf8",
      timeout: 20000,
    }),
  );
}

async function latest(db, binding) {
  // Delivery order cannot resolve conflicting events created in one second.
  const { rows } = await db.query(
    `SELECT DISTINCT created_at,plan,term,status,cancel_at_period_end AS ending
  FROM (SELECT created_at,plan,term,status,cancel_at_period_end
    FROM public.pga_sandbox_events
    WHERE organization=$1 AND binding=$2
    ORDER BY created_at DESC FETCH FIRST 1 ROW WITH TIES) newest
  LIMIT 2`,
    [binding.organization, scope(binding)],
  );
  return rows;
}

export async function compareBinding(
  db,
  binding,
  read = retrieve,
  invoices = false,
  list = listInvoices,
) {
  const rows = await latest(db, binding);
  if (!rows.length) return { result: "no_event" };
  if (rows.length !== 1) return { result: "ambiguous" };
  const local = rows[0];
  let remote, subscription;
  try {
    subscription = await read(binding.subscription, invoices);
    remote = subscriptionState(subscription, binding);
  } catch {
    return { result: "lookup_failed" };
  }
  if (!remote) return { result: "invalid_subscription" };

  const differences = ["plan", "term", "status", "ending"].filter(
    (key) => local[key] !== remote[key],
  );
  let checked;
  if (invoices && !differences.length) {
    try {
      const payments = invoices === "payments" || invoices === "balances";
      if (invoices === "cycles" || payments) {
        const history = await list(binding);
        checked = cycleCheck(subscription, remote, history);
        if (payments && checked.result === "match") {
          checked = await checkPayments(
            binding.customer,
            history,
            checked,
            paymentList,
            refundList,
            invoices === "balances" ? balanceTransaction : undefined,
          );
        }
      } else checked = invoiceCheck(subscription, remote);
    } catch {
      return { result: "lookup_failed" };
    }
  }
  if (!isDeepStrictEqual(rows, await latest(db, binding)))
    return { result: "changed_during_check" };
  return {
    result: differences.length ? "drift" : "match",
    ...checked,
    eventCreated: local.created_at,
    differences,
  };
}

export async function reconcile(tenants, read = retrieve, invoices = false) {
  const checks = [];
  let tenantIndex = 0;
  for (const tenant of tenants.values()) {
    tenantIndex++;
    if (tenant.settings.PGARBOR_STRIPE_SANDBOX === undefined) continue;
    if (!tenant.bound || !tenant.sandbox) throw Error();
    const db = controlPool(tenant);
    try {
      for (const [i, binding] of tenant.sandbox.bindings.entries()) {
        const check = await compareBinding(db, binding, read, invoices);
        checks.push({ tenant: tenantIndex, binding: i + 1, ...check });
      }
    } finally {
      await db.end();
    }
  }
  if (!checks.length) throw Error();
  return {
    checkedAt: new Date().toISOString(),
    ok: checks.every((c) => c.result === "match"),
    checks,
  };
}

export function modeFor(command) {
  switch (command) {
    case "reconcile-sandbox":
      return false;
    case "reconcile-invoices":
      return true;
    case "reconcile-cycles":
      return "cycles";
    case "reconcile-payments":
      return "payments";
    case "reconcile-balances":
      return "balances";
    default:
      throw Error("Unknown reconciliation mode");
  }
}

export async function report(tenants, invoices = false) {
  const result = await reconcile(tenants, retrieve, invoices);
  console.log(JSON.stringify(result));
  if (!result.ok) process.exitCode = 1;
}
if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  try {
    const invoices = modeFor(process.argv[2] ?? "reconcile-sandbox");
    if (process.argv.length !== (invoices ? 3 : 2)) throw Error();
    await report(directoryForHosts(process.env.PGARBOR_TENANTS), invoices);
  } catch {
    console.error(
      "Cannot reconcile sandbox subscriptions. Check tenant bindings, sandbox configuration and migration 018.",
    );
    process.exitCode = 1;
  }
}
