// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { db, env } from "./cloud-test-db.mjs";
import assert from "node:assert/strict";
import { cloudQuery } from "../free/query.mjs";
import { createPreview } from "../free/previews.mjs";
import { teams } from "../free/teams.mjs";
const send = (actor, action, body = {}) =>
  teams(
    new Request(
      "https://example.invalid/api/free/teams",
      action
        ? {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ action, ...body }),
          }
        : {},
    ),
    env,
    actor,
    {
      api: {
        verifyPassword: async ({ body }) => ({
          status: body.password === "valid",
        }),
      },
    },
  );
const check = async (status, ...args) =>
  assert.equal((await send(...args)).status, status);
const list = async (actor) => (await send(actor)).json();
await check(204, "alice", "organization", { name: "Orchard" });
const target = (await list("alice")).org.id;
await check(409, "bob", "team", { name: "QA", target });
for (let i = 0; i < 6; i++)
  await check(i === 5 ? 409 : 204, "alice", "team", {
    name: "QA " + i,
    target,
  });
const team = (await list("alice")).teams[0].id;
const invite = async () => ({
  target: team,
  code: (await (await send("bob", "code")).json()).code,
});
const expired = await invite();
db.exec("UPDATE invite_code SET expires=unixepoch()");
await check(409, "alice", "invite", expired);
const previous = await invite(),
  current = await invite();
await check(409, "alice", "invite", previous);
await check(204, "alice", "invite", current);
await check(409, "alice", "invite", {
  ...current,
  target: (await list("alice")).teams[1].id,
});
const grant = {
  target: (await list("bob")).members[0].id,
  revision: 1,
  password: "valid",
};
db.exec(
  "INSERT INTO workspace(owner,name,revision,image) VALUES('alice','Orchard',1,x'01')",
);
const preview = (
  await (await createPreview(env.DB, "alice", 1, "proposal")).json()
).id;
const receipt = { revision: 1, files: [{ repository: "private/example" }] };
db.prepare("UPDATE cloud_preview SET receipt=?").run(JSON.stringify(receipt));
const inviteReview = { ...grant, preview };
await check(409, "alice", "review", inviteReview);
await check(409, "alice", "share", grant);
await check(409, "eve", "accept", grant);
await check(204, "bob", "accept", grant);
await check(403, "alice", "review", { ...inviteReview, password: "wrong" });
await check(409, "eve", "review", inviteReview);
await check(409, "alice", "review", { ...inviteReview, revision: 2 });
await check(204, "alice", "review", inviteReview);
await check(409, "alice", "review", inviteReview);
const access = async () => (await list("bob")).reviews[0];
const initial = await access();
assert.equal(initial.name, "proposal");
assert.equal(initial.receipt, null);
assert.deepEqual((await list("eve")).reviews, []);
const decision = { target: initial.id, decision: "approved", note: "Checked" };
for (const user of ["alice", "eve"])
  await check(409, user, "decision", decision);
await check(400, "bob", "decision", {
  ...decision,
  decision: "changes",
  note: " ",
});
await check(400, "bob", "decision", { ...decision, note: "a".repeat(501) });
await check(204, "bob", "decision", decision);
assert.equal((await list("alice")).reviews[0].decision, "approved");
await check(409, "eve", "end-review", decision);
const testReview = (id, actor = "bob", save = false) =>
  cloudQuery(
    env,
    "alice",
    1,
    { branch: "main", sql: "SELECT 1", save },
    "console",
    undefined,
    preview,
    { id, actor, reviewer: "bob", team: "QA" },
  );
env.COMPUTE = {
  query: async () => {
    await check(204, "alice", "end-review", decision);
    await check(204, "alice", "review", {
      ...inviteReview,
      shareReceipt: true,
    });
    assert.deepEqual((await access()).receipt, receipt);
    return { results: [{ total: 1 }] };
  },
};
assert.equal((await testReview(initial.id, "eve")).status, 409);
assert.equal((await testReview(initial.id, "bob", true)).status, 403);
assert.equal((await testReview(initial.id)).status, 403);
assert.equal((await testReview(initial.id)).status, 409);
await check(409, "bob", "decision", decision);
const next = await access();
assert.notEqual(initial.id, next.id);
assert.equal(next.decision, null);
db.exec("UPDATE query_budget SET used=120 WHERE owner='bob'");
assert.equal((await testReview(next.id)).status, 429);
assert.equal(
  db
    .prepare(
      "SELECT scope FROM request_meter WHERE owner='bob' ORDER BY id LIMIT 1",
    )
    .get().scope,
  "review",
);
db.exec("UPDATE cloud_preview SET revision=2");
assert.equal(
  db.prepare("SELECT receipt FROM cloud_preview").get().receipt,
  null,
);
assert.equal(await access(), undefined);
assert.equal(db.prepare("SELECT count(*) n FROM preview_review").get().n, 0);
await check(409, "bob", "decision", { ...decision, target: next.id });
await check(204, "alice", "review", { ...inviteReview, revision: 2 });
db.exec("UPDATE cloud_preview SET expires=unixepoch()");
assert.equal(await access(), undefined);
db.exec(
  "DELETE FROM cloud_preview;DELETE FROM query_budget;DELETE FROM cloud_activity",
);
console.log(
  "Reviewer admission, feedback ownership, quota, in-flight revocation, revision pinning and expiry passed",
);

