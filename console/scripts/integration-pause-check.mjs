// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { accountTag, changes, readBaseline } from "../lib/access-diff.ts";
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
run(
  "INSERT INTO sql_key(owner,id,writable,digest,expires) VALUES(?,'expired',0,'old',unixepoch()-1)",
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
const review = () => user("security/access", null, owner);
assert.equal((await browser()("security/access", null, owner)).status, 401);
assert.equal((await user("security/access", null, "bob")).status, 409);
run("INSERT INTO cloud_org VALUES('org',?,'Orchard')");
run("INSERT INTO branch_protection VALUES(?,'main','abbacafe')");
db.exec(`
  INSERT INTO cloud_team VALUES('qa','org','QA');
  INSERT INTO team_member(id,team,recipient,accepted) VALUES('bob-qa','qa','bob',1);
  INSERT INTO preview_review(id,preview,member,recipient,revision,note) VALUES('review','preview','bob-qa','bob',1,'private feedback');
  INSERT INTO workspace(owner,name,revision,image) VALUES('alice','Unrelated',1,x'01');
  INSERT INTO cloud_org VALUES('other','alice','Other');
  INSERT INTO cloud_team VALUES('secret','other','private team');
  INSERT INTO metrics_key(owner,id,digest) VALUES('alice','private token','private digest');
`);
run(
  "INSERT INTO team_member(id,team,recipient,accepted) VALUES('incoming','secret',?,1)",
);
run(
  "INSERT INTO cloud_editor(id,owner,member,recipient) VALUES('edit',?,'bob-qa','bob')",
);
const result = await review();
assert.match(result.headers.get("cache-control"), /no-store/);
const report = await result.json();
assert.equal(report.organization, "Orchard");
assert.deepEqual(report.protectedBranches, ["main"]);
assert.equal(report.grants.length, 7);
assert.equal(report.grants.filter((g) => g.paused).length, 5);
assert.equal(report.grants.filter((g) => g.save).length, 2);
assert(report.grants.some((g) => g.access === "Editor" && !g.paused));
assert(report.grants.some((g) => g.access === "Preview review" && !g.paused));
assert(
  !/private|expired|digest|recipient|Unrelated/.test(
    JSON.stringify(report.grants),
  ),
);
db.exec("DELETE FROM team_member WHERE id='bob-qa'");
assert.equal((await (await review()).json()).grants.length, 5);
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
const currentReview = {
  ...(await (await review()).json()),
  accountTag: await accountTag(owner),
};
assert(currentReview.grants.every((g) => !g.paused));
const before = readBaseline(
  JSON.stringify({ ...report, accountTag: await accountTag(owner) }),
  currentReview,
);
const diff = changes(before, currentReview);
assert.deepEqual(diff.policies, ["Integrations resumed"]);
assert.equal(diff.added.length, 5);
assert.equal(diff.removed.length, 7);
assert(diff.removed.some((g) => g.access === "Preview review"));
const policy = changes(before, {
  ...before,
  requireTeamSso: true,
  protectedBranches: ["review"],
});
assert.deepEqual(policy.policies, [
  "Team SSO now required",
  "Protection added · review",
  "Protection removed · main",
]);
assert.deepEqual(
  changes(before, { ...before, grants: before.grants.toReversed() }),
  { added: [], removed: [], policies: [] },
);
const extra = before.grants[0];
assert.deepEqual(
  changes(before, { ...before, grants: [extra, ...before.grants] }).added,
  [extra],
);
for (const bad of [
  { project: "Other" },
  { version: 2 },
  { accountTag: await accountTag("other") },
  { captured: currentReview.captured + 1 },
  { revision: currentReview.revision + 1 },
  { protectedBranches: [3] },
  { grants: [null] },
  { grants: [{ ...extra, expires: "soon" }] },
  { grants: [{ ...extra, save: 1 }] },
]) {
  assert.throws(() =>
    readBaseline(JSON.stringify({ ...report, ...bad }), currentReview),
  );
}
console.log(
  "Access scope and policy changes, duplicates, reorder and invalid files passed",
);
assert.equal(await change("pause"), 204);
assert.equal(await change("resume", last), 409);
run("DELETE FROM workspace WHERE owner=?");
assert.equal((await review()).status, 404);
assert.equal((await inspect()).pause, null);
console.log(
  "Integration grants, stale review, stale revision, throttle, replay, credential privacy and cleanup passed",
);
