// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { db, env } from "./cloud-test-db.mjs?protection";
import { protection } from "../free/protection.mjs";
import { cloudQuery } from "../free/query.mjs";
import { appQuery, hash } from "../free/tokens.mjs";

const token = "pgas_" + "a".repeat(64);
db.exec(`
 INSERT INTO session(id,expiresAt,token,createdAt,updatedAt,userId) VALUES('session',4102444800000,'session',0,0,'alice');
 INSERT INTO workspace(owner,name,revision,image) VALUES('alice','Project',1,x'01'),('bob','Other',1,x'01');
 INSERT INTO cloud_org VALUES('org','alice','Studio');
 INSERT INTO cloud_team VALUES('group','org','QA');
 INSERT INTO team_member(id,team,recipient,accepted) VALUES('member','group','bob',1);
 INSERT INTO cloud_editor(id,member,owner,recipient) VALUES('editor','member','alice','bob');
`);
db.prepare(
  "INSERT INTO sql_key(owner,id,writable,digest) VALUES('alice','client',1,?)",
).run(hash(token));
const endpoint = "https://example.invalid/api/free/";
const manage = (data = {}, revision = 1, id = "session") =>
  protection(
    new Request(endpoint + "branch-protection", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-revision": String(revision),
      },
      body: JSON.stringify({
        password: "test",
        branch: "main",
        action: "protect",
        ...data,
      }),
    }),
    env,
    {
      api: {
        verifyPassword: ({ body }) => ({ status: body.password === "test" }),
      },
    },
    { user: { id: "alice" }, session: { id } },
  );
const save = { branch: "main", sql: "SELECT 1", save: true };
const app = (data = {}) =>
  appQuery(
    new Request(endpoint + "sql", {
      method: "POST",
      headers: {
        authorization: "Bearer " + token,
        "content-type": "application/json",
      },
      body: JSON.stringify({ ...save, revision: 1, ...data }),
    }),
    env,
    cloudQuery,
  );
const edit = (data = {}) =>
  cloudQuery(env, "alice", 1, { ...save, ...data }, "console", {
    id: "editor",
    actor: "bob",
  });
const computed = {
  image: new Uint8Array([2]),
  results: [],
  branches: ["main", "review"],
};
env.COMPUTE = { query: async () => computed };
assert.equal((await manage({ branch: "bad name" })).status, 400);
assert.equal((await manage({ password: "wrong" })).status, 403);
assert.equal((await manage({}, 2)).status, 409);
assert.equal((await manage({}, 1, "expired")).status, 409);
const [rule] = (await (await manage()).json()).protections;
assert.equal((await manage()).status, 409);
assert.equal((await app()).status, 403);
assert.equal((await edit()).status, 423);
const rewind = {
  branch: "review",
  sql: "",
  save: true,
  change: { kind: "rewind", label: "point", sequence: "1" },
};
assert.equal((await edit(rewind)).status, 403);
assert.equal(
  (await cloudQuery(env, "alice", 1, rewind, "console", undefined, "preview"))
    .status,
  403,
);
assert.equal(
  (await cloudQuery(env, "alice", 1, rewind, { client: "client" })).status,
  403,
);
assert.equal(
  (await cloudQuery(env, "alice", 1, rewind, { repository: "org/repo" }))
    .status,
  403,
);
for (const kind of ["fork", "restore", "snapshot"]) {
  const snapshot = kind === "snapshot";
  assert.equal(
    (
      await edit({
        branch: snapshot ? "main" : "review",
        sql: "",
        change: { kind, name: snapshot ? "point" : "main", label: "point" },
      })
    ).status,
    423,
  );
}
assert.equal(db.prepare("SELECT count(*) n FROM query_budget").get().n, 0);
assert.deepEqual(
  (await (await edit({ save: false, sql: "" })).json()).protections,
  [{ branch: "main" }],
);
const result = await app({ save: false });
assert.equal(result.status, 200);
assert.equal((await result.json()).protections, undefined);
const remove = { ...rule, action: "remove" };
assert.equal((await manage(remove)).status, 200);
env.COMPUTE.query = async () => {
  assert.equal((await manage()).status, 200);
  return computed;
};
assert.equal((await app()).status, 409);
assert.equal(
  db
    .prepare("SELECT outcome FROM cloud_activity ORDER BY id DESC LIMIT 1")
    .get().outcome,
  "conflict",
);
assert.equal(
  db.prepare("SELECT revision FROM workspace WHERE owner='alice'").get()
    .revision,
  1,
);
assert.equal((await manage(remove)).status, 409);
env.COMPUTE.query = async () => computed;
assert.equal((await cloudQuery(env, "bob", 1, save, "console")).status, 200);
assert.equal(
  (await edit({ sql: "", change: { kind: "fork", name: "sandbox" } })).status,
  200,
);
assert.equal((await cloudQuery(env, "alice", 2, save, "console")).status, 200);
assert.equal(
  db
    .prepare(
      "SELECT count(*) n FROM security_event WHERE ref=? AND action LIKE 'Owner-only branch saves%'",
    )
    .get(rule.id.slice(0, 8)).n,
  2,
);
db.exec("DELETE FROM workspace WHERE owner='alice'");
assert.equal(db.prepare("SELECT count(*) n FROM branch_protection").get().n, 0);
console.log(
  "Branch protection checked across owners, editors, app tokens and concurrent rule changes",
);
