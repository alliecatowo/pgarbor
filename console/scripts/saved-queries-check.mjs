// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { browser, db } from "./email-login-fixture.mjs";
const path = "saved-queries";
async function account(username) {
  const call = browser();
  assert.equal(
    (await call("sign-up/email", { username, password: crypto.randomUUID() }))
      .status,
    200,
  );
  const { owner } = await (await call("me")).json();
  db.prepare(
    "INSERT INTO workspace(owner,name,revision,image) VALUES(?,'project',5,x'01')",
  ).run(owner);
  return {
    owner,
    send: (body, head = 5, target = owner) => call(path, body, target, head),
  };
}
const a = await account("juniper"),
  b = await account("cedar");
const create = {
  action: "create",
  title: "Sales",
  statement: "SELECT ' 🌳 ' as title;\n-- note",
};
assert.equal((await browser()(path, null, a.owner, 5)).status, 401);
assert.equal((await b.send(null, 5, a.owner)).status, 409);
assert.equal((await a.send(create, 4)).status, 409);
for (const invalid of [
  { statement: " " },
  { statement: "a".repeat(8193) },
  { statement: "a\0b" },
  { title: " " },
  { title: "a\nb" },
  { title: "a".repeat(65) },
])
  assert.equal((await a.send({ ...create, ...invalid })).status, 400);
assert.equal((await a.send(create)).status, 204);
assert.equal((await a.send({ ...create, title: " sales " })).status, 409);
const list = async (user, head) => {
  const r = await user.send(null, head);
  assert.match(r.headers.get("cache-control"), /no-store/);
  return (await r.json()).queries;
};
const [first] = await list(a);
assert.equal(first.statement, create.statement);
assert.deepEqual(await list(b), []);
const update = { ...first, action: "update", statement: "SELECT 2" };
const remove = { action: "delete", id: first.id, version: first.version };
assert.equal((await b.send(update)).status, 409);
assert.equal((await b.send(remove)).status, 409);
assert.equal((await a.send(update)).status, 204);
assert.equal((await a.send(update)).status, 409);
assert.equal((await a.send(remove)).status, 409);
for (let i = 1; i < 20; i++)
  assert.equal((await a.send({ ...create, title: "Query " + i })).status, 204);
assert.equal((await a.send({ ...create, title: "Full" })).status, 409);
assert.equal((await list(a)).length, 20);
assert.equal(db.prepare("SELECT count(*) n FROM request_meter").get().n, 0);
db.prepare("UPDATE workspace SET revision=6 WHERE owner=?").run(a.owner);
assert.equal((await a.send(null)).status, 409);
assert.equal((await a.send({ ...remove, version: 2 })).status, 409);
assert.equal((await a.send({ ...remove, version: 2 }, 6)).status, 204);
assert.equal((await list(a, 6)).length, 19);
db.prepare("DELETE FROM workspace WHERE owner=?").run(a.owner);
assert.equal(db.prepare("SELECT count(*) n FROM saved_query").get().n, 0);
console.log(
  "Private SQL library, limits, two writers, stale saves and cascade passed",
);