await check(403, "alice", "share", { ...grant, password: "bad" });
await check(204, "alice", "share", grant);
await check(404, "eve", "download", grant);
await check(409, "eve", "copy", grant);
await check(409, "eve", "remove", grant);
assert.deepEqual((await list("eve")).members, []);
await check(200, "bob", "download", grant);
db.exec("UPDATE team_member SET expires=unixepoch()");
await check(404, "bob", "download", grant);
await check(409, "bob", "copy", grant);
await check(204, "alice", "share", grant);
db.exec("UPDATE workspace SET revision=2");
await check(404, "bob", "download", grant);
grant.revision = 2;
await check(404, "bob", "download", grant);
await check(204, "alice", "share", grant);
db.exec(
  "DELETE FROM workspace; INSERT INTO workspace(owner,name,revision,image) VALUES('alice','Other',2,x'02')",
);
await check(404, "bob", "download", grant);
await check(204, "alice", "share", grant);
await check(204, "bob", "copy", grant);
await check(409, "bob", "copy", grant);
await check(409, "alice", "edit", grant);
await check(204, "alice", "revoke", grant);
await check(409, "bob", "edit", grant);
await check(403, "alice", "edit", { ...grant, password: "wrong" });
await check(204, "alice", "edit", grant);
await check(409, "alice", "share", grant);
await check(409, "alice", "edit", grant);
const currentEditor = async () => (await list("bob")).members[0].editor;
const old = await currentEditor();
assert.ok(old);
await check(409, "eve", "end-edit", { target: old });
await check(404, "bob", "download", grant);
let running = () => {};
env.COMPUTE = {
  query: async () => {
    await running();
    return { image: Uint8Array.of(3), results: [{ total: 1 }] };
  },
};
const query = (id, actor = "bob", head = 2) =>
  cloudQuery(
    env,
    "alice",
    head,
    { branch: "main", sql: "UPDATE test SET i=3", save: true },
    "console",
    { id, actor },
  );
assert.equal((await query(old, "eve")).status, 409);
running = async () => {
  await check(204, "alice", "end-edit", { target: old });
  await check(204, "alice", "edit", grant);
};
assert.equal((await query(old)).status, 403);
assert.equal((await query(old)).status, 409);
assert.equal((await list("alice")).checkpoint, null);
const editor = await currentEditor();
assert.notEqual(editor, old);
assert.equal(
  db
    .prepare(
      "SELECT scope FROM request_meter WHERE owner='bob' ORDER BY id DESC LIMIT 1",
    )
    .get().scope,
  "editor",
);
running = () => db.exec("UPDATE workspace SET revision=3 WHERE owner='alice'");
assert.equal((await query(editor)).status, 409);
assert.equal((await list("alice")).checkpoint, null);
running = () => {};
assert.equal((await query(editor, "bob", 3)).status, 200);
assert.equal(
  db.prepare("SELECT used FROM query_budget WHERE owner='bob'").get().used,
  3,
);
assert.equal(
  db.prepare("SELECT used FROM query_budget WHERE owner='alice'").get(),
  undefined,
);
assert.deepEqual(
  db
    .prepare(
      "SELECT outcome FROM cloud_activity WHERE editor='bob' ORDER BY id",
    )
    .all()
    .map((row) => row.outcome),
  ["conflict", "conflict", "ok"],
);
const checkpoint = (await list("alice")).checkpoint.id;
assert.equal(
  db.prepare("SELECT hex(image) image FROM editor_checkpoint").get().image,
  "02",
);
await check(409, "bob", "keep-changes", { revision: 4, checkpoint });
await check(204, "alice", "keep-changes", { revision: 4, checkpoint });
assert.equal((await list("alice")).checkpoint, null);
db.exec("UPDATE query_budget SET used=120 WHERE owner='bob'");
assert.equal((await query(editor, "bob", 4)).status, 429);
db.exec("UPDATE cloud_editor SET expires=unixepoch()");
assert.equal(await currentEditor(), null);
assert.equal((await query(editor, "bob", 4)).status, 409);
await check(204, "alice", "edit", { ...grant, revision: 4 });
assert.notEqual(await currentEditor(), editor);
console.log(
  "Concurrent revoke and regrant, stale write, checkpoint ownership, allowance and expiry passed",
);
await check(204, "bob", "remove", grant);
await check(404, "bob", "download", grant);
await check(204, "alice", "invite", await invite());
db.exec("DELETE FROM user WHERE id='alice'");
assert.deepEqual((await list("bob")).members, []);
assert.equal(db.prepare("SELECT owner FROM workspace").get().owner, "bob");
console.log(
  "Organization boundaries, one-use codes, share expiry, member removal and independent copies passed",
);
