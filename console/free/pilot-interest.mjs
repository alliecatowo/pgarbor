// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import plans from "../lib/plans.json" with { type: "json" };

const fields = "version,plan,term,cents,workflow,updated";
const empty = (status) => new Response(null, { status });
const reply = (interest) =>
  Response.json(
    { interest: interest ?? null },
    { headers: { "cache-control": "private, no-store" } },
  );

export async function pilotInterest(request, db, owner) {
  if (request.method === "GET") {
    return reply(
      await db
        .prepare("SELECT " + fields + " FROM pilot_interest WHERE owner=?")
        .bind(owner)
        .first(),
    );
  }
  if (request.method !== "POST") return empty(405);
  if (request.headers.get("content-type") !== "application/json")
    return empty(415);
  const data = await request.json().catch(() => null);
  if (!data || typeof data !== "object" || Array.isArray(data))
    return empty(400);
  const { version, plan, term, cents, workflow } = data;
  if (
    version !== null &&
    (typeof version !== "string" || !/^[a-f0-9-]{36}$/.test(version))
  )
    return empty(400);
  const keys = Object.keys(data).sort().join(",");
  if (data.action === "withdraw" && version && keys === "action,version") {
    const row = await db
      .prepare(
        "DELETE FROM pilot_interest WHERE owner=? AND version=? RETURNING version",
      )
      .bind(owner, version)
      .first();
    return row ? reply(null) : empty(409);
  }
  if (
    keys !== "action,cents,plan,term,version,workflow" ||
    data.action !== "save" ||
    !["builder", "team"].includes(plan) ||
    !["month", "year"].includes(term) ||
    !["previews", "agents", "recovery", "teams"].includes(workflow)
  )
    return empty(400);
  if (plans[plan][term] !== cents) return empty(409);
  const values = [crypto.randomUUID(), plan, term, cents, workflow, owner];
  const row = await (
    version === null
      ? db
          .prepare(
            "INSERT INTO pilot_interest(version,plan,term,cents,workflow,owner) VALUES(?,?,?,?,?,?) ON CONFLICT(owner) DO NOTHING RETURNING " +
              fields,
          )
          .bind(...values)
      : db
          .prepare(
            "UPDATE pilot_interest SET version=?,plan=?,term=?,cents=?,workflow=?,updated=unixepoch() WHERE owner=? AND version=? RETURNING " +
              fields,
          )
          .bind(...values, version)
  ).first();
  return row ? reply(row) : empty(409);
}
