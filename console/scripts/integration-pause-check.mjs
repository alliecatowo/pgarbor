// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { db, env, browser } from "./email-login-fixture.mjs";
const user = browser();
const password = randomBytes(20).toString("hex");
assert.equal(
  (await user("sign-up/email", { username: "willow", password })).status,
  200,
);
const { owner } = await (await user("me")).json();
const inspect = async () => (await user("integrations", null, owner)).json();
const change = async (action, id, revision = 7, pw = password) =>
  (await user("integrations", { action, id, password: pw }, owner, revision))
    .status;
const run = (text) => db.prepare(text).run(owner);
run(
  "INSERT INTO workspace(owner,name,revision,image) VALUES(?,'Private',7,x'01')",
);
assert.equal(await change("pause", null, 7, "wrong"), 403);
assert.equal(await change("pause", null, 8), 409);
assert.equal((await inspect()).pause, null);
assert.equal(await change("pause"), 204);
assert.equal(await change("pause"), 409);
const first = (await inspect()).pause;
run(
  "INSERT INTO cloud_preview(owner,id,name,source_revision,image,expires) VALUES(?,'preview','test',7,x'02',unixepoch()+3600)",
);
let last = first.id;
for (const statement of [
  "INSERT INTO sql_key(owner,id,writable,digest) VALUES(?,'app',1,'private1')",
  "INSERT INTO metrics_key(owner,id,digest) VALUES(?,'metric','private2')",
  "INSERT INTO preview_sql_key(preview,id,writable,digest,expires) SELECT id,'client',0,'private3',expires FROM cloud_preview WHERE owner=?",
  "INSERT INTO github_access(owner,id,repository,repository_id,repository_owner_id) VALUES(?,'repo','studio/db','12','13')",
  "INSERT INTO github_backup(owner,id,repository,repository_id,repository_owner_id,recipient) VALUES(?,'archive','studio/db','12','13','private4')",
]) {
  run(statement);
  const { pause } = await inspect();
  assert.notEqual(pause.id, last);
  assert.equal(pause.started, first.started);
  assert.equal(await change("resume", last), 409);
  last = pause.id;
}
const current = await inspect();
assert.equal(current.apps.length, 2);
assert.equal(current.monitoring.length, 1);
assert.equal(current.repositories.length, 1);
assert.equal(current.backup.repository, "studio/db");
assert(!JSON.stringify(current).includes("private"));
const enabled = () =>
  db.prepare("SELECT count(*) n FROM enabled_sql_key").get().n;
assert.equal(enabled(), 0);
assert.equal(await change("resume", last, 8), 409);
const limit = env.LINKS;
env.LINKS = { limit: () => ({ success: false }) };
assert.equal(await change("resume", last), 429);
env.LINKS = limit;
assert.equal(await change("resume", last), 204);
assert.equal(enabled(), 2);
assert.equal(await change("pause"), 204);
assert.equal(await change("resume", last), 409);
run("DELETE FROM workspace WHERE owner=?");
assert.equal((await inspect()).pause, null);
console.log(
  "Integration grants, stale review, stale revision, throttle, replay, credential privacy and cleanup passed",
);
