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
    undefined,
    actor + "-session",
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

// The deadline is computed by SQLite. Compare both sides of the grant
// against the same clock without waiting for a real grant to expire.
const now = () => db.prepare("SELECT unixepoch() t").get().t;
for (const kind of ["share", "edit"]) {
  const action = kind + "-timed";
  const field = kind === "share" ? "expires" : "editorExpires";
  const deadline = async (actor) => (await list(actor)).members[0][field];
  await check(400, "alice", kind, { ...grant, minutes: 15 });
  for (const minutes of [undefined, null, "15", true, 0, -1, 1.5, 16, 1441]) {
    await check(400, "alice", action, { ...grant, minutes });
  }
  await check(403, "alice", action, { ...grant, minutes: 15, password: "bad" });
  await check(409, "bob", action, { ...grant, minutes: 15 });
  await check(409, "alice", action, { ...grant, minutes: 15, revision: 2 });
  assert.equal(await deadline("bob"), null);
  for (const minutes of [15, 60, 240, 1440]) {
    const before = now();
    await check(204, "alice", action, { ...grant, minutes });
    const expires = await deadline("bob");
    assert.equal(expires, await deadline("alice"));
    assert.ok(
      expires >= before + minutes * 60 && expires <= now() + minutes * 60,
    );
    if (kind === "share") {
      await check(200, "bob", "download", grant);
      db.exec("UPDATE team_member SET expires=unixepoch()");
      await check(404, "bob", "download", grant);
      await check(409, "bob", "copy", grant);
    } else {
      db.exec("UPDATE cloud_editor SET expires=unixepoch()");
    }
    assert.equal(await deadline("bob"), null);
  }
}
console.log(
  "Timed shares and editors, owner and recipient deadlines, authorization and expiry passed",
);
await check(403, "alice", "share", { ...grant, password: "bad" });
const legacy = now();
await check(204, "alice", "share", grant);
assert.ok((await list("bob")).members[0].expires >= legacy + 86400);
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
  await check(204, "alice", "edit-timed", { ...grant, minutes: 15 });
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
// A grant can expire while compute is running. No result or save may escape.
db.exec("UPDATE query_budget SET used=0 WHERE owner='bob'");
await check(204, "alice", "edit-timed", { ...grant, revision: 4, minutes: 15 });
const brief = await currentEditor();
running = () => db.exec("UPDATE cloud_editor SET expires=unixepoch()");
assert.equal((await query(brief, "bob", 4)).status, 403);
assert.equal(
  db.prepare("SELECT revision FROM workspace WHERE owner='alice'").get()
    .revision,
  4,
);
assert.equal((await list("alice")).checkpoint, null);
running = () => {};
await check(204, "alice", "edit", { ...grant, revision: 4 });
assert.ok((await list("bob")).members[0].editorExpires >= legacy + 86400);
assert.notEqual(await currentEditor(), brief);
assert.notEqual(await currentEditor(), editor);
console.log(
  "Concurrent revoke and regrant, stale write, checkpoint ownership, allowance and expiry passed",
);
await check(204, "bob", "remove", grant);
await check(404, "bob", "download", grant);
await check(204, "alice", "invite", await invite());
// A person can be an invitee and an active member in several organizations.
const [first, second, third] = (await list("alice")).teams;
const add = async (owner, recipient, group) => {
  const { code } = await (await send(recipient, "code")).json();
  await check(204, owner, "invite", { target: group.id, code });
  return (await list(recipient)).members.find((m) => m.team === group.id);
};
const accepted = await add("alice", "bob", second);
await check(204, "bob", "accept", { target: accepted.id });
const editing = { target: accepted.id, revision: 4, password: "valid" };
await check(204, "alice", "edit", editing);
const proposal = await (
  await createPreview(env.DB, "alice", 4, "review")
).json();
await check(204, "alice", "review", {
  ...editing,
  preview: proposal.id,
  revision: 1,
});
const pending = await add("alice", "bob", third);
const other = await add("alice", "eve", first);
await check(204, "eve", "organization", { name: "Orchard" });
await check(204, "eve", "team", {
  target: (await list("eve")).org.id,
  name: first.name,
});
const outside = await add("eve", "bob", (await list("eve")).teams[0]);
await check(204, "bob", "accept", { target: outside.id });
const directory = (await list("alice")).members;
const bob = directory.filter((m) => m.recipient === "bob");
assert.equal(bob.length, 3);
assert.equal(new Set(bob.map((m) => m.person)).size, 1);
assert.ok(bob.some((m) => m.id === bob[0].person));
assert.ok((await list("bob")).members.every((m) => m.person === null));
const offboard = { target: bob[0].person };
await check(409, "alice", "remove-person", { target: outside.id });
await check(409, "eve", "remove-person", offboard);
await check(409, "bob", "remove-person", offboard);
await check(409, "alice", "remove-person", grant);
assert.equal((await list("bob")).members.length, 4);
const lastEvent = db.prepare("SELECT max(seq) n FROM security_event").get().n;
await check(204, "alice", "remove-person", offboard);
await check(409, "alice", "remove-person", offboard);
await check(409, "bob", "accept", { target: pending.id });
assert.deepEqual(
  (await list("alice")).members.map((m) => m.id),
  [other.id],
);
assert.deepEqual(
  (await list("bob")).members.map((m) => m.id),
  [outside.id],
);
assert.equal((await list("bob")).reviews.length, 0);
assert.equal(db.prepare("SELECT count(*) n FROM cloud_editor").get().n, 0);
assert.equal(
  db
    .prepare(
      "SELECT count(*) n FROM security_event WHERE owner='alice' AND seq>? AND action='Team membership or invitation removed'",
    )
    .get(lastEvent).n,
  3,
);
await check(204, "eve", "remove-person", { target: outside.id });
await check(204, "alice", "invite", await invite());
await check(409, "alice", "remove-person", offboard);
assert.equal((await list("bob")).members.length, 1);
console.log(
  "Organization offboarding, independent grants, editor and review revocation, security history and stale re-invitation passed",
);
const requireSSO = { target, password: "valid" };
await check(409, "alice", "require-sso", requireSSO); // No active session
db.exec(`INSERT INTO session(id,expiresAt,token,createdAt,updatedAt,userId)
SELECT id||'-session',4102444800000,id,0,0,id FROM user`);
await check(409, "alice", "require-sso", requireSSO); // Pending invitations
for (const member of (await list("alice")).members) {
  assert.equal(member.workProfile, 0);
  await check(204, member.recipient, "accept", { target: member.id });
}
await check(409, "alice", "require-sso", requireSSO); // Accepted memberships
for (const member of (await list("alice")).members)
  await check(204, "alice", "remove", { target: member.id });
