// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { accountRemoval } from "./account-removal.mjs";
import { sampleServices, serviceStatus } from "./status.mjs";
import {
  registry,
  workplacePlugin,
  workplaceLogin,
  workplaceSession,
} from "./workplace.mjs";
import {
  clearExpiredMail,
  emailSettings,
  emailEnabled,
  emailPlugin,
  emailLogin,
  manageEmail,
} from "./email-login.mjs";
import { sampleUsage, usage, recordResponse } from "./usage.mjs";
import { imports } from "./imports.mjs";
import { plan } from "./plans.mjs";
import { previewRemoval } from "./preview-removal.mjs";
import { backupPreview, previews, sweep } from "./previews.mjs";
import { manageMetrics, scrape } from "./metrics.mjs";
import { savedQueries } from "./saved-queries.mjs";
import { pilotInterest } from "./pilot-interest.mjs";
import { protection } from "./protection.mjs";
import { teams } from "./teams.mjs";
import { configured, loginOptions, login } from "./login.mjs";
import { appConnection, appQuery, manageTokens } from "./tokens.mjs";
import { exportBackup, manageBackup } from "./backup.mjs";
import { job, manage } from "./github.mjs";
import { activity } from "./activity.mjs";
import { cloudQuery } from "./query.mjs";
import { betterAuth } from "better-auth";
import { passkey } from "@better-auth/passkey";
import { integrations, accessReview } from "./integrations.mjs";
import { manageRecovery, resetPassword } from "./account-recovery.mjs";
import { timingSafeEqual } from "node:crypto";

const base = "/api/free";
const reject = (status) => new Response(null, { status });
const endpoints = new Set([
  "POST /sign-in/email",
  "POST /sign-up/email",
  "POST /sign-out",
  "GET /passkey/generate-register-options",
  "POST /passkey/verify-registration",
  "GET /passkey/generate-authenticate-options",
  "POST /passkey/verify-authentication",
  "POST /change-password",
  "POST /revoke-other-sessions",
  "POST /passkey/delete-passkey",
]);

