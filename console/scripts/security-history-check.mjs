// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { randomBytes, randomUUID } from "node:crypto";
import { browser, db, env } from "./email-login-fixture.mjs";

const alice = browser(),
  bob = browser(),
  guest = browser();
const password = randomBytes(20).toString("hex");
const path = "security/events";
for (const [client, username] of [
  [alice, "oak"],
  [bob, "sycamore"],
]) {
  assert.equal(
    (await client("sign-up/email", { username, password })).status,
    200,
  );
}
const owner = (await (await alice("me")).json()).owner;
const other = (await (await bob("me")).json()).owner;
const history = async (client = alice, id = owner) => {
  const res = await client(path, null, id);
  assert.equal(res.status, 200);
  assert.match(res.headers.get("cache-control"), /no-store/);
  const data = await res.json();
  assert.equal(data.version, 1);
  for (const entry of data.events) {
    assert.deepEqual(Object.keys(entry).sort(), [
      "action",
      "area",
      "event",
      "ref",
      "utc",
    ]);
    assert.match(entry.event, /^[0-9a-f]{32}$/);
    assert.match(entry.utc, /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$/);
    if (entry.ref !== null) assert.match(entry.ref, /^[a-f0-9]{8}$/);
  }
  return data.events;
};
assert.equal((await guest(path, null, owner)).status, 401);
assert.equal((await bob(path, null, owner)).status, 409);
assert.equal((await alice(path, {}, owner)).status, 404);
const baseline = await history();
assert.deepEqual(
  baseline.map((e) => e.action),
  ["Session started", "Password set"],
);
const untouched = await history(bob, other);
const run = (q, ...args) => db.prepare(q).run(...args);
const save = () =>
  run(
    "INSERT INTO workspace(owner,name,revision,image) VALUES(?,'confidential',1,x'01')",
    owner,
  );
db.exec("BEGIN");
save();
db.exec("ROLLBACK");
assert.deepEqual(await history(), baseline);
save();
const org = randomUUID(),
  team = randomUUID(),
  member = randomUUID(),
  editor = randomUUID();
run("INSERT INTO cloud_org VALUES(?,?,'classified')", org, owner);
run("INSERT INTO cloud_team VALUES(?,?,'sensitive')", team, org);
run(
  "INSERT INTO team_member(id,team,recipient) VALUES(?,?,?)",
  member,
  team,
  other,
);
run(
  "UPDATE team_member SET accepted=1,revision=1,expires=unixepoch()+600 WHERE id=?",
  member,
);
run(
  "INSERT INTO cloud_editor(id,member,owner,recipient) VALUES(?,?,?,?)",
  editor,
  member,
  owner,
  other,
);
const preview = randomUUID(),
  key = randomUUID();
run(
  "INSERT INTO cloud_preview(id,owner,name,source_revision,image,expires) VALUES(?,?,'private-branch',1,x'02',unixepoch()+600)",
  preview,
  owner,
);
run(
  "INSERT INTO preview_review(id,member,preview,recipient,revision) VALUES(?,?,?,?,1)",
  randomUUID(),
  member,
  preview,
  other,
);
run(
  "INSERT INTO preview_sql_key(id,preview,digest,writable,expires,vercel) VALUES(?,?,'secret-digest',1,unixepoch()+600,'private-policy')",
  key,
  preview,
);
run("DELETE FROM cloud_preview WHERE id=?", preview);
const grant = await alice("metrics/access", { password }, owner, 1);
assert.equal(grant.status, 200);
const { token, id } = await grant.json();
run("DELETE FROM metrics_key WHERE owner=?", owner);
const control = (action, id) =>
  alice("integrations", { action, id, password }, owner, 1);
