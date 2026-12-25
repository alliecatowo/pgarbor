// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { randomUUID } from "node:crypto";
import type { Pool, PoolClient } from "pg";
import { access } from "./projects.ts";

type Actor = { organizationId: string; userId: string };
type Rule = {
  repository: string;
  repository_id: string;
  repository_owner_id: string;
};
type Pin = Rule & { number: number; sha: string };
const headers = { "Cache-Control": "private, no-store", Vary: "Cookie" };
const fail = (message: string, status = 404) =>
  Response.json({ message }, { status, headers });
const missing = () =>
  fail("Review unavailable. Check your active organization and team access.");
const uuid = /^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/;
function policy(team: string, organization: string) {
  const rules = new Map<string, Rule>();
  try {
    const config = JSON.parse(process.env.PGARBOR_REVIEW_REPOS || "[]");
    if (!Array.isArray(config)) return rules;
    for (const r of config) {
      if (r?.team !== team || r.organization !== organization) continue;
      const { repository, repository_id, repository_owner_id } = r;
      if (
        typeof repository !== "string" ||
        !/^[-a-z0-9]+\/[a-z0-9_-][a-z0-9_.-]*$/.test(repository) ||
        rules.has(repository) ||
        ![repository_id, repository_owner_id].every(
          (id) => typeof id === "string" && /^[1-9]\d*$/.test(id),
        )
      )
        return new Map<string, Rule>();
      rules.set(repository, { repository, repository_id, repository_owner_id });
    }
  } catch {
    rules.clear();
  }
  return rules;
}

async function permitted(
  db: Pool | PoolClient,
  team: string,
  actor: Actor,
  lock = false,
) {
  const grant = await access(db, team, actor, lock);
  return grant?.role === "admin" || grant?.role === "owner";
}
async function resolve(pin: Pin, request: typeof fetch) {
  const res = await request(
    "https://api.github.com/repos/" + pin.repository + "/pulls/" + pin.number,
    {
      redirect: "error",
      cache: "no-store",
      signal: AbortSignal.timeout(5000),
      headers: {
        "User-Agent": "PGArbor-Reviews",
        Accept: "application/vnd.github+json",
      },
    },
  );
  if (!res.ok) throw Error("GitHub unavailable");
  const pull = await res.json();
  const repo = pull.base?.repo;
  if (
    pull.number !== pin.number ||
    pull.state !== "open" ||
    repo?.full_name?.toLowerCase() !== pin.repository ||
    String(repo.id) !== pin.repository_id ||
    String(repo.owner?.id) !== pin.repository_owner_id ||
    pull.head?.repo?.id !== repo.id ||
    !/^([0-9a-f]{40})$/.test(pull.head.sha) ||
    (pin.sha && pin.sha !== pull.head.sha)
  )
    return null;
  return { ...pin, sha: pull.head.sha };
}