async function handle(request, env, attribute, ctx) {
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
  const workflow =
    path === "/github/backup" ||
    path === "/github/check" ||
    path === "/github/query" ||
    path === "/github/preview";
  if (
    !workflow &&
    path !== "/sql" &&
    request.method !== "GET" &&
    headers.get("origin") !== env.ORIGIN
  )
    return reject(403);
  const ip = headers.get("x-pgarbor-client") || "unknown";
  if (env.REQUESTS && !(await env.REQUESTS.limit({ key: ip })).success)
    return reject(429);
  if (path === "/status" && request.method === "GET")
    return serviceStatus(env.DB);
  if (path === "/metrics") return scrape(request, env.DB, attribute);
  if (path === "/sql/connection") return appConnection(request, env);
  if (path === "/sql") return appQuery(request, env, cloudQuery, attribute);
  if (path === "/github/backup") return exportBackup(request, env, attribute);
  if (workflow) return job(request, env, cloudQuery, attribute);
  const providers = registry(env);
  const sso = /^\/(login|callback)\/(sso-[a-z-]+)$/.exec(path);
  const provider = providers.get(sso?.[2]);
  if (path === "/providers" && request.method === "GET")
    return Response.json({
      github: configured(env),
      sso: providers.size > 0,
      email: emailEnabled(env),
    });
  const auth = betterAuth({
    ...loginOptions(env),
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
      ...(emailEnabled(env) && path === "/login/email"
        ? [emailPlugin(env)]
        : []),
      ...(provider ? [workplacePlugin(provider)] : []),
      passkey({
        rpID: new URL(env.ORIGIN).hostname,
        rpName: "PGArbor",
        origin: env.ORIGIN,
      }),
    ],
  });
  if (path === "/recover")
    return resetPassword(request, env, auth, headers, ip);
  if (path === "/login/email")
    return emailLogin(request, env, auth, headers, ip, ctx);
  if (sso)
    return workplaceLogin(
      request,
      env,
      auth,
      headers,
      provider,
      sso[1] === "callback",
    );
  if (["/login/github", "/callback/github"].includes(path))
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
    if (!response.ok && path.endsWith("/email")) {
      // Keep provider diagnostics out of the public response. A full pilot
      // and a duplicate username both produce 422 in Better Auth.
      if (response.status === 429) {
        const delay = Number(
          response.headers.get("retry-after") ??
            response.headers.get("x-retry-after"),
        );
        return new Response(null, {
          status: 429,
          headers: {
            "retry-after": String(
              Number.isSafeInteger(delay) && delay > 0 && delay <= 60
                ? delay
                : 60,
            ),
          },
        });
      }
      if (path === "/sign-up/email" && response.status === 422) {
        const issue = await response.json().catch(() => null);
        if (issue?.code === "USER_ALREADY_EXISTS_USE_ANOTHER_EMAIL")
          return Response.json(
            { code: "username_unavailable" },
            { status: 422 },
          );
        if (issue?.code === "FAILED_TO_CREATE_USER") {
          const capacity = await env.DB.prepare(
            "SELECT count(*) >= ? AS full FROM user",
          )
            .bind(100)
            .first();
          if (capacity?.full)
            return Response.json({ code: "pilot_full" }, { status: 503 });
        }
      }
      return reject(response.status);
    }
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
  let workplace;
  if (session.user.name.startsWith("work.")) {
    workplace = await workplaceSession(env.DB, providers, session);
    if (!workplace) {
      const res = await auth.api.signOut({ headers, asResponse: true });
      const out = new Headers();
      for (const cookie of res.headers.getSetCookie())
        out.append("set-cookie", cookie);
      return new Response(null, { status: 401, headers: out });
    }
    if (
      ![
        "/me",
        "/usage",
        "/teams",
        "/teams/query",
        "/reviews/query",
        "/leave-workplace",
      ].includes(path)
    )
      return reject(403);
    if (path === "/leave-workplace" && request.method === "POST") {
      if (
        headers.get("x-workspace-owner") !== owner ||
        Date.now() - new Date(session.session.createdAt).getTime() > 600000
      )
        return reject(403);
      await env.DB.prepare(
        "DELETE FROM user WHERE id=? AND EXISTS(SELECT 1 FROM workplace WHERE principal=?)",
      )
        .bind(owner, owner)
        .run();
      return reject(204);
    }
  }
  if (
    (path === "/delete-user" && request.method === "POST") ||
    (path === "/security/removal" && request.method === "GET")
  )
    return accountRemoval(request, env, auth, session, headers);
  attribute(owner);
  if (path === "/me" && request.method === "GET") {
    const [current, history, pending] = await env.DB.batch([
      env.DB.prepare(
        "SELECT name,revision,updated,length(image) AS bytes,EXISTS(SELECT 1 FROM integration_pause h WHERE h.owner=workspace.owner) AS paused,(SELECT count(*) FROM active_editor e WHERE e.owner=workspace.owner) AS editors,EXISTS(SELECT 1 FROM editor_checkpoint c WHERE c.owner=workspace.owner) AS protectedSave FROM workspace WHERE owner=?",
      ).bind(owner),
      env.DB.prepare(
        "SELECT revision,updated,length(image) AS bytes FROM workspace_history WHERE owner=? ORDER BY revision DESC LIMIT 2",
      ).bind(owner),
      env.DB.prepare(
        "SELECT count(*) AS requests FROM active_review WHERE recipient=? AND decision IS NULL",
      ).bind(owner),
    ]);
    return Response.json({
      pendingReviews: pending.results[0].requests,
      username: session.user.name,
      workplace,
      owner,
      project: current.results[0] ?? null,
      history: history.results,
    });
  }
  if (headers.get("x-workspace-owner") !== owner) return reject(409);
  if (path === "/branch-protection")
    return protection(request, env, auth, session);
  if (path === "/saved-queries") return savedQueries(request, env.DB, owner);
  if (path === "/pilot-interest") return pilotInterest(request, env.DB, owner);
  if (path === "/integrations")
    return integrations(request, env, auth, session);
  if (path === "/security/access" && request.method === "GET")
    return accessReview(env.DB, owner);
  if (path === "/security/events" && request.method === "GET") {
    const { results } = await env.DB.prepare(
      "SELECT event,strftime('%Y-%m-%dT%H:%M:%SZ',occurred,'unixepoch') AS utc,area,action,ref FROM security_event WHERE owner=? ORDER BY seq DESC LIMIT 200",
    )
      .bind(owner)
      .all();
    return Response.json(
      { version: 1, events: results },
      { headers: { "cache-control": "private, no-store" } },
    );
  }
  if (path === "/security/session" && request.method === "POST") {
    if (headers.get("content-type") !== "application/json") return reject(415);
    const body = await request.json().catch(() => null);
    if (typeof body?.id !== "string" || body.id === session.session.id)
      return reject(400);
    // Resolve only within the caller's active sessions. The browser never
    // supplies a Better Auth token or receives another session's credentials.
    const sessions = await auth.api.listSessions({ headers });
    const target = sessions.find((item) => item.id === body.id);
    if (!target) return reject(404);
    const result = await auth.api.revokeSession({
      headers,
      body: { token: target.token },
    });
    return reject(result.status ? 204 : 409);
  }
  if (path === "/security/recovery" && request.method === "POST")
    return manageRecovery(request, env, auth, session);
  if (path === "/security/email")
    return manageEmail(request, env, auth, headers, session);
  if (path === "/usage" && request.method === "GET")
    return usage(env.DB, owner);
  if (path === "/previews/imports" && request.method === "GET")
    return imports(env.DB, owner);
  if (path === "/previews/removal")
    return previewRemoval(request, env.DB, owner);
  if (path === "/previews/backup") return backupPreview(request, env, owner);
  if (path === "/previews/history") return previews(request, env, owner, true);
  if (path === "/previews") return previews(request, env, owner);
  if (path === "/previews/access")
    return manageTokens(request, env, owner, auth, "preview");
  if (path === "/sql/access")
    return manageTokens(request, env, owner, auth, "sql");
  if (path === "/metrics/access")
    return manageMetrics(request, env, owner, auth);
  if (path === "/teams")
    return teams(
      request,
      env,
      owner,
      auth,
      workplace,
      session.session.id,
      providers,
    );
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
  if (path === "/github" || path === "/backups") {
    if (
      request.method === "POST" &&
      !(await env.LINKS.limit({ key: owner })).success
    )
      return reject(429);
    if (path === "/backups") return manageBackup(request, env.DB, owner, auth);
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
      email: await emailSettings(env, owner),
      recoveryExpires:
        (
          await env.DB.prepare(
            "SELECT expires FROM account_recovery WHERE owner=? AND expires>unixepoch()",
          )
            .bind(owner)
            .first()
        )?.expires ?? null,
      linked: accounts.some((a) => a.providerId === "github"),
      password: accounts.some((a) => a.providerId === "credential"),
      sessions: sessions.map(({ id, createdAt, expiresAt, userAgent }) => ({
        id,
        device: userAgent?.startsWith("PGArbor/1 ")
          ? userAgent.slice(10)
          : "Unknown browser",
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
  if (
    (path === "/workspace/query" ||
      path === "/previews/migrate" ||
      path === "/previews/query" ||
      path === "/reviews/query" ||
      path === "/teams/query") &&
    request.method === "POST"
  ) {
    if (!env.COMPUTE) return reject(503);
    const head = Number(headers.get("x-revision"));
    if (
      !Number.isSafeInteger(head) ||
      head <= 0 ||
      headers.get("content-type") !== "application/json"
    )
      return reject(400);
    const input = await request.json().catch(() => null);
    if (path === "/reviews/query") {
      if (
        typeof input?.review !== "string" ||
        !/^[0-9a-f-]{36}$/.test(input.review) ||
        Object.keys(input).some(
          (k) => !["branch", "sql", "save", "review"].includes(k),
        )
      )
        return reject(400);
      const access = await env.DB.prepare(
        "SELECT owner,preview,reviewer,team FROM active_review WHERE id=? AND recipient=? AND revision=?",
      )
        .bind(input.review, owner, head)
        .first();
      if (!access) return reject(403);
      return cloudQuery(
        env,
        access.owner,
        head,
        input,
        "console",
        undefined,
        access.preview,
        {
          id: input.review,
          actor: owner,
          reviewer: access.reviewer,
          team: access.team,
        },
      );
    }
    if (input?.review !== undefined) return reject(400);
    if (path === "/teams/query") {
      if (
        typeof input?.editor !== "string" ||
        !/^[a-f0-9-]{36}$/.test(input.editor)
      )
        return reject(400);
      const access = await env.DB.prepare(
        "SELECT owner FROM active_editor WHERE id=? AND recipient=?",
      )
        .bind(input.editor, owner)
        .first();
      if (!access) return reject(403);
      return cloudQuery(env, access.owner, head, input, "console", {
        id: input.editor,
        actor: owner,
      });
    }
    if (input?.editor !== undefined) return reject(400);
    if (path === "/previews/query" || path === "/previews/migrate") {
      if (
        typeof input?.preview !== "string" ||
        !/^[a-f0-9-]{36}$/.test(input.preview)
      )
        return reject(400);
      if (path === "/previews/migrate") return plan(env, owner, head, input);
      return cloudQuery(
        env,
        owner,
        head,
        input,
        "console",
        undefined,
        input.preview,
      );
    }
    if (input?.preview !== undefined) return reject(400);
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
const worker = {
  async scheduled(_event, env, ctx) {
    ctx.waitUntil(sampleServices(env));
    await sweep(env.DB);
    await sampleUsage(env.DB);
    await clearExpiredMail(env.DB);
  },
  async fetch(request, env, ctx) {
    try {
      let owner;
      const response = await handle(
        request,
        env,
        (id) => {
          owner = id;
        },
        ctx,
      );
      if (owner && response.body && (response.ok || response.status === 422)) {
        const path = new URL(request.url).pathname.slice(base.length);
        const recording = recordResponse(env.DB, owner, path, response).catch(
          () => console.warn("pgarbor:response-meter:missed"),
        );
        if (ctx?.waitUntil) ctx.waitUntil(recording);
        else await recording;
      }
      return response;
    } catch {
      return reject(500);
    }
  },
};

export default worker;
