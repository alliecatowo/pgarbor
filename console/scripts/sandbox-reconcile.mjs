// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { isDeepStrictEqual } from "node:util";
import { pathToFileURL } from "node:url";
import { controlPool } from "../lib/auth.ts";
import { directoryForHosts } from "../lib/tenants.ts";
import { scope, subscriptionState } from "../lib/sandbox-events.ts";

// Never enumerate a shared account. Use the signed-in test profile only.
// Keep database credentials, webhook secrets, CLI output and errors private.
function retrieve(id) {
  const { HOME, PATH } = process.env;
  return JSON.parse(
    execFileSync(
      "stripe",
      ["subscriptions", "retrieve", id, "--color", "off"],
      {
        env: { HOME, PATH },
        stdio: ["ignore", "pipe", "pipe"],
        encoding: "utf8",
        timeout: 20000,
      },
    ),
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

export async function compareBinding(db, binding, read = retrieve) {
  const rows = await latest(db, binding);
  if (!rows.length) return { result: "no_event" };
  if (rows.length !== 1) return { result: "ambiguous" };
  const local = rows[0];
  let remote;
  try {
    remote = subscriptionState(await read(binding.subscription), binding);
  } catch {
    return { result: "lookup_failed" };
  }
  if (!remote) return { result: "invalid_subscription" };
  if (!isDeepStrictEqual(rows, await latest(db, binding)))
    return { result: "changed_during_check" };
  const differences = ["plan", "term", "status", "ending"].filter(
    (key) => local[key] !== remote[key],
  );
  return {
    result: differences.length ? "drift" : "match",
    eventCreated: local.created_at,
    differences,
  };
}

export async function reconcile(tenants, read = retrieve) {
  const checks = [];
  let tenantIndex = 0;
  for (const tenant of tenants.values()) {
    tenantIndex++;
    if (tenant.settings.PGARBOR_STRIPE_SANDBOX === undefined) continue;
    if (!tenant.bound || !tenant.sandbox) throw Error();
    const db = controlPool(tenant);
    try {
      for (const [i, binding] of tenant.sandbox.bindings.entries()) {
        const check = await compareBinding(db, binding, read);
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

export async function report(tenants) {
  const result = await reconcile(tenants);
  console.log(JSON.stringify(result));
  if (!result.ok) process.exitCode = 1;
}
if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  try {
    if (process.argv.length !== 2) throw Error();
    await report(directoryForHosts(process.env.PGARBOR_TENANTS));
  } catch {
    console.error(
      "Cannot reconcile sandbox subscriptions. Check tenant bindings, sandbox configuration and migration 018.",
    );
    process.exitCode = 1;
  }
}
