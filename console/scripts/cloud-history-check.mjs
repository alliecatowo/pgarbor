// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import {
  beginActivity,
  finishActivity,
  recentActivity,
} from "../free/activity.mjs";
import { consumeSQL } from "../free/github.mjs";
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
apply("migrations/0003_activity.sql");
apply("migrations/0004_github.sql");
apply("migrations/0005_login.sql");
apply("migrations/0006_teams.sql");
apply("migrations/0007_editors.sql");
db.exec(
  "INSERT INTO github_access(owner,id,repository,repository_id,repository_owner_id) VALUES('alice','link','studio/api','30','15')",
);
const consume = db.prepare(consumeSQL);
assert.equal(consume.get("job", 2000000000, "link").connection, "link");
assert.equal(consume.get("job", 2000000000, "link"), undefined);
db.exec("UPDATE github_access SET expires=1");
assert.equal(consume.get("another", 2000000000, "link"), undefined);
const day = new Date().toISOString().slice(0, 10);
const start = db.prepare(beginActivity);
const finish = db.prepare(finishActivity);
const activity = db.prepare(recentActivity);
assert.equal(start.get("save", "console", "alice", 9, day), undefined);
const bob = start.get("save", "console", "bob", 1, day);
assert.equal(finish.run("ok", 10, 1, "alice", bob.id).changes, 0);
for (let i = 0; i < 245; i++) {
  const event = start.get("run", "console", "alice", 1, day);
  finish.run("ok", i, 2, "alice", event.id);
}
assert.equal(activity.all("alice").length, 240);
assert.equal(activity.all("alice").at(-1).elapsed, 5);
assert.equal(activity.all("bob")[0].outcome, "pending");
const reserve = db.prepare(reserveQuery);
assert.equal(reserve.get(day, "alice", 2), undefined);
for (let i = 1; i <= 120; i++)
  assert.equal(reserve.get(day, "alice", 1).used, i);
assert.equal(reserve.get(day, "alice", 1), undefined);
assert.equal(start.get("save", "console", "alice", 1, day), undefined);
assert.equal(reserve.get(day, "bob", 1).used, 1);
db.exec("UPDATE query_budget SET day=date('now','-1 day') WHERE owner='alice'");
assert.equal(reserve.get(day, "alice", 1).used, 1);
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
assert.deepEqual(activity.all("alice"), []);
assert.equal(
  db.prepare("SELECT count(*) AS n FROM github_delivery").get().n,
  0,
);
assert.equal(db.prepare("SELECT count(*) AS n FROM github_access").get().n, 0);
assert.deepEqual(list("bob"), [3, 2]);
db.exec("DELETE FROM user WHERE id='bob'");
assert.deepEqual(list("bob"), []);
assert.deepEqual(activity.all("bob"), []);
db.close();
console.log(
  "Cloud save history migration, capacity, isolation, rollback and cascading deletion passed",
);
