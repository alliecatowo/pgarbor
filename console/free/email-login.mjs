// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash, randomBytes } from "node:crypto";
import { createAuthEndpoint } from "better-auth/api";
import { setSessionCookie } from "better-auth/cookies";
import { confirmPassword } from "./github.mjs";

const empty = (status) => new Response(null, { status });
const nonce = () => randomBytes(32).toString("hex");
const hash = (value) => createHash("sha256").update(value).digest("hex");
const valid = (value) =>
  typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
function address(value) {
  if (
    typeof value !== "string" ||
    value.length > 254 ||
    !/^[A-Za-z0-9_+-]+(?:\.[A-Za-z0-9_+-]+)*@(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?\.)+[A-Za-z]{2,63}$/.test(
      value,
    )
  )
    return null;
  const [local, domain] = value.split("@");
  if (
    local.length > 64 ||
    /(?:^|\.)(invalid|localhost|example|test|local)$/i.test(domain)
  )
    return null;
  return local + "@" + domain.toLowerCase();
}
export const emailEnabled = (env) =>
  !!(
    address(env.LOGIN_FROM) &&
    typeof env.EMAIL?.send === "function" &&
    env.LINKS
  );

// The public gateway never dispatches Better Auth's internal route. Only a
// browser-bound, atomically consumed login can supply an owner to this plugin.
export function emailPlugin(env) {
  return {
    id: "pgarbor-email",
    endpoints: {
      redeemAddress: createAuthEndpoint(
        "/internal/redeem-address",
        { method: "POST", requireHeaders: true },
        async (ctx) => {
          const id = await claimEmail(
            env,
            ctx.headers,
            ctx.headers.get("x-login-proof"),
          );
          if (!id) throw ctx.error("FORBIDDEN");
          const user = await ctx.context.internalAdapter.findUserById(id);
          if (!user || user.name.startsWith("work."))
            throw ctx.error("FORBIDDEN");
          const session = await ctx.context.internalAdapter.createSession(
            user.id,
          );
          if (!session) throw ctx.error("INTERNAL_SERVER_ERROR");
          await setSessionCookie(ctx, { user, session });
          return ctx.json({ success: true });
        },
      ),
    },
  };
}

async function deliver(env, to, kind, token, digest) {
  const slot = await env.DB.prepare(
    `INSERT INTO login_mail_budget(owner,day,attempts)
     SELECT owner,date('now'),1 FROM login_address WHERE digest=?
     ON CONFLICT(owner) DO UPDATE SET day=excluded.day,
     attempts=CASE WHEN day=excluded.day THEN attempts+1 ELSE 1 END
     WHERE day<excluded.day OR (day=excluded.day AND attempts<10) RETURNING attempts`,
  )
    .bind(digest)
    .first();
  if (!slot) return false;
  const title =
    kind === "enroll"
      ? "Confirm your PGArbor sign-in address"
      : "Sign in to PGArbor";
  const link = env.ORIGIN + "/console/mail#" + kind + "=" + token;
  const note =
    "Open this link in the browser where you requested it within 10 minutes. If you did not request this, ignore this message.";
  try {
    await env.EMAIL.send({
      from: env.LOGIN_FROM,
      to,
      subject: title,
      text: title + "\n\n" + note + "\n\n" + link,
      html:
        "<p>" + note + '</p><p><a href="' + link + '">' + title + "</a></p>",
    });
  } catch {
    await env.DB.prepare("UPDATE login_address SET digest=NULL WHERE digest=?")
      .bind(digest)
      .run();
    console.warn("pgarbor:login-mail:delivery-failed");
    return false;
  }
  return true;
}

