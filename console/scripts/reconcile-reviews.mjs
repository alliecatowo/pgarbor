// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { pathToFileURL } from "node:url";
import { controlPool } from "../lib/auth.ts";
import { directoryForHosts } from "../lib/tenants.ts";
import { projectEnabled, organizationPaused } from "../lib/projects.ts";
import { allowedPin, policy } from "../lib/reviews.ts";
import { inspectPull } from "../lib/review-github.ts";

async function retire(pool, team, org, settings, stale) {
  const db = await pool.connect();
  try {
    await db.query("BEGIN ISOLATION LEVEL READ COMMITTED");
    if (
      (await organizationPaused(db, org)) ||
      !(await projectEnabled(db, team, org, settings))
    )
      throw Error();
    // Compare the exact snapshot we checked. A concurrent webhook, operator
    // or expiry sweep can remove a row first without duplicating its event.
    const result = await db.query(
      `WITH retired AS (
        DELETE FROM public.pga_reviews r
        USING jsonb_to_recordset($1::jsonb) AS candidate(id uuid, pins jsonb)
        WHERE r.team=$2 AND r.id=candidate.id AND r.pins=candidate.pins
          AND r.expires>clock_timestamp()
          AND EXISTS (SELECT FROM public.team WHERE id=$2 AND "organizationId"=$3)
        RETURNING r.team,r.project
      ) INSERT INTO public.pga_events(team,project,actor,action)
        SELECT team,project,'review-reconciler','review-stale' FROM retired`,
      [JSON.stringify(stale), team, org],
    );
    await db.query("COMMIT");
    return result.rowCount;
  } catch (error) {
    await db.query("ROLLBACK");
    throw error;
  } finally {
    db.release();
  }
}

export async function reconcileReviews(
  pool,
  settings,
  team,
  apply = false,
  lookup = fetch,
) {
  if (settings.PGARBOR_EXPORT_ONLY === "1") throw Error();
  const {
    rows: [scope],
  } = await pool.query(
    `SELECT "organizationId" AS org FROM public.team
     WHERE id=$1 AND NOT public.pga_project_paused("organizationId")`,
    [team],
  );
  if (!scope || !(await projectEnabled(pool, team, scope.org, settings)))
    throw Error();
  const rules = policy(team, scope.org, settings);
  if (!rules.size) throw Error();
  const { rows } = await pool.query(
    "SELECT id,pins FROM public.pga_reviews WHERE team=$1 AND expires>now() ORDER BY id LIMIT 6",
    [team],
  );
  if (rows.length > 5) throw Error();
  const heads = new Map();
  const stale = [];
  let unresolved = 0;
  for (const row of rows) {
    if (!row.pins.every((pin) => allowedPin(pin, rules))) {
      unresolved++;
      continue;
    }
    let changed = false,
      unknown = false;
    for (const pin of row.pins) {
      const key = pin.repository + "#" + pin.number;
      if (!heads.has(key)) {
        // Single team, single policy. Share results only within this run.
        const current = await inspectPull(pin, lookup, settings).catch(
          () => null,
        );
        heads.set(key, current);
      }
      const head = heads.get(key);
      if (!head) unknown = true;
      else if (!head.open || head.sha !== pin.sha) changed = true;
    }
    if (unknown) unresolved++;
    else if (changed) stale.push(row);
  }
  const retired =
    apply && stale.length
      ? await retire(pool, team, scope.org, settings, stale)
      : 0;
  return {
    apply,
    reviews: rows.length,
    pulls: heads.size,
    stale: stale.length,
    unresolved,
    retired,
  };
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  try {
    const [host, team, option] = process.argv.slice(2);
    if (
      !team ||
      process.argv.length > 5 ||
      (option !== undefined && option !== "--apply")
    )
      throw Error();
    const tenant = directoryForHosts(process.env.PGARBOR_TENANTS).get(host);
    if (!tenant?.bound) throw Error();
    const pool = controlPool(tenant);
    try {
      const result = await reconcileReviews(
        pool,
        tenant.settings,
        team,
        option === "--apply",
      );
      console.log(JSON.stringify(result));
      if (result.unresolved || result.stale !== result.retired)
        process.exitCode = 1;
    } finally {
      await pool.end();
    }
  } catch {
    console.error(
      "Cannot reconcile reviews. Check the tenant binding, team access, pause state and review configuration.",
    );
    process.exitCode = 1;
  }
}
