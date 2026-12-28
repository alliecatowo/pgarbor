// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { betterAuth } from "better-auth";
import { DatabaseSync } from "node:sqlite";
import { randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";
import { loginOptions, login } from "../free/login.mjs";
const db = new DatabaseSync(":memory:");
for (const file of ["schema.sql", "migrations/0005_login.sql"])
  db.exec(readFileSync(new URL("../free/" + file, import.meta.url), "utf8"));
const env = {
  ORIGIN: "https://pgarbor.vercel.app",
  GITHUB_CLIENT_ID: "fixture",
  GITHUB_CLIENT_SECRET: "fixture-secret",
  LINKS: { limit: async () => ({ success: true }) },
};
const auth = betterAuth({
  ...loginOptions(env),
  baseURL: env.ORIGIN,
  basePath: "/api/free",
  secret: randomBytes(32).toString("hex"),
  database: db,
  advanced: { cookiePrefix: "pgarbor-free" },
  emailAndPassword: { enabled: true, minPasswordLength: 15 },
  logger: { disabled: true },
});
let id = 12345;
globalThis.fetch = async (url) => {
  if (String(url) === "https://github.com/login/oauth/access_token")
    return Response.json({
      access_token: "fixture-token",
      token_type: "bearer",
      refresh_token: "fixture-refresh",
    });
  if (String(url) === "https://api.github.com/user")
    return Response.json({
      id,
      login: "local",
      email: "local@users.pgarbor.invalid",
    });
  throw Error("Unexpected upstream");
};
const password = randomBytes(18).toString("hex");
const headers = new Headers({
  origin: env.ORIGIN,
  "content-type": "application/json",
});
function cookies(response) {
  const values = new Map(
    (headers.get("cookie") || "")
      .split("; ")
      .filter(Boolean)
      .map((c) => [c.split("=")[0], c]),
  );
  for (const cookie of response.headers.getSetCookie()) {
    const pair = cookie.split(";")[0],
      name = pair.split("=")[0];
    assert.match(name, /^__Secure-pgarbor-free\./);
    if (pair.endsWith("=")) values.delete(name);
    else values.set(name, pair);
  }
  headers.set("cookie", [...values.values()].join("; "));
}
async function send(path, body) {
  const req = new Request(env.ORIGIN + "/api/free" + path, {
    headers,
    method: body ? "POST" : "GET",
    body: body && JSON.stringify(body),
  });
  const response = await login(
    req,
    env,
    auth,
    path.split("?")[0],
    new Headers(headers),
  );
  cookies(response);
  return response;
}
async function start(action) {
  const res = await send("/login/github", {
    action,
    password,
    callbackURL: "https://wrong.invalid",
  });
  assert.equal(res.status, 200);
  const url = new URL((await res.json()).url);
  assert.equal(
    url.searchParams.get("redirect_uri"),
    env.ORIGIN + "/api/free/callback/github",
  );
  assert.equal(url.searchParams.get("code_challenge_method"), "S256");
  assert(!url.searchParams.get("scope"));
  return "/callback/github?code=fixture&state=" + url.searchParams.get("state");
}
const session = () => auth.api.getSession({ headers });
const finish = async (path, success = true) => {
  const res = await send(path);
  assert.equal(
    res.headers.get("location"),
    env.ORIGIN + "/console" + (success ? "" : "?login=failed"),
  );
};
const local = await auth.api.signUpEmail({
  headers,
  body: { name: "local", email: "local@users.pgarbor.invalid", password },
  asResponse: true,
});
cookies(local);
const owner = (await session()).user.id;
headers.set("x-workspace-owner", owner);
assert.equal(
  (await send("/login/github", { action: "link", password: "bad" })).status,
  403,
);
await finish(await start("link"));
assert.equal((await auth.api.listUserAccounts({ headers })).length, 2);
headers.delete("cookie");
await finish(await start("signin"));
assert.equal((await session()).user.id, owner);
assert.equal(
  (await send("/login/github", { action: "unlink", password })).status,
  204,
);
headers.delete("cookie");
await finish(await start("signin"), false);
assert.equal(await session(), null);
id = 54321;
const path = await start("signup");
await finish(path);
assert.equal((await session()).user.name, "gh.54321");
await finish(path, false);
assert.equal(
  (await auth.api.setPassword({ headers, body: { newPassword: password } }))
    .status,
  true,
);
const row = db
  .prepare(
    "SELECT accessToken,refreshToken,idToken FROM account WHERE providerId='github'",
  )
  .get();
assert.deepEqual(Object.values(row), [null, null, null]);
assert.equal(db.prepare("SELECT count(*) AS n FROM user").get().n, 2);
console.log(
  "GitHub OAuth signup, explicit linking, password, token redaction, sign-in, unlink and single-use callback passed",
);
