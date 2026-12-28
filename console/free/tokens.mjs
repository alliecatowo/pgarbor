// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { lookupVercel, validVercel, verifyVercel } from "./vercel.mjs";
import { createHash, randomBytes, randomUUID } from "node:crypto";
const empty = (status) => new Response(null, { status });
export const hash = (value) => createHash("sha256").update(value).digest("hex");
export async function manageTokens(request, env, owner, auth, kind) {
  const scoped = kind === "preview";
  const preview = scoped ? new URL(request.url).searchParams.get("id") : null;
  if (scoped && !/^[a-f0-9-]{36}$/.test(preview)) return empty(400);
  const app = scoped || kind === "sql";
  const table = app ? "sql_key" : "metrics_key";
  const sql = (text, ...args) => env.DB.prepare(text).bind(...args);
  const list = scoped
    ? sql(
        `SELECT k.id,k.expires,k.last_read,k.writable,k.vercel FROM preview_sql_key k
    JOIN live_preview p ON p.id=k.preview WHERE p.owner=? AND k.preview=? AND k.expires>unixepoch() ORDER BY k.expires,k.id`,
        owner,
        preview,
      )
    : sql(
        `SELECT id,expires,last_read${app ? ",writable,vercel" : ""} FROM ${table} WHERE owner=? AND expires>unixepoch() ORDER BY expires,id`,
        owner,
      );
  const present = (rows) =>
    rows.map(({ vercel, ...rest }) =>
      vercel ? { ...rest, vercel: JSON.parse(vercel) } : rest,
    );
  if (request.method === "GET")
    return Response.json({ keys: present((await list.all()).results) });
  if (request.headers.get("content-type") !== "application/json")
    return empty(415);
  const body = await request.json().catch(() => null);
  if (request.method === "DELETE" && typeof body?.id === "string") {
    const result = await (
      scoped
        ? sql(
            `DELETE FROM preview_sql_key WHERE id=? AND preview=? AND EXISTS
      (SELECT 1 FROM cloud_preview WHERE owner=? AND id=?)`,
            body.id,
            preview,
            owner,
            preview,
          )
        : sql(`DELETE FROM ${table} WHERE owner=? AND id=?`, owner, body.id)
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
    (body.vercel !== undefined &&
      (!app || !validVercel(body.vercel, scoped))) ||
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
  const token = body.vercel
    ? undefined
    : (app ? "pgas_" : "pgam_") + randomBytes(32).toString("hex");
  const id = randomUUID();
  const digest = token ? hash(token) : "vercel:" + id;
  const rule = body.vercel ? JSON.stringify(body.vercel) : null;
  const statements = scoped
    ? [
        sql(
          `DELETE FROM preview_sql_key WHERE preview=? AND expires<=unixepoch() AND EXISTS
      (SELECT 1 FROM cloud_preview WHERE owner=? AND id=?)`,
          preview,
          owner,
          preview,
        ),
        sql(
          `INSERT INTO preview_sql_key(id,preview,digest,writable,vercel,expires)
      SELECT ?,id,?,?,?,min(expires,unixepoch()+86400) FROM live_preview
      WHERE owner=? AND id=? AND revision=? AND (SELECT count(*) FROM preview_sql_key WHERE preview=?)<2 RETURNING id`,
          id,
          digest,
          Number(body.writable),
          rule,
          owner,
          preview,
          revision,
          preview,
        ),
        list,
      ]
    : [
        sql(
          `DELETE FROM ${table} WHERE owner=? AND expires<=unixepoch()`,
          owner,
        ),
        sql(
          `INSERT INTO ${table}(id,owner,digest${app ? ",writable,vercel,expires" : ""})
      SELECT ?,owner,?${app ? ",?,?,unixepoch()+?" : ""} FROM workspace WHERE owner=? AND revision=?
      AND (SELECT count(*) FROM ${table} WHERE owner=?)<2 RETURNING id`,
          id,
          digest,
          ...(app ? [Number(body.writable), rule, rule ? 2592000 : 86400] : []),
          owner,
          revision,
          owner,
        ),
        list,
      ];
  const [, created, keys] = await env.DB.batch(statements);
  if (!created.results.length) return empty(409);
  return Response.json(
    { id, token, keys: present(keys.results) },
    { headers: { "cache-control": "private, no-store" } },
  );
}

export async function appQuery(request, env, query, attribute) {
  if (
    request.method !== "POST" ||
    request.headers.has("cookie") ||
    request.headers.has("origin") ||
    new URL(request.url).search
  )
    return empty(403);
  const bearer = request.headers.get("authorization");
  if (!bearer?.startsWith("Bearer ") || bearer.length > 16384)
    return empty(401);
  const token = bearer.slice(7);
  const digest = /^pgas_[a-f0-9]{64}$/.test(token)
    ? hash(token)
    : lookupVercel(token, env.ORIGIN);
  if (!digest) return empty(401);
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
    `SELECT id,owner,writable,revision,preview,vercel FROM enabled_sql_key WHERE digest=?`,
  )
    .bind(digest)
    .first();
  if (
    !key ||
    (digest.startsWith("vercel:") &&
      !(await verifyVercel(token, env.ORIGIN, key)))
  )
    return empty(401);
  if (input.save && !key.writable) return empty(403);
  if (input.revision !== undefined && input.revision !== key.revision)
    return empty(409);
  const used = await env.DB.prepare(
    `UPDATE ${key.preview ? "preview_sql_key" : "sql_key"} SET last_read=unixepoch() WHERE id=? AND expires>unixepoch() AND EXISTS(SELECT 1 FROM enabled_sql_key WHERE digest=?)`,
  )
    .bind(key.id, digest)
    .run();
  if (!used.meta.changes) return empty(401);
  attribute?.(key.owner);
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
    undefined,
    key.preview,
  );
}
