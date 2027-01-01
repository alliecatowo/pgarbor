// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import "./import-workflow-check.mjs";
import "./approved-workflow-check.mjs";
import assert from "node:assert/strict";
import { exportJWK, generateKeyPair, SignJWT } from "jose";
import { db, env } from "./cloud-test-db.mjs";
import { createHash } from "node:crypto";
import { manageBackup } from "../free/backup.mjs";
import {
  Decrypter,
  generateIdentity,
  identityToRecipient,
} from "age-encryption";
import { imports } from "../free/imports.mjs";
import { manage } from "../free/github.mjs";
import {
  backupPreview,
  previews,
  createPreview,
  sweep,
} from "../free/previews.mjs";
import worker from "../free/worker.mjs";
import { plan } from "../free/plans.mjs";
import { activity } from "../free/activity.mjs";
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
  url = endpoint,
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
    new Request(url, {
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
{
  const identity = await generateIdentity();
  const recipient = await identityToRecipient(identity);
  const manageArchive = (method, data, owner = "alice") =>
    manageBackup(
      new Request(env.ORIGIN + "/api/free/backups", {
        method,
        headers: { "content-type": "application/json", "x-revision": "4" },
        body: JSON.stringify(data),
      }),
      env.DB,
      owner,
      {
        api: {
          verifyPassword: async ({ body }) => ({
            status: body.password === "correct",
          }),
        },
      },
    );
  const setup = {
    repository: "studio/api",
    repository_id: "30",
    repository_owner_id: "15",
    password: "correct",
    recipient,
  };
  assert.equal(
    (await manageArchive("POST", { ...setup, recipient: identity })).status,
    400,
  );
  assert.equal(
    (await manageArchive("POST", { ...setup, password: "wrong" })).status,
    403,
  );
  assert.equal((await manageArchive("POST", setup)).status, 204);
  assert.equal((await manageArchive("POST", setup)).status, 409);
  const read = async (owner) =>
    (await (await manageArchive("GET", undefined, owner)).json()).backup;
  assert.equal(await read("bob"), null);
  const { id } = await read();
  const url = env.ORIGIN + "/api/free/github/backup";
  const send = (claims = {}, body = {}) =>
    request(
      {
        event_name: "schedule",
        workflow_ref:
          "studio/api/.github/workflows/pgarbor-backup.yml@refs/heads/main",
        aud: url + "#" + id,
        ...claims,
      },
      { connection: id, action: undefined, number: undefined, ...body },
      "scheduled",
      {},
      url,
    );
  assert.equal((await send({}, { recipient })).status, 400);
  for (const claims of [
    { event_name: "workflow_run" },
    { repository_id: "31" },
    { aud: endpoint + "#" + id },
    {
      workflow_ref:
        "studio/api/.github/workflows/pgarbor-preview.yml@refs/heads/main",
    },
  ])
    assert.equal((await send(claims)).status, 403);
  db.exec("INSERT INTO integration_pause(owner,id) VALUES('alice','block')");
  assert.equal((await send()).status, 403);
  assert.equal((await read()).attempted, null);
  db.exec("DELETE FROM integration_pause");
  const result = await send();
  assert.equal(result.status, 200);
  assert.equal(result.headers.get("x-revision"), "4");
  const bytes = new Uint8Array(await result.arrayBuffer());
  assert.equal(
    new TextDecoder().decode(bytes.slice(0, 22)),
    "age-encryption.org/v1\n",
  );
  const reader = new Decrypter();
  reader.addIdentity(identity);
  assert.deepEqual([...(await reader.decrypt(bytes))], [1]);
  assert.equal((await read()).run_id, "55");
  const receipt = {
    artifact: "113",
    sha256: createHash("sha256").update(bytes).digest("hex"),
  };
  const confirm = (claims = {}, body = {}) =>
    send(
      { aud: url + "#" + id + "/confirm", ...claims },
      { ...receipt, ...body },
    );
  assert.equal((await send({}, receipt)).status, 403);
  assert.equal((await confirm({ run_id: "56" })).status, 409);
  assert.equal((await confirm({ run_attempt: "2" })).status, 409);
  assert.equal((await confirm({}, { sha256: "a".repeat(64) })).status, 409);
  assert.equal((await confirm({}, { artifact: "not-an-id" })).status, 400);
  assert.equal((await read()).confirmed, null);
  assert.equal((await confirm()).status, 204);
  assert.equal((await confirm()).status, 409);
  assert.equal((await read()).confirmed_digest, receipt.sha256);
  assert.equal((await read()).confirmed_revision, 4);
  assert.equal((await send()).status, 429);
  assert.equal((await manageArchive("DELETE", { id }, "bob")).status, 409);
  db.exec("UPDATE github_backup SET expires=0");
  assert.equal((await send()).status, 403);
  assert.equal((await manageArchive("DELETE", { id })).status, 204);
  assert.equal((await send()).status, 403);
  console.log(
    "Scheduled OIDC export, recipient pin, decryption, isolation, replay and revocation passed",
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
db.exec("INSERT INTO integration_pause(owner,id) VALUES('alice','block')");
assert.equal((await request({}, {}, "first")).status, 403);
assert.equal(
  db
    .prepare("INSERT INTO github_delivery VALUES(?,?,unixepoch()+60)")
    .run(connection, "unused").changes,
  0,
);
db.exec("DELETE FROM integration_pause");
const created = await request({}, {}, "first");
assert.equal(created.status, 200);
const { id } = await created.json();
const upload = {
  action: "import",
  commit: "a".repeat(40),
  files: [{ path: "db/001.sql", sql: "CREATE TABLE imported(id int)" }],
};
const manual = {
  event_name: "workflow_dispatch",
  workflow_ref:
    "studio/api/.github/workflows/pgarbor-import.yml@refs/heads/main",
};
const listImports = async (owner) =>
  (await (await imports(env.DB, owner)).json()).imports;
assert.equal(
  (await request({ event_name: "workflow_dispatch" }, upload)).status,
  403,
);
assert.equal(
  (await request({ ...manual, event_name: "workflow_run" }, upload)).status,
  403,
);
assert.equal((await request(manual, { action: "close" })).status, 403);
assert.equal((await request(manual, { ...upload, number: 99 })).status, 409);
for (const patch of [
  { commit: "main" },
  { files: [] },
  { files: [...upload.files, ...upload.files] },
  { files: [{ path: "../other.sql", sql: "SELECT 1" }] },
  { files: [{ path: "ok.sql", sql: "x".repeat(8193) }] },
])
  assert.equal((await request(manual, { ...upload, ...patch })).status, 400);
assert.equal((await request(manual, upload, "upload")).status, 200);
assert.equal((await request(manual, upload, "upload")).status, 403);
assert.deepEqual(await listImports("bob"), []);
assert.deepEqual(await listImports("alice"), [
  {
    repository: "studio/api",
    name: "pr-42",
    head: upload.commit,
    files: upload.files,
  },
]);
assert.equal(
  (await request(manual, { ...upload, commit: "b".repeat(40) })).status,
  200,
);
assert.deepEqual(
  (await listImports("alice")).map((r) => r.head),
  ["b".repeat(40)],
);
assert.equal(db.prepare("SELECT count(*) n FROM cloud_activity").get().n, 0);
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
const checkURL = env.ORIGIN + "/api/free/github/check";
const check = (claims = {}, body = {}, nonce) =>
  request(
    {
      ...manual,
      workflow_ref:
        "studio/api/.github/workflows/pgarbor-check.yml@refs/heads/main",
      aud: checkURL + "#" + connection + "/42/" + id + "/1",
      ...claims,
    },
    { action: undefined, preview: id, revision: 1, sql: "SELECT 1", ...body },
    nonce,
    {},
    checkURL,
  );
assert.equal((await check()).status, 403);
db.exec("UPDATE github_access SET preview_checks=1,queries=0");
for (const invalid of [
  { save: true },
  { branch: "main" },
  { preview: null },
  { revision: 0 },
  { number: "42" },
])
  assert.equal((await check({}, invalid)).status, 400);
for (const invalid of [
  { revision: 2 },
  { preview: crypto.randomUUID() },
  { number: 43 },
])
  assert.equal((await check({}, invalid)).status, 403);
for (const invalid of [
  { event_name: "workflow_run" },
  manual,
  { aud: endpoint + "#" + connection },
])
  assert.equal((await check(invalid)).status, 403);
assert.equal(
  (
    await check(
      { aud: checkURL + "#" + connection + "/43/" + id + "/1" },
      { number: 43 },
    )
  ).status,
  409,
);
db.exec("INSERT INTO integration_pause(owner,id) VALUES('alice','block')");
assert.equal((await check({}, {}, "check")).status, 403);
assert.equal((await request(manual, upload)).status, 403);
assert.equal((await request({}, { action: "close" })).status, 403);
assert.equal(
  db.prepare("SELECT count(*) n FROM live_preview WHERE id=?").get(id).n,
  1,
);
db.exec("DELETE FROM integration_pause");
assert.equal((await check({}, {}, "check")).status, 200);
const recent = async (owner) =>
  (await (await activity(env.DB, owner)).json()).events;
const previewEvent = (await recent("alice"))[0];
assert.equal(previewEvent.preview, "pr-42");
assert.deepEqual(previewEvent.github, { run: "55", attempt: "1", revision: 1 });
assert.equal((await check({}, {}, "check")).status, 403);
assert.equal(
  db.prepare("SELECT revision FROM cloud_preview WHERE id=?").get(id).revision,
  1,
);
assert.equal(
  db.prepare("SELECT source FROM cloud_activity WHERE preview='pr-42'").get()
    .source,
  "github",
);
{
  const approvedHead = "a".repeat(40);
  const aud =
    checkURL + "#" + connection + "/42/" + id + "/1/approved/" + approvedHead;
  const approved = () => check({ aud }, { approvedHead });
  assert.equal((await check({ aud })).status, 403);
  assert.equal((await check({}, { approvedHead })).status, 403);
  assert.equal(
    (await check({ aud }, { approvedHead: "b".repeat(40) })).status,
    403,
  );
  assert.equal((await check({ aud }, { approvedHead: "" })).status, 400);
  assert.equal((await approved()).status, 409);
  const batch = {
    format: "pgarbor-migration-v1",
    preview: id,
    revision: 1,
    branch: "main",
  };
  const file = {
    repository: "studio/api",
    pr: 42,
    commit: approvedHead,
    path: "001.sql",
  };
  const receipt = (override = {}) =>
    db
      .prepare("UPDATE cloud_preview SET receipt=? WHERE id=?")
      .run(JSON.stringify({ ...batch, files: [file], ...override }), id);
  receipt();
  assert.equal((await approved()).status, 409);
  db.exec(`INSERT INTO cloud_org VALUES('org','alice','Studio');
    INSERT INTO cloud_team VALUES('team','org','QA');
    INSERT INTO team_member(id,team,recipient,accepted) VALUES('member','team','bob',1),('other','team','eve',1);`);
  const invite = db.prepare(
    "INSERT INTO preview_review(id,member,preview,recipient,revision) VALUES(?,?,?,?,1)",
  );
  invite.run("first", "member", id, "bob");
  db.exec("UPDATE preview_review SET decision='approved'");
  assert.equal((await approved()).status, 409);
  db.exec("UPDATE preview_review SET share_receipt=1");
  invite.run("second", "other", id, "eve");
  assert.equal((await approved()).status, 409);
  db.exec("UPDATE preview_review SET decision='changes' WHERE id='second'");
  assert.equal((await approved()).status, 409);
  db.exec("UPDATE preview_review SET decision='approved'");
  for (const bad of [
    { branch: "other" },
    { files: [] },
    { files: [file, {}] },
    { files: [{ ...file, commit: "b".repeat(40) }] },
    { files: [{ ...file, repository: "studio/web" }] },
    { files: [{ ...file, pr: 41 }] },
  ]) {
    receipt(bad);
    assert.equal((await approved()).status, 409);
  }
  receipt();
  const passed = await approved();
  assert.equal(passed.status, 200);
  assert.equal((await passed.json()).approvedHead, approvedHead);
  const original = env.COMPUTE;
  env.COMPUTE = {
    query: async () => {
      db.exec("DELETE FROM preview_review WHERE id='first'");
      return { results: [] };
    },
  };
  assert.equal((await approved()).status, 409);
  env.COMPUTE = original;
  db.exec(
    "DELETE FROM cloud_org WHERE id='org'; UPDATE cloud_preview SET receipt=NULL",
  );
  console.log(
    "Signed approval mode, receipt scope, pending decisions and mid-query revocation passed",
  );
}
const compute = env.COMPUTE;
env.COMPUTE = {
  query: async () => {
    db.exec("UPDATE github_access SET preview_checks=0");
    return { results: [] };
  },
};
assert.equal((await check()).status, 409);
env.COMPUTE = compute;
db.exec("UPDATE github_access SET queries=1");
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
const testPlan = (fields = {}, user = "alice", revision = 2) =>
  plan(env, user, revision, { preview: id, branch: "main", ...fields });
let calls = 0;
env.COMPUTE.migrate = async () => ({
  image: new Uint8Array([++calls]),
  steps: [["SELECT 1"]],
});
for (const files of [[], [""], ["x".repeat(8193)], Array(9).fill("x"), [null]])
  assert.equal((await testPlan({ files })).status, 400);
const stage = async () => (await testPlan({ files: ["SELECT 1"] })).json();
const old = await stage(),
  current = await stage();
assert.equal((await testPlan({ candidate: old.candidate })).status, 409);
const ticket = { candidate: current.candidate };
assert.equal((await testPlan(ticket, "bob")).status, 409);
assert.equal((await testPlan({ ...ticket, branch: "other" })).status, 409);
db.exec("UPDATE preview_plan SET expires=unixepoch()");
assert.equal((await testPlan(ticket)).status, 409);
await sweep(env.DB);
assert.equal(db.prepare("SELECT count(*) n FROM preview_plan").get().n, 0);
const ref = {
  repository: "studio/api",
  name: "pr-42",
  head: "b".repeat(40),
  path: upload.files[0].path,
};
const imported = {
  files: [upload.files[0].sql, "SELECT 1"],
  sources: [ref, null],
};
for (const patch of [
  { sources: [ref] },
  { sources: [{ ...ref, head: upload.commit }, null] },
  { files: ["SELECT 2", "SELECT 1"] },
])
  assert.equal((await testPlan({ ...imported, ...patch })).status, 412);
assert.equal((await testPlan(imported, "bob")).status, 412);
const next = await (await testPlan(imported)).json();
assert.equal((await request(manual, upload)).status, 200);
assert.equal((await testPlan({ candidate: next.candidate })).status, 200);
assert.equal(
  db.prepare("SELECT image FROM cloud_preview WHERE id=?").get(id).image[0],
  3,
);
const readReceipt = () =>
  JSON.parse(
    db.prepare("SELECT receipt FROM cloud_preview WHERE id=?").get(id).receipt,
  );
const receipt = readReceipt();
assert.equal(receipt.revision, 3);
assert.equal(receipt.files[0].commit, ref.head);
assert.equal(receipt.files[0].path, ref.path);
assert.equal(receipt.files[0].pr, 42);
assert.deepEqual(Object.keys(receipt.files[1]), ["sha256"]);
assert(!JSON.stringify(receipt).includes(upload.files[0].sql));
assert.equal(calls, 3);
assert.equal((await testPlan({ candidate: next.candidate })).status, 409);
assert.equal(lastOutcome(), "ok");
assert.equal((await testPlan({ files: ["SELECT 1"] }, "alice", 3)).status, 200);
assert.equal((await query("alice", 3)).status, 200);
assert.equal(readReceipt(), null);
assert.equal(db.prepare("SELECT count(*) n FROM preview_plan").get().n, 0);
console.log(
  "Candidate ownership, replacement, expiry, exact promotion, replay and invalidation passed",
);
env.COMPUTE.query = async () => {
  assert.equal((await request({}, { action: "close" })).status, 204);
  return { image: new Uint8Array([4]) };
};
assert.equal((await query("alice", 4)).status, 409);
assert.equal(
  db
    .prepare(
      "SELECT count(*) n FROM cloud_preview WHERE connection IS NOT NULL",
    )
    .get().n,
  0,
);
assert.deepEqual(await listImports("alice"), []);
assert.equal(db.prepare("SELECT count(*) n FROM preview_import").get().n, 0);
console.log(
  "Manual import workflow pin, isolation, replay, replacement and cascade passed",
);
assert.equal((await request()).status, 200);
db.exec("DELETE FROM github_access");
assert.equal(db.prepare("SELECT count(*) n FROM cloud_preview").get().n, 1);
db.exec("UPDATE cloud_preview SET expires=unixepoch()");
assert.equal(db.prepare("SELECT count(*) n FROM live_preview").get().n, 0);
await sweep(env.DB);
assert.equal(db.prepare("SELECT count(*) n FROM cloud_preview").get().n, 0);
assert.equal((await createPreview(env.DB, "alice", 4, "manual")).status, 200);
assert.equal((await createPreview(env.DB, "alice", 4, "manual")).status, 409);
db.exec("DELETE FROM cloud_preview");
const management = (body, method = "POST", owner = "alice") =>
  manage(
    new Request(env.ORIGIN + "/api/free/github", {
      method,
      headers: { "x-revision": "4", "content-type": "application/json" },
      body: body ? JSON.stringify(body) : undefined,
    }),
    env.DB,
    owner,
    {
      api: {
        verifyPassword: async ({ body }) => ({
          status: body.password === "valid",
        }),
      },
    },
  );
const connect = (repository, repository_id, previews = true, queries = false) =>
  management({
    repository: "studio/" + repository,
    repository_id,
    repository_owner_id: "15",
    password: "valid",
    previews,
    queries,
  });
const connections = async () =>
  (await (await management(null, "GET")).json()).connections;
assert.equal((await connect("api", "30")).status, 204);
assert.equal((await connect("API", "31")).status, 409);
assert.equal((await connect("other", "30")).status, 409);
assert.equal((await connect("web", "31", false, false)).status, 400);
assert.equal((await connect("web", "31", true, true)).status, 204);
assert.equal((await connect("other", "32", false, true)).status, 204);
assert.equal((await connect("fourth", "33")).status, 409);
const repos = await connections();
const api = repos.find((c) => c.repository === "studio/api"),
  web = repos.find((c) => c.repository === "studio/web"),
  other = repos.find((c) => c.repository === "studio/other");
const signed = (
  repo,
  action = "open",
  as = repo,
  revision,
  audienceRevision = revision,
  jti,
) => {
  const sql = action === "query",
    url = sql ? endpoint.replace("preview", "query") : endpoint;
  const payload = {
    repository: as.repository,
    repository_id: as.repository_id,
    sub: "repo:" + as.repository + ":environment:pgarbor-cloud",
    run_id: "9007199254740993",
    run_attempt: "2",
    event_name: sql ? "workflow_dispatch" : "workflow_run",
    workflow_ref:
      as.repository +
      "/.github/workflows/" +
      (sql ? "pgarbor-cloud" : "pgarbor-preview") +
      ".yml@refs/heads/main",
    aud:
      url +
      "#" +
      repo.id +
      (audienceRevision === undefined ? "" : "/main/" + audienceRevision),
  };
  return request(
    payload,
    sql
      ? {
          connection: repo.id,
          revision,
          number: undefined,
          action: undefined,
          sql: "SELECT 1",
        }
      : { connection: repo.id, action },
    jti,
    {},
    url,
  );
};
assert.equal((await signed(web, "open", api)).status, 403);
assert.equal((await signed(other)).status, 403);
assert.equal((await signed(api, "query")).status, 403);
env.COMPUTE.query = async () => ({ results: [{ total: 1 }] });
assert.equal((await signed(web, "query")).status, 200);
const used = () =>
  db.prepare("SELECT used FROM query_budget WHERE owner='alice'").get().used;
const beforePinned = used();
for (const revision of [0, -1, 1.5, "4", null, Number.MAX_SAFE_INTEGER + 1])
  assert.equal((await signed(web, "query", web, revision)).status, 400);
assert.equal((await signed(web, "query", web, 4, 3)).status, 403);
assert.equal((await signed(web, "query", web, undefined, 4)).status, 403);
assert.equal((await signed(web, "query", web, 3)).status, 409);
assert.equal(used(), beforePinned);
const once = crypto.randomUUID();
const pinned = await signed(web, "query", web, 4, 4, once);
assert.equal(pinned.status, 200);
assert.equal((await pinned.json()).revision, 4);
assert.equal((await signed(web, "query", web, 4, 4, once)).status, 403);
assert.equal(used(), beforePinned + 1);
const mainEvent = (await recent("alice"))[0];
assert.deepEqual(mainEvent.github, {
  run: "9007199254740993",
  attempt: "2",
  revision: 4,
});
assert.equal(mainEvent.repository, "studio/web");
assert.equal(mainEvent.requestId, pinned.headers.get("x-pgarbor-request-id"));
assert.equal(
  (await recent("bob")).some((e) => e.github?.run === "9007199254740993"),
  false,
);
console.log(
  "GitHub main revision pin, stale admission, audience binding and replay passed",
);
assert.equal(
  db
    .prepare(
      "SELECT repository FROM cloud_activity WHERE source='github' ORDER BY id DESC LIMIT 1",
    )
    .get().repository,
  "studio/web",
);
const firstId = (await (await signed(api)).json()).id,
  secondId = (await (await signed(web)).json()).id;
assert.notEqual(firstId, secondId);
assert.equal((await (await signed(web)).json()).id, secondId);
const active = () =>
  db
    .prepare(
      "SELECT repository FROM live_preview WHERE name='pr-42' ORDER BY repository",
    )
    .all()
    .map((row) => row.repository);
assert.deepEqual(active(), ["studio/api", "studio/web"]);
assert.equal((await signed(api, "close")).status, 204);
assert.deepEqual(active(), ["studio/web"]);
assert.equal((await signed(api)).status, 200);
assert.equal((await management({ id: web.id }, "DELETE", "bob")).status, 409);
assert.equal((await management({ id: web.id }, "DELETE")).status, 204);
assert.deepEqual(active(), ["studio/api"]);
assert.equal((await signed(web)).status, 403);
db.prepare("UPDATE github_access SET expires=unixepoch() WHERE id=?").run(
  api.id,
);
assert.equal((await connections()).length, 1);
assert.equal((await connect("api", "30")).status, 204);
assert.equal((await signed(api)).status, 403);
assert.deepEqual(db.prepare("PRAGMA foreign_key_check").all(), []);
console.log(
  "Two repositories at PR 42, isolated tokens, scopes, limits, expiry and cleanup passed",
);
db.exec("DELETE FROM workspace WHERE owner='alice'");
assert.equal(db.prepare("SELECT count(*) n FROM cloud_preview").get().n, 0);
console.log(
  "Preview workflow authorization, cap, replay, isolation, concurrent close, expiry and deletion passed",
);

globalThis.fetch = original;

// Different owners can have the same revision numbers.
db.exec(`INSERT INTO workspace(owner,name,revision,image) VALUES('alice','New',7,x'aa'),('eve','New',7,x'bb');
UPDATE workspace SET image=x'cc',revision=8 WHERE owner IN ('alice','eve');`);
const fromSave = (name, source = 7) =>
  createPreview(env.DB, "alice", 8, name, null, source);
assert.equal((await fromSave("missing", 6)).status, 409);
assert.equal(
  (await createPreview(env.DB, "alice", 8, "pr-1", connection, 7)).status,
  400,
);
assert.equal((await fromSave("past")).status, 200);
const recovered = db
  .prepare(
    "SELECT *, expires-unixepoch() ttl FROM live_preview WHERE owner='alice'",
  )
  .get();
assert.equal(recovered.source_revision, 7);
assert.deepEqual([...recovered.image], [170]);
assert.equal(recovered.connection, null);
assert.ok(recovered.ttl > 86390 && recovered.ttl <= 86400);
assert.equal((await fromSave("past")).status, 409);
assert.equal((await createPreview(env.DB, "alice", 8, "now")).status, 200);
assert.equal((await fromSave("full")).status, 409);
db.prepare("UPDATE cloud_preview SET expires=unixepoch() WHERE id=?").run(
  recovered.id,
);
assert.equal((await fromSave("fresh")).status, 200);
assert.equal(
  db
    .prepare("SELECT count(*) n FROM cloud_preview WHERE id=?")
    .get(recovered.id).n,
  0,
);
db.exec("DELETE FROM workspace WHERE owner IN ('alice','eve')");
assert.equal(db.prepare("SELECT count(*) n FROM cloud_preview").get().n, 0);
console.log(
  "Historical source isolation, revision, shared capacity, expiry and deletion passed",
);

db.exec(
  "INSERT INTO workspace(owner,name,revision,image) VALUES('alice','New',8,x'aa'),('eve','New',8,x'bb')",
);
const file = new Uint8Array(8192);
file.set(new TextEncoder().encode("PGARBOR\0"), 4096);
const restore = (
  name = "archive",
  revision = 8,
  body = file,
  type = "application/octet-stream",
) =>
  backupPreview(
    new Request("https://example.test/previews/backup", {
      method: "PUT",
      headers: {
        "x-project-name": name,
        "x-revision": String(revision),
        "content-type": type,
      },
      body,
    }),
    env,
    "alice",
  );
assert.equal((await restore("pr-2")).status, 400);
assert.equal((await restore("archive", 7)).status, 409);
assert.equal((await restore("archive", 8, file, "text/plain")).status, 415);
assert.equal((await restore("archive", 8, new Uint8Array())).status, 400);
assert.equal((await restore("archive", 8, new Uint8Array(8192))).status, 400);
assert.equal(
  (await restore("archive", 8, new Uint8Array(1048577))).status,
  413,
);
const { preview: archive } = await (await restore()).json();
assert.equal(archive.source_revision, 0);
assert.equal(archive.revision, 1);
assert.equal(archive.bytes, file.length);
assert.ok(Math.abs(archive.expires - Date.now() / 1000 - 86400) < 5);
const download = (owner) =>
  previews(
    new Request("https://example.test/previews?id=" + archive.id, {
      headers: { "x-revision": "1" },
    }),
    env,
    owner,
  );
assert.deepEqual(
  new Uint8Array(await (await download("alice")).arrayBuffer()),
  file,
);
assert.equal((await download("eve")).status, 404);
assert.equal((await restore()).status, 409);
assert.equal((await createPreview(env.DB, "alice", 8, "current")).status, 200);
assert.equal((await restore("more")).status, 409);
assert.equal(
  db
    .prepare("SELECT count(*) n FROM preview_sql_key WHERE preview=?")
    .get(archive.id).n,
  0,
);
assert.equal(
  db
    .prepare(
      "SELECT hex(image) bytes FROM workspace WHERE owner='alice' AND revision=8",
    )
    .get().bytes,
  "AA",
);
db.prepare("UPDATE cloud_preview SET expires=unixepoch() WHERE id=?").run(
  archive.id,
);
assert.equal((await download("alice")).status, 404);
assert.equal((await restore()).status, 200);
db.exec("DELETE FROM workspace WHERE owner IN ('alice','eve')");
assert.equal(db.prepare("SELECT count(*) n FROM cloud_preview").get().n, 0);
console.log(
  "Backup preview isolation, limits, stale revisions, expiry and deletion passed",
);
