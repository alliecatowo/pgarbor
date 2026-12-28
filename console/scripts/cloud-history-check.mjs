// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { reserveQuery } from "../free/budget.mjs";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";

const db = new DatabaseSync(":memory:");
const apply = (file) =>
  db.exec(readFileSync(new URL("../free/" + file, import.meta.url), "utf8"));
apply("schema.sql");
for (const id of ["alice", "bob"]) {
  db.prepare(
    "INSERT INTO user(id,name,email,emailVerified,createdAt,updatedAt) VALUES(?,?,?,0,0,0)",
  ).run(id, id, id + "@example.invalid");
  db.prepare(
    "INSERT INTO workspace(owner,name,revision,image) VALUES(?,?,1,?)",
  ).run(id, id, Buffer.alloc(1048576));
}
apply("migrations/0001_history.sql");
apply("migrations/0002_queries.sql");
const reserve = db.prepare(reserveQuery);
for (let i = 1; i <= 120; i++) assert.equal(reserve.get("alice").used, i);
assert.equal(reserve.get("alice"), undefined);
assert.equal(reserve.get("bob").used, 1);
db.exec("UPDATE query_budget SET day=date('now','-1 day') WHERE owner='alice'");
assert.equal(reserve.get("alice").used, 1);
const save = db.prepare(
  "UPDATE workspace SET revision=revision+1,image=? WHERE owner=? AND revision=?",
);
const list = (id) =>
  db
    .prepare(
      "SELECT revision FROM workspace_history WHERE owner=? ORDER BY revision DESC",
    )
    .all(id)
    .map((r) => r.revision);
assert.equal(save.run(Buffer.alloc(1048576), "alice", 1).changes, 1);
assert.deepEqual(list("alice"), []);
for (const id of ["alice", "bob"]) {
  const first = id === "alice" ? 2 : 1;
  for (let i = first; i < first + 3; i++)
    assert.equal(save.run(Buffer.alloc(1048576, i), id, i).changes, 1);
  assert.deepEqual(list(id), [first + 2, first + 1]);
}
assert.equal(save.run(Buffer.from("stale"), "alice", 2).changes, 0);
assert.deepEqual(list("alice"), [4, 3]);
db.exec(
  "CREATE TRIGGER reject_history BEFORE INSERT ON workspace_history BEGIN SELECT RAISE(ABORT,'history failure'); END;",
);
assert.throws(
  () => save.run(Buffer.from("bad"), "alice", 5),
  /history failure/,
);
assert.equal(
  db.prepare("SELECT revision FROM workspace WHERE owner='alice'").get()
    .revision,
  5,
);
db.exec("DELETE FROM workspace WHERE owner='alice'");
assert.deepEqual(list("alice"), []);
assert.deepEqual(list("bob"), [3, 2]);
db.exec("DELETE FROM user WHERE id='bob'");
assert.deepEqual(list("bob"), []);
db.close();
console.log(
  "Cloud save history migration, capacity, isolation, rollback and cascading deletion passed",
);
