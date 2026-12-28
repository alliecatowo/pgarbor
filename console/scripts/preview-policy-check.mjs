// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { exportJWK, generateKeyPair, SignJWT } from "jose";
import { db, env } from "./cloud-test-db.mjs";
import { createPreview, sweep } from "../free/previews.mjs";
import worker from "../free/worker.mjs";
import { cloudQuery } from "../free/query.mjs";
const { publicKey, privateKey } = await generateKeyPair("RS256");
env.AUTH_SECRET = crypto.randomUUID();
env.GATEWAY = crypto.randomUUID();
const jwk = await exportJWK(publicKey);
const original = globalThis.fetch;
globalThis.fetch = async (url) => {
  assert.equal(
    String(url),
    "https://token.actions.githubusercontent.com/.well-known/jwks",
  );
  return Response.json({ keys: [jwk] });
};
env.ORIGIN = "https://pgarbor.vercel.app";
const connection = crypto.randomUUID();
db.exec(
  "INSERT INTO workspace(owner,name,revision,image) VALUES('alice','Base',4,x'01'),('bob','Base',4,x'02')",
);
db.prepare(
  "INSERT INTO github_access(owner,id,repository,repository_id,repository_owner_id) VALUES('alice',?,'studio/api','30','15')",
).run(connection);
const endpoint = env.ORIGIN + "/api/free/github/preview";
async function request(
  change = {},
  body = {},
  jti = crypto.randomUUID(),
  headers = {},
) {
  const token = await new SignJWT({
    repository: "studio/api",
    repository_id: "30",
    repository_owner_id: "15",
    environment: "pgarbor-cloud",
    event_name: "workflow_run",
    sub: "repo:studio/api:environment:pgarbor-cloud",
    iss: "https://token.actions.githubusercontent.com",
    aud: endpoint + "#" + connection,
    ref: "refs/heads/main",
    workflow_ref:
      "studio/api/.github/workflows/pgarbor-preview.yml@refs/heads/main",
    run_id: "55",
    run_attempt: "1",
    ...change,
  })
    .setIssuedAt()
    .setNotBefore("0s")
    .setExpirationTime("5m")
    .setJti(jti)
    .setProtectedHeader({ alg: "RS256" })
    .sign(privateKey);
  return worker.fetch(
    new Request(endpoint, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer " + token,
        "x-pgarbor-gateway": env.GATEWAY,
        ...headers,
      },
      body: JSON.stringify({ connection, action: "open", number: 42, ...body }),
    }),
    env,
  );
}
assert.equal((await request()).status, 403);
db.exec("UPDATE github_access SET previews=1");
for (const h of [{ origin: env.ORIGIN }, { cookie: "session=1" }])
  assert.equal((await request({}, {}, undefined, h)).status, 403);
assert.equal(
  (await request({}, {}, undefined, { "x-pgarbor-gateway": "wrong" })).status,
  404,
);
for (const change of [
  { event_name: "pull_request" },
  { event_name: "pull_request_target" },
  { ref: "refs/pull/42/merge" },
  { aud: env.ORIGIN + "/api/free/github/query#" + connection },
  {
    workflow_ref:
      "studio/api/.github/workflows/pgarbor-cloud.yml@refs/heads/main",
  },
  { repository_id: "31" },
])
  assert.equal((await request(change)).status, 403);
for (const body of [
  { sql: "SELECT 1" },
  { number: 0 },
  { number: "42" },
  { action: "query" },
])
  assert.equal((await request({}, body)).status, 400);
const created = await request({}, {}, "first");
assert.equal(created.status, 200);
const { id } = await created.json();
assert.equal((await request({}, { action: "close" }, "first")).status, 403);
assert.equal((await createPreview(env.DB, "alice", 3, "stale")).status, 409);
assert.equal((await createPreview(env.DB, "alice", 4, "second")).status, 200);
assert.equal((await createPreview(env.DB, "alice", 4, "third")).status, 409);
const query = (owner = "alice", revision = 1) =>
  cloudQuery(
    env,
    owner,
    revision,
    { sql: "SELECT 1", branch: "main", save: true },
    "console",
    undefined,
    id,
  );
env.COMPUTE = { query: async () => ({ image: new Uint8Array([3]) }) };
assert.equal((await query("bob")).status, 409);
assert.equal((await query()).status, 200);
const lastOutcome = () =>
  db
    .prepare("SELECT outcome FROM cloud_activity ORDER BY id DESC LIMIT 1")
    .get().outcome;
assert.equal(lastOutcome(), "ok");
const prepare = env.DB.prepare;
// Expire the preview between the authorization check and the actual update.
env.DB.prepare = (text) => {
  if (text.startsWith("UPDATE cloud_preview SET image"))
    db.prepare("UPDATE cloud_preview SET expires=unixepoch() WHERE id=?").run(
      id,
    );
  return prepare(text);
};
assert.equal((await query("alice", 2)).status, 409);
assert.equal(lastOutcome(), "conflict");
env.DB.prepare = prepare;
db.prepare("UPDATE cloud_preview SET expires=unixepoch()+600 WHERE id=?").run(
  id,
);

assert.equal((await query()).status, 409);
assert.equal(
  (await (await request({ event_name: "workflow_dispatch" })).json()).id,
  id,
);
assert.equal(
  db.prepare("SELECT revision FROM live_preview WHERE id=?").get(id).revision,
  2,
);
assert.equal(
  db.prepare("SELECT revision FROM workspace WHERE owner='alice'").get()
    .revision,
  4,
);
db.exec("UPDATE query_budget SET used=120");
assert.equal((await query("alice", 2)).status, 429);
db.exec("UPDATE query_budget SET used=1");
env.COMPUTE.query = async () => {
  assert.equal((await request({}, { action: "close" })).status, 204);
  return { image: new Uint8Array([4]) };
};
assert.equal((await query("alice", 2)).status, 409);
assert.equal(
  db
    .prepare(
      "SELECT count(*) n FROM cloud_preview WHERE connection IS NOT NULL",
    )
    .get().n,
  0,
);
assert.equal((await request()).status, 200);
db.exec("DELETE FROM github_access");
assert.equal(db.prepare("SELECT count(*) n FROM cloud_preview").get().n, 1);
db.exec("UPDATE cloud_preview SET expires=unixepoch()");
assert.equal(db.prepare("SELECT count(*) n FROM live_preview").get().n, 0);
await sweep(env.DB);
assert.equal(db.prepare("SELECT count(*) n FROM cloud_preview").get().n, 0);
assert.equal((await createPreview(env.DB, "alice", 4, "manual")).status, 200);
db.exec("DELETE FROM workspace WHERE owner='alice'");
assert.equal(db.prepare("SELECT count(*) n FROM cloud_preview").get().n, 0);
console.log(
  "Preview workflow authorization, cap, replay, isolation, concurrent close, expiry and deletion passed",
);

globalThis.fetch = original;
