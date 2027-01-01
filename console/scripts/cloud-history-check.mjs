// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import {
  beginActivity,
  finishActivity,
  recentActivity,
} from "../free/activity.mjs";
import { consumeSQL } from "../free/github.mjs";
import { reserveQuery } from "../free/budget.mjs";
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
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
for (const file of readdirSync(new URL("../free/migrations/", import.meta.url))
  .filter((x) => x.endsWith(".sql"))
  .sort()) {
  if (file === "0012_repositories.sql") {
    db.exec(`
    INSERT INTO github_access(owner,id,repository,repository_id,repository_owner_id,previews) VALUES('alice','old','studio/legacy','12','15',1);
    INSERT INTO github_delivery VALUES('old','seen',unixepoch()+500);
    INSERT INTO cloud_preview(id,owner,connection,name,source_revision,revision,image,expires)
      SELECT 'pin',owner,'old','pr-4',revision,3,image,unixepoch()+600 FROM workspace WHERE owner='alice';
    INSERT INTO cloud_org VALUES('org','alice','Studio');
    INSERT INTO cloud_team VALUES('group','org','QA');
    INSERT INTO team_member(id,team,recipient,accepted) VALUES('member','group','bob',1);
    INSERT INTO preview_review VALUES('review','pin','member','bob',3,'approved','OK',unixepoch());
  `);
  }
  if (file === "0016_account_usage.sql")
    db.exec(
      "INSERT INTO query_budget(owner,day,used) VALUES('bob',date('now'),13)",
    );
  apply("migrations/" + file);
  if (file === "0016_account_usage.sql") {
    assert.equal(
      db
        .prepare(
          "SELECT units FROM request_meter WHERE owner='bob' AND scope='unclassified'",
        )
        .get().units,
      13,
    );
    db.exec("DELETE FROM query_budget;DELETE FROM request_meter");
  }
  if (file === "0012_repositories.sql") {
    assert.deepEqual(db.prepare("PRAGMA foreign_key_check").all(), []);
    const row = db
      .prepare("SELECT * FROM active_review WHERE id='review'")
      .get();
    assert.equal(row.decision, "approved");
    assert.equal(row.note, "OK");
    assert.equal(row.name, "studio/legacy · pr-4");
    assert.equal(
      db.prepare("SELECT queries FROM github_access WHERE id='old'").get()
        .queries,
      1,
    );
    assert.equal(
      db
        .prepare(
          "SELECT count(*) n FROM live_preview p JOIN workspace w ON w.owner=p.owner WHERE p.image=w.image AND length(p.image)=1048576",
        )
        .get().n,
      1,
    );
    assert.equal(
      db.prepare(consumeSQL).get("seen", 2000000000, "old"),
      undefined,
    );
    db.exec(
      "DELETE FROM github_access WHERE id='old';DELETE FROM cloud_org WHERE id='org'",
    );
    for (const table of ["preview_review", "cloud_preview", "github_delivery"])
      assert.equal(db.prepare("SELECT count(*) n FROM " + table).get().n, 0);
  }
}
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
assert.equal(
  start.get("save", 0, "console", null, null, null, null, "alice", 9, day, day),
  undefined,
);
const bob = start.get(
  "save",
  0,
  "console",
  null,
  null,
  null,
  null,
  "bob",
  1,
  day,
  day,
);
assert.equal(finish.run("ok", 10, 1, null, "alice", bob.id).changes, 0);
for (let i = 0; i < 245; i++) {
  const event = start.get(
    "run",
    0,
    "console",
    null,
    null,
    null,
    null,
    "alice",
    1,
    day,
    day,
  );
  finish.run("ok", i, 2, null, "alice", event.id);
}
assert.equal(activity.all("alice").length, 240);
assert.equal(activity.all("alice").at(-1).elapsed, 5);
assert.equal(activity.all("bob")[0].outcome, "pending");
const reserve = db.prepare(reserveQuery);
assert.equal(reserve.get(day, "project", "alice", 2), undefined);
for (let i = 1; i <= 120; i++)
  assert.equal(reserve.get(day, "project", "alice", 1).used, i);
assert.equal(reserve.get(day, "project", "alice", 1), undefined);
assert.equal(
  start.get("save", 0, "console", null, null, null, null, "alice", 1, day, day),
  undefined,
);
assert.equal(reserve.get(day, "project", "bob", 1).used, 1);
assert.equal(
  db.prepare("SELECT sum(units) n FROM request_meter WHERE owner='alice'").get()
    .n,
  120,
);
db.exec("UPDATE query_budget SET day=date('now','-1 day') WHERE owner='alice'");
assert.equal(reserve.get(day, "project", "alice", 1).used, 1);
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
await import("./usage-check.mjs");
await import("./hosted-shadow-check.mjs");
await import("./sql-token-check.mjs");
await import("./protection-check.mjs");
