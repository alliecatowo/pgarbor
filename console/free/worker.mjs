// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { teams } from "./teams.mjs";
import { configured, loginOptions, login } from "./login.mjs";
import { job, manage } from "./github.mjs";
import { activity, beginActivity, finishActivity } from "./activity.mjs";
import { reserveQuery } from "./budget.mjs";
import { betterAuth } from "better-auth";
import { passkey } from "@better-auth/passkey";
import { timingSafeEqual } from "node:crypto";

const base = "/api/free";
const reject = (status) => new Response(null, { status });
const endpoints = new Set([
  "POST /sign-in/email",
  "POST /sign-up/email",
  "POST /sign-out",
  "POST /delete-user",
  "GET /passkey/generate-register-options",
  "POST /passkey/verify-registration",
  "GET /passkey/generate-authenticate-options",
  "POST /passkey/verify-authentication",
  "POST /change-password",
  "POST /revoke-other-sessions",
  "POST /passkey/delete-passkey",
]);

async function handle(request, env) {
  const key = request.headers.get("x-pgarbor-gateway");
  if (
    !env.AUTH_SECRET ||
    !env.GATEWAY ||
    !key ||
    Buffer.byteLength(key) !== Buffer.byteLength(env.GATEWAY) ||
    !timingSafeEqual(Buffer.from(key), Buffer.from(env.GATEWAY))
  )
    return reject(404);
  const url = new URL(request.url);
  if (!url.pathname.startsWith(base + "/")) return reject(404);
  const path = url.pathname.slice(base.length);
  const headers = new Headers(request.headers);
  headers.delete("x-pgarbor-gateway");
  if (
    path !== "/github/query" &&
    request.method !== "GET" &&
    headers.get("origin") !== env.ORIGIN
  )
    return reject(403);
  const ip = headers.get("x-pgarbor-client") || "unknown";
  if (env.REQUESTS && !(await env.REQUESTS.limit({ key: ip })).success)
    return reject(429);
  if (path === "/github/query") return job(request, env, cloudQuery);
  const auth = betterAuth({
    ...loginOptions(env),
    user: { deleteUser: { enabled: true } },
    baseURL: env.ORIGIN,
    basePath: base,
    secret: env.AUTH_SECRET,
    database: env.DB,
    logger: { disabled: true },
    advanced: {
      cookiePrefix: "pgarbor-free",
      ipAddress: { ipAddressHeaders: ["x-pgarbor-client"] },
    },
    trustedOrigins: [env.ORIGIN],
    rateLimit: { enabled: true, storage: "database", window: 60, max: 90 },
    emailAndPassword: {
      enabled: true,
      minPasswordLength: 15,
      maxPasswordLength: 128,
    },
    plugins: [
      passkey({
        rpID: new URL(env.ORIGIN).hostname,
        rpName: "PGArbor",
        origin: env.ORIGIN,
      }),
    ],
  });
  if (["/providers", "/login/github", "/callback/github"].includes(path))
    return login(request, env, auth, path, headers);
  if (endpoints.has(request.method + " " + path)) {
    const security = [
      "/change-password",
      "/revoke-other-sessions",
      "/passkey/delete-passkey",
    ].includes(path);
    if (security) {
      const session = await auth.api.getSession({ headers });
      if (!session) return reject(401);
      if (headers.get("x-workspace-owner") !== session.user.id)
        return reject(409);
    }
    let body;
    if (request.method === "POST") {
      if (headers.get("content-type")?.split(";")[0] !== "application/json")
        return reject(415);
      body = await request.text();
      if (body.length > 32768) return reject(413);
      if (path === "/change-password") {
        const { currentPassword, newPassword } = JSON.parse(body);
        if (
          typeof currentPassword !== "string" ||
          typeof newPassword !== "string" ||
          currentPassword === newPassword
        )
          return reject(400);
        body = JSON.stringify({
          currentPassword,
          newPassword,
          revokeOtherSessions: true,
        });
      }
      if (path === "/delete-user") {
        const { password } = JSON.parse(body);
        if (typeof password !== "string" || !password.length)
          return reject(400);
        body = JSON.stringify({ password });
      }
      if (path.endsWith("/email")) {
        const { username, password } = JSON.parse(body);
        if (
          typeof username !== "string" ||
          (!/^[a-z][a-z0-9_-]{2,31}$/.test(username) &&
            !(
              path === "/sign-in/email" &&
              /^gh\.[1-9][0-9]{0,15}$/.test(username)
            )) ||
          typeof password !== "string"
        )
          return reject(400);
        body = JSON.stringify({
          name: username,
          email: username + "@users.pgarbor.invalid",
          password,
        });
      }
    }
    headers.delete("content-length");
    const response = await auth.handler(
      new Request(env.ORIGIN + url.pathname + url.search, {
        method: request.method,
        headers,
        body,
      }),
    );
    if (
      response.ok &&
      (security ||
        path.endsWith("/email") ||
        path.startsWith("/passkey/verify-"))
    ) {
      const out = new Headers();
      for (const cookie of response.headers.getSetCookie())
        out.append("set-cookie", cookie);
      return Response.json({ success: true }, { headers: out });
    }
    return response;
  }
  const session = await auth.api.getSession({ headers });
  if (!session) return reject(401);
  const owner = session.user.id;
  if (path === "/me" && request.method === "GET") {
    const [current, history] = await env.DB.batch([
      env.DB.prepare(
        "SELECT name,revision,updated,length(image) AS bytes FROM workspace WHERE owner=?",
      ).bind(owner),
      env.DB.prepare(
        "SELECT revision,updated,length(image) AS bytes FROM workspace_history WHERE owner=? ORDER BY revision DESC LIMIT 2",
      ).bind(owner),
    ]);
    return Response.json({
      username: session.user.name,
      owner,
      project: current.results[0] ?? null,
      history: history.results,
    });
  }
  if (headers.get("x-workspace-owner") !== owner) return reject(409);
  if (path === "/teams") return teams(request, env, owner, auth);
  if (path === "/initial-password" && request.method === "POST") {
    if (
      headers.get("content-type") !== "application/json" ||
      Date.now() - new Date(session.session.createdAt).getTime() > 600000
    )
      return reject(403);
    const body = await request.json().catch(() => null);
    if (
      typeof body?.newPassword !== "string" ||
      body.newPassword.length < 15 ||
      body.newPassword.length > 128
    )
      return reject(400);
    try {
      await auth.api.setPassword({
        headers,
        body: { newPassword: body.newPassword },
      });
      return reject(204);
    } catch {
      return reject(400);
    }
  }
  if (path === "/github") {
    if (
      request.method === "POST" &&
      !(await env.LINKS.limit({ key: owner })).success
    )
      return reject(429);
    return manage(request, env.DB, owner, auth);
  }
  if (path === "/activity" && request.method === "GET")
    return activity(env.DB, owner);
  if (path === "/security" && request.method === "GET") {
    const [accounts, sessions, passkeys] = await Promise.all([
      auth.api.listUserAccounts({ headers }),
      auth.api.listSessions({ headers }),
      auth.api.listPasskeys({ headers }),
    ]);
    return Response.json({
      github: configured(env),
      linked: accounts.some((a) => a.providerId === "github"),
      password: accounts.some((a) => a.providerId === "credential"),
      sessions: sessions.map(({ id, createdAt, expiresAt }) => ({
        current: id === session.session.id,
        createdAt,
        expiresAt,
      })),
      passkeys: passkeys.map(({ id, name, createdAt }) => ({
        id,
        name,
        createdAt,
      })),
    });
  }
  if (path === "/workspace/query" && request.method === "POST") {
    if (!env.COMPUTE) return reject(503);
    const head = Number(headers.get("x-revision"));
    if (
      !Number.isSafeInteger(head) ||
      head <= 0 ||
      headers.get("content-type") !== "application/json"
    )
      return reject(400);
    const input = await request.json().catch(() => null);
    return cloudQuery(env, owner, head, input, "console");
  }
  if (path === "/workspace/history") {
    const source = Number(url.searchParams.get("revision"));
    if (!Number.isSafeInteger(source) || source <= 0) return reject(400);
    if (request.method === "GET") {
      const row = await env.DB.prepare(
        "SELECT image FROM workspace_history WHERE owner=? AND revision=?",
      )
        .bind(owner, source)
        .first();
      if (!row) return reject(404);
      return new Response(new Uint8Array(row.image), {
        headers: {
          "content-type": "application/octet-stream",
          "x-revision": String(source),
        },
      });
    }
    if (request.method !== "POST") return reject(405);
    const head = Number(headers.get("x-revision"));
    if (!Number.isSafeInteger(head) || head <= 0) return reject(400);
    // Compare and move the head in one statement. The trigger archives the
    // displaced image before pruning even when restoring the oldest version.
    const { meta } = await env.DB.prepare(
      "UPDATE workspace SET image=h.image, revision=workspace.revision+1, updated=CURRENT_TIMESTAMP FROM workspace_history AS h WHERE workspace.owner=? AND workspace.revision=? AND h.owner=workspace.owner AND h.revision=?",
    )
      .bind(owner, head, source)
      .run();
    return reject(meta.changes ? 204 : 409);
  }
  if (path !== "/workspace") return reject(404);
  if (request.method === "GET") {
    const row = await env.DB.prepare(
      "SELECT revision,image FROM workspace WHERE owner=?",
    )
      .bind(owner)
      .first();
    if (!row) return reject(404);
    return new Response(new Uint8Array(row.image), {
      headers: {
        "content-type": "application/octet-stream",
        "x-revision": String(row.revision),
      },
    });
  }
  const revision = Number(headers.get("x-revision") ?? "invalid");
  if (!Number.isSafeInteger(revision) || revision < 0) return reject(400);
  if (request.method === "DELETE" && revision > 0) {
    const { meta } = await env.DB.prepare(
      "DELETE FROM workspace WHERE owner=? AND revision=?",
    )
      .bind(owner, revision)
      .run();
    return reject(meta.changes ? 204 : 409);
  }
  if (request.method !== "PUT") return reject(405);
  const name = headers.get("x-project-name") || "";
  if (!/^[a-zA-Z0-9][a-zA-Z0-9 ._-]{0,47}$/.test(name)) return reject(400);
  const image = await request.arrayBuffer();
  if (!image.byteLength || image.byteLength > 1048576) return reject(413);
  const nextRevision =
    revision === 0
      ? crypto.getRandomValues(new Uint32Array(1))[0] + 1
      : revision + 1;
  const result =
    revision === 0
      ? await env.DB.prepare(
          "INSERT INTO workspace(owner,name,image,revision) VALUES(?,?,?,?) ON CONFLICT(owner) DO NOTHING",
        )
          .bind(owner, name, image, nextRevision)
          .run()
      : await env.DB.prepare(
          "UPDATE workspace SET name=?,image=?,revision=revision+1,updated=CURRENT_TIMESTAMP WHERE owner=? AND revision=?",
        )
          .bind(name, image, owner, revision)
          .run();
  return result.meta.changes
    ? new Response(null, {
        status: 204,
        headers: { "x-revision": String(nextRevision) },
      })
    : reject(409);
}
async function cloudQuery(env, owner, head, input, source) {
  if (!env.COMPUTE) return reject(503);
  if (
    !input ||
    typeof input.branch !== "string" ||
    typeof input.sql !== "string" ||
    typeof input.save !== "boolean" ||
    input.sql.length > 8192 ||
    (input.save && !input.sql.trim() && !input.change)
  )
    return reject(400);
  const change = input.change;
  if (change !== undefined) {
    const valid = (value) =>
      typeof value === "string" &&
      /^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/.test(value);
    if (
      !input.save ||
      input.sql ||
      !change ||
      !["fork", "snapshot", "restore"].includes(change.kind) ||
      !valid(change.name) ||
      (change.kind === "restore" && !valid(change.label))
    )
      return reject(400);
  }
  const row = await env.DB.prepare(
    "SELECT image FROM workspace WHERE owner=? AND revision=?",
  )
    .bind(owner, head)
    .first();
  if (!row) return reject(409);
  const operation =
    change?.kind ?? (input.save ? "save" : input.sql ? "run" : "open");
  // Use one UTC date and revision for both statements even across midnight.
  const day = new Date().toISOString().slice(0, 10);
  const [events, budgets] = await env.DB.batch([
    env.DB.prepare(beginActivity).bind(operation, source, owner, head, day),
    env.DB.prepare(reserveQuery).bind(day, owner, head),
  ]);
  const event = events.results[0],
    budget = budgets.results[0];
  if (!event || !budget) {
    const current = await env.DB.prepare(
      "SELECT revision FROM workspace WHERE owner=?",
    )
      .bind(owner)
      .first();
    return reject(current?.revision === head ? 429 : 409);
  }
  const remaining = 120 - budget.used;
  const started = Date.now();
  const finish = (outcome, count = null) =>
    env.DB.prepare(finishActivity).bind(
      outcome,
      Math.max(0, Date.now() - started),
      count,
      owner,
      event.id,
    );
  let result;
  try {
    result = await env.COMPUTE.query(
      new Uint8Array(row.image),
      input.branch,
      input.sql,
      input.save,
      change,
    );
  } catch {
    await finish("unavailable").run();
    return reject(503);
  }
  if (result.error) {
    await finish("failed").run();
    return Response.json({ error: result.error, remaining }, { status: 422 });
  }
  const rows =
    result.results?.reduce((sum, entry) => sum + entry.total, 0) ?? null;
  let revision = head;
  if (input.save) {
    if (
      !(result.image instanceof Uint8Array) ||
      !result.image.length ||
      result.image.length > 1048576
    ) {
      await finish("unavailable").run();
      return reject(502);
    }
    // Test the same revision within one D1 transaction for both records.
    const [, write] = await env.DB.batch([
      env.DB.prepare(
        "UPDATE cloud_activity SET outcome=CASE WHEN EXISTS(SELECT 1 FROM workspace WHERE owner=? AND revision=?) THEN 'ok' ELSE 'conflict' END,elapsed=?,rows=? WHERE owner=? AND id=?",
      ).bind(
        owner,
        head,
        Math.max(0, Date.now() - started),
        rows,
        owner,
        event.id,
      ),
      env.DB.prepare(
        "UPDATE workspace SET image=?, revision=revision+1,updated=CURRENT_TIMESTAMP WHERE owner=? AND revision=?",
      ).bind(result.image, owner, head),
    ]);
    if (!write.meta.changes) return reject(409);
    revision++;
  } else await finish("ok", rows).run();
  return Response.json({
    revision,
    remaining,
    branches: result.branches,
    directory: result.directory,
    results: result.results,
  });
}
const worker = {
  async fetch(request, env) {
    try {
      return await handle(request, env);
    } catch {
      return reject(500);
    }
  },
};

export default worker;
