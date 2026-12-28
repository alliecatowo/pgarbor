// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { db, env } from "./cloud-test-db.mjs";
import { manageTokens, appQuery } from "../free/tokens.mjs";
import { cloudQuery } from "../free/query.mjs";
import { scrape } from "../free/metrics.mjs";
db.exec(
  "INSERT INTO workspace(owner,name,revision,image) VALUES('eve','Private',1,x'01')",
);
const url = "https://example.invalid/api/free/sql";
const auth = {
  api: { verifyPassword: ({ body }) => ({ status: body.password === "test" }) },
};
const manage = (method, body, owner = "eve") =>
  manageTokens(
    new Request(url + "/access", {
      method,
      headers: { "content-type": "application/json", "x-revision": "1" },
      body: JSON.stringify(body),
    }),
    env,
    owner,
    auth,
    "sql",
  );
const issue = (writable, password = "test") =>
  manage("POST", { password, writable });
assert.equal((await issue(true, "bad")).status, 403);
assert.equal((await issue("false")).status, 400);
const one = await (await issue(false)).json();
const two = await (await issue(true)).json();
assert.equal((await issue(true)).status, 409);
assert.equal((await manage("DELETE", { id: two.id }, "bob")).status, 404);
assert(!JSON.stringify(await (await manage("GET")).json()).includes("pgas_"));
const read = { sql: "SELECT 1" };
const save = { ...read, save: true, revision: 1 };
const query = (token, body = read) =>
  appQuery(
    new Request(url, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer " + token,
      },
      body: JSON.stringify(body),
    }),
    env,
    cloudQuery,
  );
for (const params of [
  null,
  {},
  1,
  "a",
  [1],
  [true],
  ["a\0b"],
  ["\ud800"],
  Array(129).fill(null),
]) {
  assert.equal((await query(one.token, { ...read, params })).status, 400);
}
assert.equal((await query(one.token, save)).status, 403);
assert.equal((await query(two.token, { ...save, revision: 2 })).status, 409);
assert.equal((await query(two.token, { ...read, owner: "bob" })).status, 400);
assert.equal(
  (await query(two.token, { ...read, change: { kind: "fork" } })).status,
  400,
);
assert.equal((await query(two.token.replace("pgas_", "pgam_"))).status, 401);
assert.equal(
  (
    await scrape(
      new Request(url, { headers: { authorization: "Bearer " + two.token } }),
      env.DB,
    )
  ).status,
  401,
);
db.prepare("UPDATE sql_key SET expires=unixepoch() WHERE id=?").run(one.id);
assert.equal((await query(one.token)).status, 401);
env.COMPUTE = {
  query: async () => {
    assert.equal((await manage("DELETE", { id: two.id })).status, 204);
    return { image: new Uint8Array([2]), results: [] };
  },
};
assert.equal((await query(two.token, save)).status, 401);
assert.equal(
  db.prepare("SELECT revision FROM workspace WHERE owner='eve'").get().revision,
  1,
);
assert.equal(
  db.prepare("SELECT outcome FROM cloud_activity WHERE owner='eve'").get()
    .outcome,
  "conflict",
);
const third = await (await issue(true)).json();
db.exec("UPDATE query_budget SET used=120 WHERE owner='eve'");
assert.equal((await query(third.token)).status, 429);
db.exec("DELETE FROM workspace WHERE owner='eve'");
assert.equal((await query(third.token)).status, 401);
console.log(
  "SQL token scopes, owner isolation, quota, expiry, in-flight revocation and deletion passed",
);
