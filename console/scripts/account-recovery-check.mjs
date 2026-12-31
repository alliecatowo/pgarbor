// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { browser, db, env } from "./email-login-fixture.mjs";
const a = browser(),
  b = browser(),
  other = browser(),
  visitor = browser();
const secret = () => randomBytes(24).toString("hex");
const username = "birch",
  password = secret(),
  newPassword = secret();
const credentials = { username, password };
assert.equal((await a("sign-up/email", credentials)).status, 200);
assert.equal((await b("sign-in/email", credentials)).status, 200);
assert.equal(
  (await other("sign-up/email", { username: "pine", password })).status,
  200,
);
const owner = (await (await a("me")).json()).owner;
const manage = (action = "create", pw = password) =>
  a("security/recovery", { action, password: pw }, owner);
const issue = async (pw) => {
  const result = await manage("create", pw);
  assert.equal(result.status, 200);
  const { code, expires } = await result.json();
  assert.match(code, /^pgar_[a-f0-9]{64}$/);
  assert(expires > Date.now() / 1000 + 179 * 86400);
  const info = await (await a("security", null, owner)).json();
  assert.equal(info.recoveryExpires, expires);
  const stored = db
    .prepare("SELECT digest FROM account_recovery WHERE owner=?")
    .get(owner).digest;
  assert(!code.includes(stored));
  assert(!JSON.stringify(info).includes(stored));
  assert(!JSON.stringify(info).includes(code));
  return code;
};
const recover = (code, overrides = {}) =>
  visitor("recover", { username, code, newPassword, ...overrides });
assert.equal((await manage("create", secret())).status, 403);
assert.equal(
  (await other("security/recovery", { action: "create", password }, owner))
    .status,
  409,
);
const disabled = await issue();
assert.equal((await manage("revoke")).status, 204);
assert.equal((await recover(disabled)).status, 400);
const expired = await issue();
db.prepare("UPDATE account_recovery SET expires=0 WHERE owner=?").run(owner);
assert.equal((await recover(expired)).status, 400);
const previous = await issue();
const key = await issue();
assert.equal((await recover(previous)).status, 400);
assert.equal((await recover(key, { username: "pine" })).status, 400);
assert.equal((await recover(key, { newPassword: "short" })).status, 400);
assert.equal(
  (await a("recover", { username, code: key, newPassword })).status,
  409,
);
const limit = env.LINKS;
env.LINKS = { limit: () => ({ success: false }) };
assert.equal((await recover(key)).status, 429);
assert.equal((await manage()).status, 429);
env.LINKS = limit;
const results = await Promise.all([recover(key), recover(key)]);
assert.deepEqual(results.map((r) => r.status).sort(), [204, 400]);
for (const client of [a, b, visitor])
  assert.equal((await client("me")).status, 401);
assert.equal((await other("me")).status, 200);
assert.equal((await recover(key)).status, 400);
assert.notEqual((await a("sign-in/email", credentials)).status, 200);
assert.equal(
  (await a("sign-in/email", { username, password: newPassword })).status,
  200,
);
const finalCode = await issue(newPassword);
assert.equal(
  (
    await a(
      "change-password",
      { currentPassword: newPassword, newPassword: password },
      owner,
    )
  ).status,
  200,
);
assert.equal((await recover(finalCode)).status, 400);
await issue();
const review = await a("security/removal", null, owner);
assert.equal(review.status, 200);
assert.match(review.headers.get("cache-control"), /no-store/);
const { guard } = await review.json();
assert.equal((await a("delete-user", { password, guard })).status, 409);
assert.equal((await other("security/removal", null, owner)).status, 409);
assert.equal(
  (await other("delete-user", { password, guard }, owner)).status,
  409,
);
assert.equal((await a("delete-user", { password }, owner)).status, 409);
assert.equal(
  (await a("delete-user", { password: secret(), guard }, owner)).status,
  403,
);
assert.equal((await a("me")).status, 200);
assert.equal((await a("delete-user", { password, guard }, owner)).status, 200);
assert.equal((await a("me")).status, 401);
assert.equal((await other("me")).status, 200);
assert.equal(db.prepare("SELECT count(*) n FROM account_recovery").get().n, 0);
console.log(
  "Recovery issuance, expiry, rotation, throttle, simultaneous use, isolation, session invalidation, password change and deletion passed",
);

// Exercise the real provider and capacity trigger in an isolated database.
db.exec('DELETE FROM "rateLimit"');
const signup = () => browser()("sign-up/email", { username: "pine", password });
const duplicate = await signup();
assert.equal(duplicate.status, 422);
assert.deepEqual(await duplicate.json(), { code: "username_unavailable" });
await signup();
await signup();
const limited = await signup();
assert.equal(limited.status, 429);
assert(Number(limited.headers.get("retry-after")) > 0);
assert.equal(await limited.text(), "");
db.exec('DELETE FROM "rateLimit"');
const present = db.prepare("SELECT count(*) AS n FROM user").get().n;
for (let i = present; i < 100; i++) {
  const id = "fixture" + i;
  db.prepare(
    "INSERT INTO user(id,name,email,emailVerified,createdAt,updatedAt) VALUES(?,?,?,0,0,0)",
  ).run(id, id, id + "@example.invalid");
}
const full = await browser()("sign-up/email", credentials);
assert.equal(full.status, 503);
assert.deepEqual(await full.json(), { code: "pilot_full" });
assert.equal(
  (await browser()("sign-in/email", { username: "pine", password })).status,
  200,
);
assert.equal(db.prepare("SELECT count(*) AS n FROM user").get().n, 100);
console.log(
  "Signup conflict, retry interval, capacity and existing sign-in passed",
);
