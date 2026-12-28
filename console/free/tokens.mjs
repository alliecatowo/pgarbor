// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash, randomBytes, randomUUID } from "node:crypto";
const empty = (status) => new Response(null, { status });
export const hash = (value) => createHash("sha256").update(value).digest("hex");
export async function manageTokens(request, env, owner, auth, kind) {
  const app = kind === "sql";
  const table = app ? "sql_key" : "metrics_key";
  const sql = (text, ...args) => env.DB.prepare(text).bind(...args);
  const list = sql(
    `SELECT id,expires,last_read${app ? ",writable" : ""} FROM ${table} WHERE owner=? AND expires>unixepoch() ORDER BY expires,id`,
    owner,
  );
  if (request.method === "GET")
    return Response.json({ keys: (await list.all()).results });
  if (request.headers.get("content-type") !== "application/json")
    return empty(415);
  const body = await request.json().catch(() => null);
  if (request.method === "DELETE" && typeof body?.id === "string") {
    const result = await sql(
      `DELETE FROM ${table} WHERE owner=? AND id=?`,
      owner,
      body.id,
    ).run();
    return empty(result.meta.changes ? 204 : 404);
  }
  const revision = Number(request.headers.get("x-revision"));
  if (
    request.method !== "POST" ||
    !Number.isSafeInteger(revision) ||
    revision <= 0 ||
    typeof body?.password !== "string" ||
    !body.password ||
    body.password.length > 128 ||
    (app && typeof body.writable !== "boolean")
  )
    return empty(400);
  if (!(await env.LINKS.limit({ key: owner })).success) return empty(429);
  try {
    if (
      !(
        await auth.api.verifyPassword({
          headers: request.headers,
          body: { password: body.password },
        })
      ).status
    )
      return empty(403);
  } catch {
    return empty(403);
  }
  const token = (app ? "pgas_" : "pgam_") + randomBytes(32).toString("hex");
  const id = randomUUID();
  const [, created, keys] = await env.DB.batch([
    sql(`DELETE FROM ${table} WHERE owner=? AND expires<=unixepoch()`, owner),
    sql(
      `INSERT INTO ${table}(id,owner,digest${app ? ",writable" : ""})
      SELECT ?,owner,?${app ? ",?" : ""} FROM workspace WHERE owner=? AND revision=?
      AND (SELECT count(*) FROM ${table} WHERE owner=?)<2 RETURNING id`,
      id,
      hash(token),
      ...(app ? [Number(body.writable)] : []),
      owner,
      revision,
      owner,
    ),
    list,
  ]);
  if (!created.results.length) return empty(409);
  return Response.json(
    { id, token, keys: keys.results },
    { headers: { "cache-control": "private, no-store" } },
  );
}

export async function appQuery(request, env, query) {
  if (
    request.method !== "POST" ||
    request.headers.has("cookie") ||
    request.headers.has("origin") ||
    new URL(request.url).search
  )
    return empty(403);
  const bearer = request.headers.get("authorization");
  if (!/^Bearer pgas_[a-f0-9]{64}$/.test(bearer)) return empty(401);
  if (
    request.headers.get("content-type")?.split(";")[0].trim() !==
    "application/json"
  )
    return empty(415);
  const input = await request.json().catch(() => null);
  if (
    typeof input?.sql !== "string" ||
    !input.sql.trim() ||
    input.sql.length > 8192 ||
    (input.params !== undefined &&
      (!Array.isArray(input.params) ||
        input.params.length > 128 ||
        input.params.some(
          (v) =>
            v !== null &&
            (typeof v !== "string" || v.includes("\0") || !v.isWellFormed()),
        ))) ||
    (input.branch !== undefined &&
      (typeof input.branch !== "string" ||
        !/^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/.test(input.branch))) ||
    (input.save !== undefined && typeof input.save !== "boolean") ||
    ((input.save || input.revision !== undefined) &&
      (!Number.isSafeInteger(input.revision) || input.revision < 1)) ||
    Object.keys(input).some(
      (k) => !["sql", "branch", "save", "revision", "params"].includes(k),
    )
  )
    return empty(400);
  const key = await env.DB.prepare(
    `SELECT k.id,k.owner,k.writable,w.revision FROM sql_key k JOIN workspace w ON w.owner=k.owner WHERE k.digest=? AND k.expires>unixepoch()`,
  )
    .bind(hash(bearer.slice(7)))
    .first();
  if (!key) return empty(401);
  if (input.save && !key.writable) return empty(403);
  if (input.revision !== undefined && input.revision !== key.revision)
    return empty(409);
  const used = await env.DB.prepare(
    "UPDATE sql_key SET last_read=unixepoch() WHERE id=? AND expires>unixepoch()",
  )
    .bind(key.id)
    .run();
  if (!used.meta.changes) return empty(401);
  return query(
    env,
    key.owner,
    key.revision,
    {
      sql: input.sql,
      params: input.params,
      branch: input.branch ?? "main",
      save: input.save ?? false,
    },
    { client: key.id },
  );
}