export async function manageEmail(request, env, auth, headers, session) {
  if (
    request.method !== "POST" ||
    headers.get("content-type") !== "application/json"
  )
    return empty(400);
  const owner = session.user.id;
  if (!(await env.LINKS.limit({ key: owner })).success) return empty(429);
  const body = await request.json().catch(() => null);
  if (body?.action !== "remove" && !emailEnabled(env)) return empty(404);
  if (body?.action === "confirm" && valid(body.token)) {
    const verified = await env.DB.prepare(
      `UPDATE OR IGNORE login_address SET verified=unixepoch(),sent=0,digest=NULL,enrollment_session=NULL
      WHERE owner=? AND enrollment_session=? AND digest=? AND verified IS NULL AND sent>unixepoch()-600 RETURNING owner`,
    )
      .bind(owner, session.session.id, hash(body.token))
      .first();
    return empty(verified ? 204 : 409);
  }
  if (!["enroll", "remove"].includes(body?.action)) return empty(400);
  if (!(await confirmPassword(request, auth, body.password))) return empty(403);
  if (body.action === "remove") {
    await env.DB.prepare("DELETE FROM login_address WHERE owner=?")
      .bind(owner)
      .run();
    return empty(204);
  }
  const to = address(body.email);
  if (!to) return empty(400);
  if (
    !(await env.LINKS.limit({ key: "mail:" + hash(to.toLowerCase()) })).success
  )
    return empty(429);
  const token = nonce(),
    digest = hash(token);
  const created = await env.DB.prepare(
    `INSERT INTO login_address(owner,address,sent,digest,enrollment_session)
    SELECT ?,?,unixepoch(),?,? WHERE EXISTS(SELECT 1 FROM session WHERE id=? AND userId=?)
    ON CONFLICT(owner) DO UPDATE SET address=excluded.address,sent=excluded.sent,digest=excluded.digest,enrollment_session=excluded.enrollment_session
    WHERE login_address.verified IS NULL AND login_address.sent<=unixepoch()-60 RETURNING owner`,
  )
    .bind(owner, to, digest, session.session.id, session.session.id, owner)
    .first();
  if (!created) return empty(409);
  return empty((await deliver(env, to, "enroll", token, digest)) ? 204 : 503);
}

const cookieName = (env) =>
  env.ORIGIN.startsWith("https:")
    ? "__Host-pgarbor-free.mail"
    : "pgarbor-free.mail";
function browser(headers, env) {
  const prefix = cookieName(env) + "=";
  const value = headers
    .get("cookie")
    ?.split(/;\s*/)
    .find((v) => v.startsWith(prefix))
    ?.slice(prefix.length);
  return valid(value) ? value : null;
}
async function claimEmail(env, headers, token) {
  const binding = browser(headers, env);
  if (!binding || !valid(token)) return null;
  const row = await env.DB.prepare(
    `UPDATE login_address SET digest=NULL WHERE digest=? AND verified IS NOT NULL
    AND sent>unixepoch()-600 RETURNING owner`,
  )
    .bind(hash(token + binding))
    .first();
  return row?.owner;
}
export async function emailLogin(request, env, auth, headers, ip, ctx) {
  if (!emailEnabled(env) || request.method !== "POST") return empty(404);
  if (headers.get("content-type") !== "application/json") return empty(415);
  if (!(await env.LINKS.limit({ key: "mail-ip:" + ip })).success)
    return empty(429);
  if (await auth.api.getSession({ headers })) return empty(409);
  const input = await request.json().catch(() => null);
  const name = cookieName(env);
  const suffix =
    "; Path=/; HttpOnly; SameSite=Lax" +
    (name.startsWith("__Host-") ? "; Secure" : "");
  if (input?.action === "redeem" && valid(input.token)) {
    headers.set("x-login-proof", input.token);
    const result = await auth.api.redeemAddress({ headers, asResponse: true });
    if (!result.ok) return empty(403);
    const out = new Headers();
    for (const value of result.headers.getSetCookie())
      out.append("set-cookie", value);
    out.append("set-cookie", name + "=; Max-Age=0" + suffix);
    return new Response(null, { status: 204, headers: out });
  }
  const to = address(input?.email);
  if (input?.action !== "request" || !to) return empty(400);
  const binding = browser(headers, env) || nonce();
  async function send() {
    const token = nonce(),
      digest = hash(token + binding);
    const row = await env.DB.prepare(
      `UPDATE login_address SET digest=?,sent=unixepoch()
      WHERE address=? AND verified IS NOT NULL AND sent<=unixepoch()-60 RETURNING address`,
    )
      .bind(digest, to)
      .first();
    if (row) await deliver(env, row.address, "login", token, digest);
  }
  const work = send().catch(() =>
    console.warn("pgarbor:login-mail:request-failed"),
  );
  if (ctx?.waitUntil) ctx.waitUntil(work);
  else await work;
  return new Response(null, {
    status: 202,
    headers: { "set-cookie": name + "=" + binding + "; Max-Age=600" + suffix },
  });
}

export async function emailSettings(env, owner) {
  const current = await env.DB.prepare(
    "SELECT address FROM login_address WHERE owner=? AND verified IS NOT NULL",
  )
    .bind(owner)
    .first();
  return current || (emailEnabled(env) ? { address: null } : undefined);
}

export async function clearExpiredMail(db) {
  await db.batch([
    db
      .prepare(
        "DELETE FROM login_address WHERE verified IS NULL AND sent<=unixepoch()-600",
      )
      .bind(),
    db
      .prepare(
        "UPDATE login_address SET digest=NULL WHERE verified IS NOT NULL AND digest IS NOT NULL AND sent<=unixepoch()-600",
      )
      .bind(),
  ]);
}