export async function reviews(
  pool: Pool,
  team: string,
  actor: Actor,
  request: Request,
  origin: string,
  lookup = fetch,
) {
  if (!team || !process.env.PGARBOR_PROJECT_TEAMS?.split(/\s+/).includes(team))
    return missing();
  const rules = policy(team, actor.organizationId);
  if (!rules.size || !(await permitted(pool, team, actor))) return missing();
  const select =
    "SELECT r.*,p.name FROM pga_reviews r JOIN pga_projects p ON p.team=r.team AND p.id=r.project WHERE r.team=$1 AND r.expires>clock_timestamp()";
  function allowed(pin: Pin) {
    const rule = rules.get(pin.repository);
    return (
      rule &&
      rule.repository_id === pin.repository_id &&
      rule.repository_owner_id === pin.repository_owner_id
    );
  }
  if (request.method === "GET") {
    const rows = (await pool.query(select + " ORDER BY r.expires DESC", [team]))
      .rows;
    return Response.json(
      {
        repositories: [...rules.keys()],
        reviews: rows
          .filter((r) => r.pins.every(allowed))
          .map(({ id, name, pins, expires }) => ({ id, name, pins, expires })),
      },
      { headers },
    );
  }
  if (
    request.method !== "POST" ||
    request.headers.get("origin") !== origin ||
    request.headers.get("content-type") !== "application/json"
  )
    return fail("Use the console.", 403);
  const reader = request.body?.getReader();
  let size = 0;
  const chunks: Uint8Array[] = [];
  if (reader)
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      size += value.byteLength;
      if (size > 2048) {
        await reader.cancel();
        return fail("Request too large.", 413);
      }
      chunks.push(value);
    }
  let body;
  try {
    body = JSON.parse(Buffer.concat(chunks).toString());
  } catch {
    return fail("Invalid review request.", 400);
  }
  const action = body?.action;
  if (
    !["create", "open", "retire"].includes(action) ||
    typeof body.id !== "string" ||
    !uuid.test(body.id)
  )
    return fail("Invalid review request.", 400);
  const create = action === "create";
  const id = create ? randomUUID() : body.id;
  let project = body.id;
  let pins: Pin[] = [];
  if (create) {
    const refs = body.refs;
    if (
      !Array.isArray(refs) ||
      !refs.length ||
      refs.length > 5 ||
      new Set(refs).size !== refs.length
    )
      return fail("Choose one to five distinct pull requests.", 400);
    for (const ref of refs) {
      const parts =
        typeof ref === "string" && /^([^#]+)#([1-9]\d{0,8})$/.exec(ref);
      const rule = parts && rules.get(parts[1]);
      if (!rule) return fail("Use an approved repository and PR number.", 400);
      pins.push({ ...rule, number: Number(parts[2]), sha: "" });
    }
    if (
      !(
        await pool.query(
          "SELECT 1 FROM pga_projects WHERE team=$1 AND id=$2 AND template IN ('blank','orchard') AND status='ready'",
          [team, project],
        )
      ).rowCount
    )
      return missing();
  } else {
    const row = (await pool.query(select + " AND r.id=$2", [team, id])).rows[0];
    if (!row) return missing();
    project = row.project;
    pins = row.pins;
    if (
      action === "open" &&
      (!pins.every(allowed) ||
        !(await permitted(pool, team, { ...actor, userId: row.creator })))
    )
      return missing();
  }
  let changed = false;
  if (action !== "retire") {
    try {
      const results = await Promise.all(pins.map((p) => resolve(p, lookup)));
      changed = results.includes(null);
      if (changed && create)
        return fail(
          "Use open pull requests from branches in the approved repository.",
          409,
        );
      if (!changed) pins = results as Pin[];
    } catch {
      return fail(
        "GitHub could not verify every revision. Try again later.",
        503,
      );
    }
  }
  // Never hold a database lock across the GitHub round trip.
  const db = await pool.connect();
  let committed = false;
  try {
    await db.query("BEGIN");
    if (!(await permitted(db, team, actor, true))) return missing();
    const audit = (event: string) =>
      db.query(
        "INSERT INTO pga_events(team,project,actor,action) VALUES($1,$2,$3,$4)",
        [team, project, actor.userId, event],
      );
    let response: Response;
    if (create) {
      await db.query(
        "DELETE FROM pga_reviews WHERE team=$1 AND expires<=clock_timestamp()",
        [team],
      );
      if (
        (await db.query("SELECT 1 FROM pga_reviews WHERE team=$1", [team])).rows
          .length >= 5
      )
        return fail("Retire an existing review first.", 409);
      await db.query(
        "INSERT INTO pga_reviews(id,team,project,creator,pins) VALUES($1,$2,$3,$4,$5)",
        [id, team, project, actor.userId, JSON.stringify(pins)],
      );
      await audit("review-created");
      response = Response.json({ id }, { status: 201, headers });
    } else if (changed || action === "retire") {
      if (
        !(
          await db.query("DELETE FROM pga_reviews WHERE id=$1 AND team=$2", [
            id,
            team,
          ])
        ).rowCount
      )
        return missing();
      await audit(changed ? "review-stale" : "review-retired");
      response = changed
        ? fail("A PR changed or closed. This link has retired.", 410)
        : new Response(null, { status: 204, headers });
    } else {
      const row = (
        await db.query(select + " AND r.id=$2 FOR UPDATE OF r", [team, id])
      ).rows[0];
      if (
        !row ||
        !(await permitted(db, team, { ...actor, userId: row.creator }, true))
      )
        return missing();
      const { image } =
        (
          await db.query(
            "SELECT image FROM pga_projects WHERE team=$1 AND id=$2 AND status='ready'",
            [team, project],
          )
        ).rows[0] || {};
      if (!image) return missing();
      await audit("export");
      response = new Response(image, {
        headers: { ...headers, "Content-Type": "application/octet-stream" },
      });
    }
    await db.query("COMMIT");
    committed = true;
    return response;
  } finally {
    try {
      if (!committed) await db.query("ROLLBACK");
    } finally {
      db.release();
    }
  }
}
