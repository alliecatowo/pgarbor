// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { db, env } from "./email-login-fixture.mjs";
import { clearExpiredMail } from "../free/email-login.mjs";
import worker from "../free/worker.mjs";
const ORIGIN = "https://pgarbor.vercel.app";
const password = randomBytes(24).toString("hex");
const email = "orchard@example.com";
const inbox = [];
function browser() {
  const cookies = new Map();
  return async (path, body, owner) => {
    const headers = new Headers({
      "content-type": "application/json",
      origin: ORIGIN,
      "x-pgarbor-gateway": env.GATEWAY,
      "x-pgarbor-client": "127.0.0.1",
    });
    if (owner) headers.set("x-workspace-owner", owner);
    if (cookies.size) headers.set("cookie", [...cookies.values()].join("; "));
    const res = await worker.fetch(
      new Request(ORIGIN + "/api/free/" + path, {
        method: body ? "POST" : "GET",
        headers,
        body: body && JSON.stringify(body),
      }),
      env,
    );
    for (const line of res.headers.getSetCookie()) {
      const first = line.split(";")[0],
        name = first.split("=")[0];
      if (first.endsWith("=")) cookies.delete(name);
      else cookies.set(name, first);
    }
    return res;
  };
}
const a = browser(),
  b = browser(),
  c = browser();
const ask = { action: "request", email };
assert.equal((await (await a("providers")).json()).email, false);
assert.equal((await a("login/email", ask)).status, 404);
env.LOGIN_FROM = "signin@example.org";
env.EMAIL = {
  send: async (msg) => {
    inbox.push(msg);
  },
};
assert.equal((await (await a("providers")).json()).email, true);
assert.equal(
  (await a("sign-up/email", { username: "orchard", password })).status,
  200,
);
const owner = (await (await a("me")).json()).owner;
assert.ok(owner);
const manage = (action, options = {}) =>
  a("security/email", { action, ...options }, owner);
const mailToken = (kind) => {
  const msg = inbox.shift();
  assert.equal(msg.to, email);
  assert.equal(msg.from, env.LOGIN_FROM);
  const prefix = ORIGIN + "/console/mail#" + kind + "=";
  const token = msg.text.split(prefix)[1];
  assert.match(token, /^[0-9a-f]{64}$/);
  assert.ok(msg.html.includes(prefix + token));
  assert.notEqual(
    db.prepare("SELECT digest FROM login_address WHERE owner=?").get(owner)
      .digest,
    token,
  );
  return token;
};
assert.equal(
  (await manage("enroll", { email, password: "wrong" })).status,
  403,
);
assert.equal(
  (await manage("enroll", { email: "test@users.pgarbor.invalid", password }))
    .status,
  400,
);
assert.equal((await manage("enroll", { email, password })).status, 204);
const confirmation = { action: "confirm", token: mailToken("enroll") };
assert.equal((await b("login/email", ask)).status, 202);
assert.equal(inbox.length, 0);
assert.equal(
  (await c("sign-in/email", { username: "orchard", password })).status,
  200,
);
assert.equal((await c("security/email", confirmation, owner)).status, 409);
assert.equal((await a("security/email", confirmation, "other")).status, 409);
assert.equal((await a("security/email", confirmation, owner)).status, 204);
assert.equal((await a("security/email", confirmation, owner)).status, 409);
const methods = await (await a("security", undefined, owner)).json();
assert.equal(methods.email.address, email);
assert.ok(methods.password);
assert.equal((await a("login/email", ask)).status, 409);
assert.equal(
  (await b("login/email", { ...ask, email: "unknown@example.com" })).status,
  202,
);
assert.equal(inbox.length, 0);
const issue = async (client) => {
  db.prepare("UPDATE login_address SET sent=0 WHERE owner=?").run(owner);
  const res = await client("login/email", ask);
  assert.equal(res.status, 202);
  assert.match(
    res.headers.get("set-cookie"),
    /^__Host-pgarbor-free\.mail=.*HttpOnly.*SameSite=Lax.*Secure/,
  );
  return { action: "redeem", token: mailToken("login") };
};
const login = await issue(b);
assert.equal((await b("login/email", ask)).status, 202);
assert.equal(inbox.length, 0);
assert.equal((await browser()("login/email", login)).status, 403);
assert.equal((await b("login/email", login)).status, 204);
assert.equal((await (await b("me")).json()).owner, owner);
assert.equal((await b("sign-out", {})).status, 200);
assert.equal((await b("login/email", login)).status, 403);
assert.equal(
  db
    .prepare(
      "SELECT count(*) AS n FROM account WHERE userId=? AND providerId='credential'",
    )
    .get(owner).n,
  1,
);
const stale = await issue(b);
db.prepare("UPDATE login_address SET sent=unixepoch()-601 WHERE owner=?").run(
  owner,
);
assert.equal((await b("login/email", stale)).status, 403);
const updated = await issue(b);
db.prepare(
  "UPDATE account SET password=password WHERE userId=? AND providerId='credential'",
).run(owner);
assert.equal((await b("login/email", updated)).status, 403);
const revoked = await issue(b);
const mail = env.EMAIL;
delete env.EMAIL;
assert.equal(
  (await (await a("security", undefined, owner)).json()).email.address,
  email,
);
assert.equal((await manage("remove", { password })).status, 204);
env.EMAIL = mail;
assert.equal((await b("login/email", revoked)).status, 403);
assert.equal((await b("internal/redeem-address", revoked)).status, 401);
assert.equal((await manage("enroll", { email, password })).status, 204);
mailToken("enroll");
db.prepare("UPDATE login_address SET sent=0 WHERE owner=?").run(owner);
await clearExpiredMail(env.DB);
assert.equal(db.prepare("SELECT count(*) AS n FROM login_address").get().n, 0);
db.prepare("UPDATE login_mail_budget SET attempts=10 WHERE owner=?").run(owner);
assert.equal((await manage("enroll", { email, password })).status, 503);
assert.equal(inbox.length, 0);
assert.equal((await a("sign-out", {})).status, 200);
assert.equal(db.prepare("SELECT count(*) AS n FROM login_address").get().n, 0);
console.log(
  "Email enrollment, session binding, private delivery, single use, expiry, revocation and password continuity passed",
);
