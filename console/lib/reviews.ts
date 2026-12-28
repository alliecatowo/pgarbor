// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash, randomUUID } from "node:crypto";
import type { Pool, PoolClient } from "pg";
import { access, projectEnabled, organizationPaused } from "./projects.ts";

import {
  matchesMigration,
  numeric,
  resolve,
  type Rule,
  type Pin,
} from "./review-github.ts";
type Actor = { organizationId: string; userId: string };
const headers = { "Cache-Control": "private, no-store", Vary: "Cookie" };
const fail = (message: string, status = 404) =>
  Response.json({ message }, { status, headers });
const missing = () =>
  fail("Review unavailable. Check your active organization and team access.");
const uuid = /^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/;
export function policy(
  team: string,
  organization: string,
  settings: Record<string, string | undefined> = process.env,
) {
  const rules = new Map<string, Rule & { migration_paths: string[] }>();
  try {
    const config = JSON.parse(settings.PGARBOR_REVIEW_REPOS || "[]");
    if (!Array.isArray(config)) return rules;
    for (const r of config) {
      if (r?.team !== team || r.organization !== organization) continue;
      const {
        repository,
        repository_id,
        repository_owner_id,
        installation_id,
        migration_paths = [],
      } = r;
      if (
        typeof repository !== "string" ||
        !/^[-a-z0-9]+\/[a-z0-9_-][a-z0-9_.-]*$/.test(repository) ||
        rules.has(repository) ||
        !Array.isArray(migration_paths) ||
        migration_paths.length > 20 ||
        new Set(migration_paths).size !== migration_paths.length ||
        !migration_paths.every(
          (path: unknown) =>
            typeof path === "string" &&
            path.length <= 240 &&
            path.endsWith(".sql") &&
            path
              .split("/")
              .every((part) => /^[a-zA-Z0-9_-][a-zA-Z0-9_.-]*$/.test(part)),
        ) ||
        (installation_id !== undefined && !numeric(installation_id)) ||
        ![repository_id, repository_owner_id].every(numeric)
      )
        return new Map<string, Rule & { migration_paths: string[] }>();
      rules.set(repository, {
        repository,
        repository_id,
        repository_owner_id,
        installation_id,
        migration_paths,
      });
    }
  } catch {
    rules.clear();
  }
  return rules;
}

