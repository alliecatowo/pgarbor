// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { db, env } from "./cloud-test-db.mjs";
import { previewRemoval } from "../free/preview-removal.mjs";

db.exec(`INSERT INTO workspace(owner,name,revision,image) VALUES('alice','Base',4,x'01');
INSERT INTO cloud_preview(id,owner,name,source_revision,image,expires) VALUES('test','alice','copy',4,x'02',unixepoch()+800);
INSERT INTO cloud_org VALUES('org','alice','Studio');
INSERT INTO cloud_team VALUES('team','org','QA');
INSERT INTO team_member(id,team,recipient,accepted) VALUES('member','team','bob',1);
INSERT INTO preview_review(id,member,preview,recipient,revision,decision,note) VALUES('first','member','test','bob',1,'approved','private note');
INSERT INTO preview_sql_key(id,preview,digest,writable,expires,branch_name) VALUES('token-one','test','secret digest',1,unixepoch()+800,'main');
INSERT INTO preview_plan(owner,id,preview,revision,branch,expires,image) VALUES('alice','plan','test',1,'review',unixepoch()+300,x'03');
INSERT INTO preview_import VALUES('test',printf('%040d',1),'private sql');
INSERT INTO preview_audience VALUES('test','reserved');`);
const call = (guard, owner = "alice", revision = 1, database = env.DB) =>
  previewRemoval(
    new Request("https://example.org/api/free/previews/removal?id=test", {
      method: guard === undefined ? "GET" : "DELETE",
      headers: {
        "x-revision": String(revision),
        "content-type": "application/json",
      },
      body: guard === undefined ? undefined : JSON.stringify({ guard }),
    }),
    database,
    owner,
  );
const load = async () => (await call()).json();
assert.equal((await call(undefined, "bob")).status, 409);
assert.equal((await call(undefined, "alice", 2)).status, 409);
const first = await load();
assert.equal(first.apps[0].branch, "main");
assert.equal(first.reviews[0].decision, "approved");
assert.equal(first.plan, "review");
assert.equal(first.reserved, true);
assert.equal(first.imported.length, 40);
assert.doesNotMatch(
  JSON.stringify(first),
  /secret digest|private note|private sql/,
);
assert.equal((await call(first.guard, "bob")).status, 409);
assert.equal((await call(null)).status, 409);
for (const change of [
  "UPDATE preview_review SET note='updated'",
  "UPDATE preview_review SET decision='changes'",
  "UPDATE preview_import SET files='changed'",
  "DELETE FROM preview_plan",
  "UPDATE preview_sql_key SET id='token-two'",
  "DELETE FROM preview_audience",
]) {
  const { guard } = await load();
  db.exec(change);
  assert.equal((await call(guard)).status, 409, change);
}
const old = await load();
const race = {
  prepare(query) {
    if (query.startsWith("DELETE")) db.exec("DELETE FROM preview_review");
    return env.DB.prepare(query);
  },
};
assert.equal((await call(old.guard, "alice", 1, race)).status, 409);
const { guard } = await load();
db.exec("UPDATE preview_sql_key SET last_read=unixepoch()");
assert.equal((await call(guard)).status, 204);
assert.equal(
  db.prepare("SELECT count(*) AS n FROM preview_sql_key").get().n,
  0,
);
assert.equal(db.prepare("SELECT revision FROM workspace").get().revision, 4);
console.log(
  "Owner isolation, redaction, replacement, dependency races, cascade and source preservation passed",
);
