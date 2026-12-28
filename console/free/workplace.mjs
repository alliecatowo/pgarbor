// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { genericOAuth } from "better-auth/plugins/generic-oauth";
import { decodeJwt } from "jose";
import { createHash } from "node:crypto";

// Only the operator sets these destinations. Never discover from a request URL,
// email domain, or organization name. An invalid registry disables SSO alone.
export function registry(env) {
  const result = new Map();
  if (!env.WORKPLACE_OIDC) return result;
  try {
    const rows = JSON.parse(env.WORKPLACE_OIDC);
    if (!Array.isArray(rows) || rows.length > 100) return new Map();
    for (const { slug, org, issuer, clientId, clientSecret } of rows) {
      const url = new URL(issuer);
      if (
        ![slug, org, issuer, clientId, clientSecret].every(
          (v) => typeof v === "string" && v.trim() === v && v.length > 0,
        ) ||
        !/^[a-z][a-z-]{1,30}[a-z]$/.test(slug) ||
        !/^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(org) ||
        url.protocol !== "https:" ||
        url.username ||
        url.password ||
        url.search ||
        url.hash ||
        (issuer !== url.origin && issuer !== url.origin + url.pathname) ||
        result.has("sso-" + slug) ||
        [...result.values()].some((v) => v.org === org)
      )
        return new Map();
      const providerId = "sso-" + slug;
      result.set(providerId, {
        providerId,
        org,
        issuer,
        clientId,
        clientSecret,
      });
    }
    return result;
  } catch {
    return new Map();
  }
}
export function workplacePlugin({
  providerId,
  org,
  issuer,
  clientId,
  clientSecret,
}) {
  return genericOAuth({
    config: [
      {
        providerId,
        clientId,
        clientSecret,
        discoveryUrl:
          issuer.replace(/\/$/, "") + "/.well-known/openid-configuration",
        scopes: ["openid", "email"],
        pkce: true,
        requireIdTokenVerification: true,
        requireEmailVerification: true,
        disableProviderLogout: true,
        // Better Auth checks the ID token signature, audience and nonce first.
        // Do not fall back to an access token or merge accounts on email.
        async getUserInfo(tokens) {
          if (!tokens.idToken) return null;
          const claims = decodeJwt(tokens.idToken);
          if (
            claims.iss !== issuer ||
            typeof claims.sub !== "string" ||
            !claims.sub ||
            claims.email_verified !== true ||
            typeof claims.email !== "string" ||
            !claims.email ||
            (claims.azp !== undefined && claims.azp !== clientId)
          )
            return null;
          const key = createHash("sha256")
            .update(
              JSON.stringify([providerId, org, issuer, clientId, claims.sub]),
            )
            .digest("hex");
          const name = "work." + key.slice(0, 24);
          return {
            sub: claims.sub,
            id: JSON.stringify([org, issuer, clientId, key]),
            name,
            email: name + "@users.pgarbor.invalid",
            emailVerified: true,
          };
        },
        accountSubject: ({ profile }) => profile.id,
      },
    ],
  });
}

const denied = (status) => new Response(null, { status });
export async function workplaceLogin(
  request,
  env,
  auth,
  headers,
  provider,
  callback,
) {
  const home = env.ORIGIN + "/console";
  const root = env.ORIGIN + "/api/free";
  const error = home + "?login=sso";
  const out = new Headers({ location: error });
  const back = () => new Response(null, { status: 303, headers: out });
  if (callback ? request.method !== "GET" : request.method !== "POST")
    return denied(405);
  if (
    !provider ||
    !(await env.DB.prepare("SELECT id FROM cloud_org WHERE id=?")
      .bind(provider.org)
      .first())
  )
    return callback ? back() : denied(404);
  try {
    if (await auth.api.getSession({ headers }))
      return callback ? back() : denied(409);
    const { providerId, issuer } = provider;
    const path = "/callback/" + providerId;
    if (callback) {
      const res = await auth.handler(
        new Request(root + path + new URL(request.url).search, { headers }),
      );
      if (res.headers.get("location") === home) {
        out.set("location", home);
        for (const cookie of res.headers.getSetCookie())
          out.append("set-cookie", cookie);
      }
      return back();
    }
    if (headers.get("content-type") !== "application/json") return denied(415);
    headers.delete("content-length");
    const res = await auth.handler(
      new Request(root + "/sign-in/social", {
        method: "POST",
        headers,
        body: JSON.stringify({
          provider: providerId,
          callbackURL: home,
          errorCallbackURL: error,
          disableRedirect: true,
          requestSignUp: true,
        }),
      }),
    );
    if (!res.ok) return denied(res.status);
    const url = new URL((await res.json()).url);
    if (
      url.origin !== new URL(issuer).origin ||
      url.username ||
      url.password ||
      url.searchParams.get("redirect_uri") !== root + path ||
      !url.searchParams.get("nonce") ||
      !url.searchParams.get("state") ||
      url.searchParams.get("code_challenge_method") !== "S256"
    )
      return denied(502);
    const cookies = new Headers();
    for (const cookie of res.headers.getSetCookie())
      cookies.append("set-cookie", cookie);
    return Response.json({ url: url.href }, { headers: cookies });
  } catch {
    return callback ? back() : denied(502);
  }
}

export async function workplaceSession(db, providers, session) {
  const age = Date.now() - new Date(session.session.createdAt).getTime();
  if (!Number.isFinite(age) || age < 0 || age >= 3600000) return null;
  const row = await db
    .prepare(
      "SELECT w.*,o.name FROM workplace w JOIN cloud_org o ON o.id=w.org WHERE principal=?",
    )
    .bind(session.user.id)
    .first();
  const config = providers.get(row?.provider);
  if (
    !config ||
    config.org !== row.org ||
    config.issuer !== row.issuer ||
    config.clientId !== row.client
  )
    return null;
  return { name: row.name, slug: row.provider.slice(4) };
}