export function allowedPin(pin: Pin, rules: ReturnType<typeof policy>) {
  const rule = rules.get(pin?.repository);
  return (
    rule &&
    rule.repository_id === pin.repository_id &&
    rule.repository_owner_id === pin.repository_owner_id &&
    rule.installation_id === pin.installation_id &&
    (!pin.migration || rule.migration_paths.includes(pin.migration.path)) &&
    Number.isSafeInteger(pin.number) &&
    pin.number > 0 &&
    pin.number < 1e9 &&
    typeof pin.sha === "string" &&
    /^[a-f0-9]{40}$/.test(pin.sha)
  );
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
export async function reviews(
  pool: Pool,
  team: string,
  actor: Actor,
  request: Request,
  origin: string,
  lookup = fetch,
  settings: Record<string, string | undefined> = process.env,
) {
  if (
    !team ||
    !(await projectEnabled(pool, team, actor.organizationId, settings))
  )
    return missing();
  const rules = policy(team, actor.organizationId, settings);
  if (!rules.size || !(await permitted(pool, team, actor))) return missing();
  // Skip remote work while paused. Check again under lock after GitHub returns.
  if (
    (
      await pool.query("SELECT WHERE public.pga_project_paused($1)", [
        actor.organizationId,
      ])
    ).rowCount
  )
    return missing();
  const select =
    "SELECT r.id,r.project,r.creator,r.pins,r.expires,p.name,octet_length(r.migration_sql) AS script_bytes FROM pga_reviews r JOIN pga_projects p ON p.team=r.team AND p.id=r.project WHERE r.team=$1 AND r.expires>clock_timestamp()";
  const allowed = (pin: Pin) => allowedPin(pin, rules);
  if (request.method === "GET") {
    const rows = (await pool.query(select + " ORDER BY r.expires DESC", [team]))
      .rows;
    return Response.json(
      {
        repositories: [...rules.keys()],
        migrationSources: [...rules.values()].flatMap((rule) =>
          rule.migration_paths.map((path) => ({
            repository: rule.repository,
            path,
          })),
        ),
        appRepositories: [...rules.values()]
          .filter((rule) => rule.installation_id)
          .map((rule) => rule.repository),
        reviews: rows
          .filter((r) => r.pins.every(allowed))
          .map(({ id, name, pins, expires, script_bytes }) => ({
            scriptBytes: script_bytes,
            id,
            name,
            pins: pins.map(({ repository, number, sha, migration }: Pin) => ({
              migration,
              repository,
              number,
              sha,
            })),
            expires,
          })),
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
      if (size > 70 * 1024) {
        await reader.cancel();
        return fail("Request too large.", 413);
      }
      chunks.push(value);
    }
  let body;
  try {
    body = JSON.parse(
      new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks)),
    );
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
  const script = body.migration;
  if (
    script !== undefined &&
    (!create ||
      typeof script !== "string" ||
      !script.trim() ||
      script.includes("\0") ||
      !script.isWellFormed() ||
      Buffer.byteLength(script) > 32768)
  )
    return fail("Provide a UTF-8 migration up to 32 KiB.", 400);
  const source = body.migrationSource;
  if (
    source !== undefined &&
    (!create ||
      !script ||
      typeof source !== "string" ||
      script.startsWith("\uFEFF"))
  )
    return fail(
      "Choose a UTF-8 SQL file without a byte order mark to verify.",
      400,
    );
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
      const { migration_paths, ...repository } = rule;
      const path = migration_paths.find((path) => source === ref + ":" + path);
      const pin: Pin = { ...repository, number: Number(parts[2]), sha: "" };
      if (path)
        pin.migration = {
          path,
          sqlSha256: createHash("sha256").update(script).digest("hex"),
        };
      pins.push(pin);
    }
    if (source !== undefined && !pins.some((p) => p.migration))
      return fail(
        "Select an approved SQL file from one of these pull requests.",
        400,
      );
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
      const results = await Promise.all(
        pins.map((p) => resolve(p, lookup, settings)),
      );
      changed = results.includes(null);
      if (changed && create)
        return fail(
          "Use open pull requests from branches in the approved repository.",
          409,
        );
      if (!changed) pins = results as Pin[];
      const selected = pins.find((p) => p.migration);
      if (create && selected?.migration) {
        if (
          !(await matchesMigration(
            selected,
            selected.migration.path,
            script,
            lookup,
            settings,
          ))
        )
          return fail(
            "The uploaded SQL differs from the pinned file. Check the revision and line endings.",
            409,
          );
        if (!(await resolve(selected, lookup, settings)))
          return fail(
            "The pull request changed during verification. Try again.",
            409,
          );
      }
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
    await db.query("BEGIN ISOLATION LEVEL READ COMMITTED");
    if (!(await permitted(db, team, actor, true))) return missing();
    if (await organizationPaused(db, actor.organizationId)) return missing();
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
        "INSERT INTO pga_reviews(id,team,project,creator,pins,migration_sql) VALUES($1,$2,$3,$4,$5,$6)",
        [id, team, project, actor.userId, JSON.stringify(pins), script ?? null],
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
      if (body.includeMigration === true && row.script_bytes) {
        const { migration_sql } = (
          await db.query(
            "SELECT migration_sql FROM pga_reviews WHERE team=$1 AND id=$2",
            [team, id],
          )
        ).rows[0];
        const matched: Pin | undefined = row.pins.find((p: Pin) => p.migration);
        if (
          matched?.migration &&
          createHash("sha256").update(migration_sql).digest("hex") !==
            matched.migration.sqlSha256
        )
          return fail(
            "The attachment no longer matches the verified file.",
            409,
          );
        const bundle = new FormData();
        bundle.set("snapshot", new Blob([image]), "snapshot.pga");
        bundle.set(
          "migration",
          new Blob([migration_sql], { type: "text/plain;charset=utf-8" }),
          "migration.sql",
        );
        response = new Response(bundle, { headers });
      } else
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