await check(409, "eve", "require-sso", requireSSO);
await check(403, "alice", "require-sso", { ...requireSSO, password: "wrong" });
await check(204, "alice", "require-sso", requireSSO);
await check(409, "alice", "require-sso", requireSSO);
const rule = (await list("alice")).org.ssoRule;
assert.ok(rule);
assert.equal((await list("eve")).org.ssoRule, null);
const refused = await invite();
await check(409, "alice", "invite", refused);
await check(204, "eve", "invite", {
  ...refused,
  target: (await list("eve")).teams[0].id,
});
const allow = { ...requireSSO, rule };
await check(409, "eve", "allow-personal", allow);
await check(403, "alice", "allow-personal", { ...allow, password: "wrong" });
await check(204, "alice", "allow-personal", allow);
await check(204, "alice", "require-sso", requireSSO);
await check(409, "alice", "allow-personal", allow);
assert.equal(
  db
    .prepare(
      "SELECT count(*) n FROM security_event WHERE owner='alice' AND ref=? AND area='Sharing'",
    )
    .get(rule.slice(0, 8)).n,
  2,
);
await check(204, "eve", "remove", {
  target: (await list("bob")).members[0].id,
});
db.exec("DELETE FROM user WHERE id='alice'");
assert.equal(db.prepare("SELECT count(*) n FROM team_sso").get().n, 0);
console.log(
  "SSO policy checked pending and accepted members, independent tenants, stale reversal, audit and cleanup",
);
assert.deepEqual((await list("bob")).members, []);
assert.equal(db.prepare("SELECT owner FROM workspace").get().owner, "bob");
console.log(
  "Organization boundaries, one-use codes, share expiry, member removal and independent copies passed",
);
