// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { DatabaseSync } from "node:sqlite";
import { readFileSync, readdirSync } from "node:fs";
import assert from "node:assert/strict";
import { teams } from "../free/teams.mjs";
const db = new DatabaseSync(":memory:");
const base = new URL("../free/", import.meta.url);
for (const path of [
  "schema.sql",
  ...readdirSync(new URL("migrations/", base))
    .filter((x) => x.endsWith(".sql"))
    .sort()
    .map((x) => "migrations/" + x),
])
  db.exec(readFileSync(new URL(path, base), "utf8"));
for (const id of ["alice", "bob", "eve"])
  db.prepare(
    "INSERT INTO user(id,name,email,emailVerified,createdAt,updatedAt) VALUES(?,?,?,0,0,0)",
  ).run(id, id, id + "@example.invalid");
const env = {
  LINKS: { limit: () => ({ success: true }) },
  DB: {
    prepare: (query) => ({
      bind: (...params) => {
        const st = db.prepare(query);
        return {
          run: () => ({ meta: st.run(...params) }),
          first: () => st.get(...params),
          all: () => ({ results: st.all(...params) }),
        };
      },
    }),
    batch: (stmts) => stmts.map((stmt) => stmt.all()),
  },
};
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
await check(409, "alice", "share", grant);
await check(409, "eve", "accept", grant);
await check(204, "bob", "accept", grant);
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
await check(204, "bob", "remove", grant);
await check(404, "bob", "download", grant);
await check(204, "alice", "invite", await invite());
db.exec("DELETE FROM user WHERE id='alice'");
assert.deepEqual((await list("bob")).members, []);
assert.equal(db.prepare("SELECT owner FROM workspace").get().owner, "bob");
console.log(
  "Organization boundaries, one-use codes, share expiry, member removal and independent copies passed",
);
