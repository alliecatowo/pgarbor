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

// Same owner and PR number, different connections. No token may select its own target.
const p = crypto.randomUUID(),
  sibling = crypto.randomUUID();
db.exec(`
INSERT INTO workspace(owner,name,revision,image) VALUES('eve','Source',1,x'01');
UPDATE query_budget SET used=0 WHERE owner='eve';
INSERT INTO github_access(owner,id,repository,repository_id,repository_owner_id,previews) VALUES
 ('eve','first','studio/web','21','15',1),('eve','second','studio/ui','22','15',1);
INSERT INTO cloud_preview(owner,connection,id,name,source_revision,image,expires) VALUES
 ('eve','first','${p}','pr-7',1,x'02',unixepoch()+300),
 ('eve','second','${sibling}','pr-7',1,x'03',unixepoch()+400);`);
const managePreview = (
  target,
  method = "POST",
  data = { password: "test", writable: true },
  owner = "eve",
  revision = 1,
) =>
  manageTokens(
    new Request(
      "https://example.invalid/api/free/previews/access?id=" + target,
      {
        method,
        headers: {
          "content-type": "application/json",
          "x-revision": String(revision),
        },
        body: JSON.stringify(data),
      },
    ),
    env,
    owner,
    auth,
    "preview",
  );
assert.equal((await managePreview("")).status, 400);
assert.equal((await managePreview(p, "POST", undefined, "bob")).status, 409);
assert.equal((await managePreview(p, "POST", undefined, "eve", 2)).status, 409);
const a = await (await managePreview(p)).json();
const b = await (await managePreview(sibling)).json();
assert.equal(
  a.keys[0].expires,
  db.prepare("SELECT expires FROM cloud_preview WHERE id=?").get(p).expires,
);
assert.equal(
  (await managePreview(sibling, "DELETE", { id: a.id })).status,
  404,
);
assert.equal(
  (await managePreview(p, "DELETE", { id: a.id }, "bob")).status,
  404,
);
const otherKey = await (await managePreview(p)).json();
assert.equal((await managePreview(p)).status, 409);
assert.equal((await query(a.token, { ...read, preview: sibling })).status, 400);
let before;
env.COMPUTE = {
  query: async (bytes) => {
    before = bytes[0];
    return { image: new Uint8Array([4]), results: [] };
  },
};
assert.equal((await query(a.token, save)).status, 200);
assert.equal(before, 2);
assert.equal((await query(b.token)).status, 200);
assert.equal(before, 3);
assert.equal(
  db.prepare("SELECT hex(image) current FROM workspace WHERE owner='eve'").get()
    .current,
  "01",
);
assert.equal(
  db.prepare("SELECT hex(image) current FROM cloud_preview WHERE id=?").get(p)
    .current,
  "04",
);
assert.equal((await query(a.token, save)).status, 409);
env.COMPUTE.query = async () => {
  await managePreview(p, "DELETE", { id: a.id });
  return { image: new Uint8Array([5]), results: [] };
};
assert.equal((await query(a.token, { ...save, revision: 2 })).status, 401);
assert.equal(
  db.prepare("SELECT revision FROM cloud_preview WHERE id=?").get(p).revision,
  2,
);
db.exec("UPDATE github_access SET expires=unixepoch() WHERE id='second'");
assert.equal((await query(b.token)).status, 401);
db.exec("DELETE FROM github_access WHERE id='first'");
assert.equal((await query(otherKey.token)).status, 401);
assert.equal(
  db.prepare("SELECT count(*) n FROM preview_sql_key WHERE preview=?").get(p).n,
  0,
);
console.log(
  "Preview app owner, PR isolation, rotation, guarded write, connection expiry and revocation passed",
);