assert.equal((await control("pause")).status, 204);
const paused = await history();
assert.equal((await control("resume", "0".repeat(32))).status, 409);
assert.deepEqual(await history(), paused);
const current = await (await alice("integrations", null, owner)).json();
assert.equal((await control("resume", current.pause.id)).status, 204);
assert.equal((await control("pause")).status, 204);
run("DELETE FROM workspace WHERE owner=?", owner);
const rows = await history();
assert.equal(rows.filter((e) => e.action === "Integrations resumed").length, 1);
assert.equal(rows.filter((e) => e.action === "Integrations paused").length, 2);
assert.deepEqual(
  rows.filter((e) => e.ref === id.slice(0, 8)).map((e) => e.action),
  ["Monitoring token removed", "Monitoring token added"],
);
assert.deepEqual(
  rows.filter((e) => e.ref === key.slice(0, 8)).map((e) => e.action),
  [
    "Preview access removed with preview",
    "Preview Vercel grant (read and save) added",
  ],
);
for (const action of [
  "Team invitation accepted",
  "Save shared",
  "Editor access added",
  "Preview review access added",
  "Project removed",
])
  assert(
    rows.some((e) => e.action === action),
    action,
  );
for (const secret of [
  password,
  other,
  owner,
  token,
  id,
  current.pause.id,
  "secret-digest",
  "confidential",
  "sensitive",
  "classified",
  "private-branch",
  "private-policy",
])
  assert(!JSON.stringify(rows).includes(secret));
assert.deepEqual(await history(bob, other), untouched);
for (let i = 0; i < 102; i++) {
  run(
    "INSERT INTO account_recovery VALUES(?,?,unixepoch()+50)",
    owner,
    randomBytes(32).toString("hex"),
  );
  run("DELETE FROM account_recovery WHERE owner=?", owner);
}
const retained = await history();
assert.equal(retained.length, 200);
assert.equal(new Set(retained.map((e) => e.event)).size, 200);
assert(
  retained.every(
    (e, i) =>
      e.action === (i % 2 ? "Recovery code added" : "Recovery code removed"),
  ),
);
const review = async () =>
  (await alice("security/removal", null, owner)).json();
const initial = await review();
run(
  "INSERT INTO workspace(owner,name,revision,image) VALUES(?,'Orders',7,x'01')",
  owner,
);
run(
  "INSERT INTO saved_query(id,owner,title,statement) VALUES(?,?,'secret title','private sql')",
  randomUUID(),
  owner,
);
const scoped = await review();
assert.equal(scoped.organization, "classified");
assert.equal(scoped.project.revision, 7);
assert.equal(scoped.queries, 1);
assert(!JSON.stringify(scoped).includes("secret title"));
assert(!JSON.stringify(scoped).includes("private sql"));
assert.equal(scoped.teams, 1);
assert.equal(scoped.members, 1);
assert(!JSON.stringify(scoped).includes(other));
const remove = async (guard) =>
  (await alice("delete-user", { password, guard }, owner)).status;
assert.equal(await remove(initial.guard), 409);
run("UPDATE team_member SET id=? WHERE id=?", randomUUID(), member);
assert.equal(await remove(scoped.guard), 409);
// Simulate an edit after the password check and before the guarded write.
const prepare = env.DB.prepare;
let raced = false;
try {
  env.DB.prepare = (sql) => {
    if (sql.startsWith("DELETE FROM user AS u")) {
      raced = true;
      run("UPDATE saved_query SET version=version+1 WHERE owner=?", owner);
    }
    return prepare(sql);
  };
  assert.equal(await remove((await review()).guard), 409);
  assert(raced);
} finally {
  env.DB.prepare = prepare;
}
assert.equal(await remove((await review()).guard), 200);
assert.equal(
  db.prepare("SELECT count(*) AS n FROM cloud_org WHERE owner=?").get(owner).n,
  0,
);
assert.equal(
  db.prepare("SELECT count(*) n FROM security_event WHERE owner=?").get(owner)
    .n,
  0,
);
assert.deepEqual(await history(bob, other), untouched);
console.log(
  "Private history, grant changes, cascades, rollback, stale resume, retention and deletion passed",
);
