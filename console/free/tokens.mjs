// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { validParameters } from "./parameters.mjs";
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
        `SELECT k.id,k.expires,k.last_read,k.writable,k.vercel,k.branch_name,k.paused_at,k.daily_limit,
        CASE WHEN k.usage_day=date('now') THEN k.daily_used ELSE 0 END AS used_today FROM preview_sql_key k
    JOIN live_preview p ON p.id=k.preview WHERE p.owner=? AND k.preview=? AND k.expires>unixepoch() ORDER BY k.expires,k.id`,
        owner,
        preview,
      )
    : sql(
        `SELECT id,expires,last_read${app ? ",writable,vercel,branch_name,paused_at,daily_limit,CASE WHEN usage_day=date('now') THEN daily_used ELSE 0 END AS used_today" : ""} FROM ${table} WHERE owner=? AND expires>unixepoch() ORDER BY expires,id`,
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
    revision <= 0
  )
    return empty(400);
  // Vercel needs the audience at deploy time, before it assigns a deployment ID.
  // Repeated requests (including concurrent tabs) return the same unused ID.
  if (body?.reserve !== undefined) {
    if (!scoped || body.reserve !== true || Object.keys(body).length !== 1)
      return empty(400);
    if (!(await env.LINKS.limit({ key: "reserve:" + owner })).success)
      return empty(429);
    const [, reserved] = await env.DB.batch([
      sql(
        `INSERT OR IGNORE INTO preview_audience(preview,id)
          SELECT id,? FROM live_preview WHERE owner=? AND id=? AND revision=?`,
        randomUUID(),
        owner,
        preview,
        revision,
      ),
      sql(
        `SELECT a.id FROM preview_audience a JOIN live_preview p ON a.preview=p.id
          WHERE p.owner=? AND p.id=? AND p.revision=?`,
        owner,
        preview,
        revision,
      ),
    ]);
    return reserved.results.length
      ? Response.json(
          { reservation: reserved.results[0].id },
          { headers: { "cache-control": "private, no-store" } },
        )
      : empty(409);
  }
  // Use a different payload for scoped grants so old gateways reject issuance.
  if (body?.branch !== undefined || body?.branch_name !== undefined)
    return empty(400);
  if (body?.daily_limit !== undefined) return empty(400);
  const access = body?.access;
  const limit = access?.daily_limit;
  if (
    limit !== undefined &&
    (!Number.isSafeInteger(limit) || limit < 1 || limit > 120)
  )
    return empty(400);
  const branch = access === undefined ? null : access?.branch;
  const writable = access === undefined ? body?.writable : access?.writable;
  if (
    access !== undefined &&
    (!app ||
      body.writable !== undefined ||
      typeof branch !== "string" ||
      !/^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/.test(branch) ||
      Object.keys(access).length !== (limit === undefined ? 2 : 3))
  )
    return empty(400);
  const reservation = body?.reservation;
  if (
    (reservation !== undefined &&
      (!scoped ||
        !body.vercel ||
        typeof reservation !== "string" ||
        !/^[0-9a-f-]{36}$/.test(reservation))) ||
    typeof body?.password !== "string" ||
    !body.password ||
    body.password.length > 128 ||
    (body.vercel !== undefined &&
      (!app || !validVercel(body.vercel, scoped))) ||
    (app && typeof writable !== "boolean")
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
  const id = reservation ?? randomUUID();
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
          `INSERT INTO preview_sql_key(id,preview,digest,writable,vercel,branch_name,daily_limit,expires)
      SELECT ?,id,?,?,?,?,?,min(expires,unixepoch()+86400) FROM live_preview
      WHERE owner=? AND id=? AND revision=? AND (SELECT count(*) FROM preview_sql_key WHERE preview=?)<2
      AND (? IS NULL OR EXISTS (SELECT 1 FROM preview_audience WHERE preview=? AND id=?))
      RETURNING id`,
          id,
          digest,
          Number(writable),
          rule,
          branch,
          limit ?? null,
          owner,
          preview,
          revision,
          preview,
          reservation ?? null,
          preview,
          id,
        ),
        list,
      ]
    : [
        sql(
          `DELETE FROM ${table} WHERE owner=? AND expires<=unixepoch()`,
          owner,
        ),
        sql(
          `INSERT INTO ${table}(id,owner,digest${app ? ",writable,vercel,branch_name,daily_limit,expires" : ""})
      SELECT ?,owner,?${app ? ",?,?,?,?,unixepoch()+?" : ""} FROM workspace WHERE owner=? AND revision=?
      AND (SELECT count(*) FROM ${table} WHERE owner=?)<2 RETURNING id`,
          id,
          digest,
          ...(app
            ? [
                Number(writable),
                rule,
                branch,
                limit ?? null,
                rule ? 2592000 : 86400,
              ]
            : []),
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

function credentials(request, env, method) {
  if (
    request.method !== method ||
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
  return { token, digest };
}

async function resolveGrant(env, { token, digest }) {
  const key = await env.DB.prepare(
    `SELECT id,owner,writable,revision,preview,vercel,branch_name,access_version FROM metered_sql_key WHERE digest=?`,
  )
    .bind(digest)
    .first();
  if (
    !key ||
    (digest.startsWith("vercel:") &&
      !(await verifyVercel(token, env.ORIGIN, key)))
  )
    return null;
  return key;
}

export async function appConnection(request, env) {
  const auth = credentials(request, env, "GET");
  if (auth instanceof Response) return auth;
  const key = await resolveGrant(env, auth);
  if (!key) return empty(401);
  // Recheck active access after any network wait for identity verification.
  const grant = await env.DB.prepare(
    `SELECT a.revision, k.expires FROM metered_sql_key a
    JOIN ${key.preview ? "preview_sql_key" : "sql_key"} k ON k.id=a.id AND k.digest=a.digest
    WHERE a.digest=? AND a.id=? AND a.access_version=?`,
  )
    .bind(auth.digest, key.id, key.access_version)
    .first();
  if (!grant) return empty(401);
  return Response.json(
    {
      id: key.id,
      target: key.preview ? "preview" : "project",
      branch: key.branch_name,
      writable: Boolean(key.writable),
      revision: grant.revision,
      expires: grant.expires,
    },
    { headers: { "cache-control": "private, no-store" } },
  );
}

export async function appQuery(request, env, query, attribute) {
  const auth = credentials(request, env, "POST");
  if (auth instanceof Response) return auth;
  const { digest } = auth;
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
    (input.params !== undefined && !validParameters(input.params)) ||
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
  const key = await resolveGrant(env, auth);
  if (!key) return empty(401);
  const branch = input.branch ?? "main";
  if (key.branch_name !== null && key.branch_name !== branch) return empty(403);
  if (input.save && !key.writable) return empty(403);
  if (input.revision !== undefined && input.revision !== key.revision)
    return empty(409);
  const used = await env.DB.prepare(
    `UPDATE ${key.preview ? "preview_sql_key" : "sql_key"} SET last_read=unixepoch() WHERE id=? AND expires>unixepoch() AND EXISTS(SELECT 1 FROM metered_sql_key WHERE digest=? AND access_version=?)`,
  )
    .bind(key.id, digest, key.access_version)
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
      branch,
      save: input.save ?? false,
    },
    { client: key.id, accessVersion: key.access_version },
    undefined,
    key.preview,
  );
}
