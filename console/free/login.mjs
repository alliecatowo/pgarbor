// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
const deny = (status) => new Response(null, { status });
export const configured = (env) =>
  Boolean(env.GITHUB_CLIENT_ID && env.GITHUB_CLIENT_SECRET);
export function loginOptions(env) {
  return {
    socialProviders: configured(env)
      ? {
          github: {
            clientId: env.GITHUB_CLIENT_ID,
            clientSecret: env.GITHUB_CLIENT_SECRET,
            disableDefaultScope: true,
            disableImplicitSignUp: true,
            async getUserInfo({ accessToken }) {
              if (!accessToken) return null;
              const res = await fetch("https://api.github.com/user", {
                redirect: "error",
                headers: {
                  authorization: "Bearer " + accessToken,
                  "user-agent": "PGArbor Login",
                },
                signal: AbortSignal.timeout(6000),
              });
              if (!res.ok) return null;
              const { id } = await res.json();
              if (!Number.isSafeInteger(id) || id <= 0) return null;
              const name = "gh." + id;
              return {
                data: { id },
                user: {
                  name,
                  email: name + "@users.pgarbor.invalid",
                  emailVerified: false,
                },
              };
            },
          },
        }
      : {},
    account: {
      updateAccountOnSignIn: false,
      accountLinking: {
        enabled: true,
        disableImplicitLinking: true,
        allowDifferentEmails: true,
        trustedProviders: ["github"],
      },
    },
    databaseHooks: {
      account: {
        create: {
          before: async (account) =>
            account.providerId === "github" ||
            account.providerId.startsWith("sso-")
              ? {
                  data: {
                    ...account,
                    accessToken: null,
                    refreshToken: null,
                    idToken: null,
                  },
                }
              : undefined,
        },
      },
    },
    onAPIError: { errorURL: env.ORIGIN + "/console?login=failed" },
  };
}
export async function login(request, env, auth, path, headers) {
  const root = env.ORIGIN + "/api/free";
  const success = env.ORIGIN + "/console";
  const failure = success + "?login=failed";
  if (path === "/callback/github" && request.method === "GET") {
    const out = new Headers({ location: failure });
    if (configured(env)) {
      try {
        const res = await auth.handler(
          new Request(root + path + new URL(request.url).search, { headers }),
        );
        if (res.headers.get("location") === success)
          out.set("location", success);
        for (const cookie of res.headers.getSetCookie())
          out.append("set-cookie", cookie);
      } catch {
        /* Only a fixed failure page may leave the gateway. */
      }
    }
    return new Response(null, { status: 303, headers: out });
  }
  if (path !== "/login/github" || request.method !== "POST" || !configured(env))
    return deny(404);
  if (headers.get("content-type") !== "application/json") return deny(415);
  const body = await request.json().catch(() => null);
  if (!["signup", "signin", "link", "unlink"].includes(body?.action))
    return deny(400);
  const session = await auth.api.getSession({ headers });
  if (session?.user.name.startsWith("work.")) return deny(403);
  const linking = body.action === "link" || body.action === "unlink";
  if (linking) {
    if (!session || headers.get("x-workspace-owner") !== session.user.id)
      return deny(403);
    if (!(await env.LINKS.limit({ key: session.user.id })).success)
      return deny(429);
    if (
      typeof body.password !== "string" ||
      !body.password ||
      body.password.length > 128
    )
      return deny(400);
    try {
      if (
        !(
          await auth.api.verifyPassword({
            headers,
            body: { password: body.password },
          })
        ).status
      )
        return deny(403);
      if (body.action === "unlink") {
        const github = (await auth.api.listUserAccounts({ headers })).find(
          (a) => a.providerId === "github",
        );
        if (!github) return deny(409);
        await auth.api.unlinkAccount({
          headers,
          body: { accountId: github.id },
        });
        return deny(204);
      }
    } catch {
      return deny(403);
    }
  } else if (session) return deny(409);
  const endpoint = linking ? "/link-social" : "/sign-in/social";
  headers.delete("content-length");
  const res = await auth.handler(
    new Request(root + endpoint, {
      method: "POST",
      headers,
      body: JSON.stringify({
        provider: "github",
        callbackURL: success,
        errorCallbackURL: failure,
        disableRedirect: true,
        requestSignUp: body.action === "signup",
      }),
    }),
  );
  if (!res.ok) return deny(res.status);
  const url = new URL((await res.json()).url);
  if (
    url.origin !== "https://github.com" ||
    url.pathname !== "/login/oauth/authorize"
  )
    return deny(502);
  const out = new Headers();
  for (const cookie of res.headers.getSetCookie())
    out.append("set-cookie", cookie);
  return Response.json({ url: url.href }, { headers: out });
}
