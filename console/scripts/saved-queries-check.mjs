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
const restore = (queries) => ({ action: "restore", queries });
const sample = [
  { title: "  Daily ", statement: "DROP TABLE ignored;" },
  { title: "New", statement: "-- 🌳\nSELECT 1;" },
];
for (const bad of [
  null,
  [],
  [false],
  [...sample, { title: "nEW ", statement: "a" }],
  [...sample, { title: "bad", statement: "\0" }],
  Array(21).fill(create),
]) {
  assert.equal((await a.send(restore(bad))).status, 400);
}
assert.equal((await a.send(restore(sample), 4)).status, 409);
assert.equal((await b.send(restore(sample), 5, a.owner)).status, 409);
assert.equal(
  (
    await a.send(
      restore([...sample, { title: "sALES", statement: "SELECT 1;" }]),
    )
  ).status,
  409,
);
assert.deepEqual(await list(a), [first]);
const outcomes = await Promise.all([
  b.send(restore(sample)),
  b.send(restore(sample)),
]);
assert.deepEqual(outcomes.map((r) => r.status).sort(), [204, 409]);
const imported = await list(b);
assert.deepEqual(
  imported.map(({ title, statement }) => ({ title, statement })),
  sample.map((q) => ({ ...q, title: q.title.trim() })),
);
assert(imported.every((q) => q.version === 1));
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
assert.equal((await a.send(restore(sample), 6)).status, 409);
assert.equal((await list(a, 6)).length, 19);
db.prepare("DELETE FROM saved_query WHERE owner=?").run(b.owner);
const full = Array.from({ length: 20 }, (_, i) => ({
  title: "batch " + i,
  statement: "🗂".repeat(4096),
}));
assert.equal((await b.send(restore(full))).status, 204);
assert.equal((await list(b)).length, 20);
db.prepare("DELETE FROM workspace WHERE owner=?").run(b.owner);
db.prepare("DELETE FROM workspace WHERE owner=?").run(a.owner);
assert.equal(db.prepare("SELECT count(*) n FROM saved_query").get().n, 0);
console.log(
  "Private SQL library, limits, two writers, stale saves and cascade passed",
);
