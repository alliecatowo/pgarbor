// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { db, env } from "./cloud-test-db.mjs";
import { manageTokens, appQuery, appConnection } from "../free/tokens.mjs";
import { cloudQuery } from "../free/query.mjs";
import { integrations, accessReview } from "../free/integrations.mjs";
import { scrape } from "../free/metrics.mjs";
db.exec(
  "INSERT INTO workspace(owner,name,revision,image) VALUES('eve','Private',1,x'01')",
);
const url = "https://example.invalid/api/free/sql";
const auth = {
  api: { verifyPassword: ({ body }) => ({ status: body.password === "test" }) },
};
const manage = (method, body, owner = "eve") =>
  manageTokens(
    new Request(url + "/access", {
      method,
      headers: { "content-type": "application/json", "x-revision": "1" },
      body: JSON.stringify(body),
    }),
    env,
    owner,
    auth,
    "sql",
  );
const issue = (writable, password = "test") =>
  manage("POST", { password, writable });
assert.equal((await issue(true, "bad")).status, 403);
assert.equal((await issue("false")).status, 400);
const one = await (await issue(false)).json();
const two = await (await issue(true)).json();
assert.equal((await issue(true)).status, 409);
assert.equal((await manage("DELETE", { id: two.id }, "bob")).status, 404);
assert(!JSON.stringify(await (await manage("GET")).json()).includes("pgas_"));
const inspect = (token, headers = {}, suffix = "", method = "GET") =>
  appConnection(
    new Request(url + "/connection" + suffix, {
      method,
      headers: { authorization: "Bearer " + token, ...headers },
    }),
    env,
  );
const response = await inspect(one.token);
assert.match(response.headers.get("cache-control"), /no-store/);
assert.deepEqual(await response.json(), {
  id: one.id,
  target: "project",
  branch: null,
  writable: false,
  revision: 1,
  expires: one.keys[0].expires,
});
assert.equal(
  db.prepare("SELECT last_read FROM sql_key WHERE id=?").get(one.id).last_read,
  null,
);
assert.equal((await inspect(one.token, { cookie: "a=b" })).status, 403);
assert.equal(
  (await inspect(one.token, { origin: "https://example.invalid" })).status,
  403,
);
assert.equal((await inspect(one.token, {}, "?branch=main")).status, 403);
assert.equal((await inspect(one.token, {}, "", "POST")).status, 403);
assert.equal((await inspect(one.token.replace("pgas_", "pgam_"))).status, 401);
const read = { sql: "SELECT 1" };
const save = { ...read, save: true, revision: 1 };
const query = (token, body = read) =>
  appQuery(
    new Request(url, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer " + token,
      },
      body: JSON.stringify(body),
    }),
    env,
    cloudQuery,
  );
for (const params of [
  null,
  {},
  1,
  "a",
  [1],
  [true],
  ["a\0b"],
  ["\ud800"],
  Array(129).fill(null),
]) {
  assert.equal((await query(one.token, { ...read, params })).status, 400);
}
assert.equal((await query(one.token, save)).status, 403);
assert.equal((await query(two.token, { ...save, revision: 2 })).status, 409);
assert.equal((await query(two.token, { ...read, owner: "bob" })).status, 400);
assert.equal(
  (await query(two.token, { ...read, change: { kind: "fork" } })).status,
  400,
);
assert.equal((await query(two.token.replace("pgas_", "pgam_"))).status, 401);
assert.equal(
  (
    await scrape(
      new Request(url, { headers: { authorization: "Bearer " + two.token } }),
      env.DB,
    )
  ).status,
  401,
);
db.prepare("UPDATE sql_key SET expires=unixepoch() WHERE id=?").run(one.id);
assert.equal((await query(one.token)).status, 401);
const pause = () =>
  db.exec("INSERT INTO integration_pause(owner,id) VALUES('eve','hold')");
assert.equal((await inspect(one.token)).status, 401);
const resume = () => db.exec("DELETE FROM integration_pause WHERE owner='eve'");
pause();
assert.equal((await inspect(two.token)).status, 401);
resume();
env.COMPUTE = {
  query: async () => {
    pause();
    return { image: new Uint8Array([9]), results: [] };
  },
};
assert.equal((await query(two.token, save)).status, 401);
assert.equal((await query(two.token)).status, 401);
assert.equal(
  db.prepare("SELECT revision FROM workspace WHERE owner='eve'").get().revision,
  1,
);
resume();
env.COMPUTE = {
  query: async () => {
    assert.equal((await manage("DELETE", { id: two.id })).status, 204);
    return { image: new Uint8Array([2]), results: [] };
  },
};
assert.equal((await query(two.token, save)).status, 401);
assert.equal(
  db.prepare("SELECT revision FROM workspace WHERE owner='eve'").get().revision,
  1,
);
assert.equal(
  db.prepare("SELECT outcome FROM cloud_activity WHERE owner='eve'").get()
    .outcome,
  "conflict",
);
for (const branch of [
  null,
  "",
  "*",
  "main ",
  "test/a",
  1,
  {},
  "a".repeat(65),
]) {
  assert.equal(
    (
      await manage("POST", {
        password: "test",
        access: { branch, writable: true },
      })
    ).status,
    400,
  );
}
const access = { branch: "feature", writable: true };
for (const extra of [
  { access },
  { branch: "feature" },
  { branch_name: "feature" },
])
  assert.equal(
    (await manage("POST", { password: "test", writable: true, ...extra }))
      .status,
    400,
  );
const scoped = await (
  await manage("POST", { password: "test", access })
).json();
assert.equal(scoped.keys[0].branch_name, "feature");
assert.equal(
  db.prepare("SELECT count(*) n FROM enabled_sql_key WHERE id=?").get(scoped.id)
    .n,
  0,
);
const used = () =>
  db.prepare("SELECT used FROM query_budget WHERE owner='eve'").get().used;
const usageBefore = used();
for (const body of [
  read,
  save,
  { ...save, branch: "Feature" },
  { ...read, branch: "main", revision: 9 },
])
  assert.equal((await query(scoped.token, body)).status, 403);
assert.equal(used(), usageBefore);
assert.equal((await (await manage("GET")).json()).keys[0].last_read, null);
assert.equal(
  (
    await cloudQuery(
      env,
      "eve",
      1,
      { ...save, branch: "main" },
      { client: scoped.id },
    )
  ).status,
  409,
);
env.COMPUTE.query = async () => {
  db.prepare("UPDATE sql_key SET branch_name='other' WHERE id=?").run(
    scoped.id,
  );
  return { results: [], image: new Uint8Array([9]) };
};
assert.equal(
  (await query(scoped.token, { ...save, branch: "feature" })).status,
  401,
);
assert.equal(
  db.prepare("SELECT revision FROM workspace WHERE owner='eve'").get().revision,
  1,
);
await manage("DELETE", { id: scoped.id });
console.log(
  "Branch restrictions, older gateway exclusion, quota, case sensitivity and mid-query policy checks passed",
);
const limited = (daily_limit) => ({
  password: "test",
  access: { branch: "main", writable: true, daily_limit },
});
for (const bad of [0, 121, -1, 0.1, null, "2", true])
  assert.equal((await manage("POST", limited(bad))).status, 400);
assert.equal(
  (await manage("POST", { password: "test", writable: true, daily_limit: 2 }))
    .status,
  400,
);
const third = await (await issue(true)).json();
const cap = await (await manage("POST", limited(2))).json();
assert.equal(
  db.prepare("SELECT count(*) n FROM authorized_sql_key WHERE id=?").get(cap.id)
    .n,
  0,
);
const counters = async () =>
  (await (await manage("GET")).json()).keys.find((k) => k.id === cap.id);
assert.equal((await counters()).daily_limit, 2);
const events = () =>
  db
    .prepare("SELECT count(*) n FROM cloud_activity WHERE client_id=?")
    .get(cap.id).n;
const original = used();
assert.equal((await inspect(cap.token)).status, 200);
assert.equal((await query(cap.token, { ...read, revision: 2 })).status, 409);
assert.equal((await counters()).used_today, 0);
env.COMPUTE.query = async () => ({ error: "invalid" });
assert.equal((await query(cap.token)).status, 422);
env.COMPUTE.query = async () => ({ results: [] });
const race = await Promise.all([query(cap.token), query(cap.token)]);
assert.deepEqual(race.map((r) => r.status).sort(), [200, 429]);
assert.equal(used(), original + 2);
assert.equal(events(), 2);
assert.equal((await counters()).used_today, 2);
db.exec(
  "INSERT INTO session(id,expiresAt,token,createdAt,updatedAt,userId) VALUES('cap-session',4102444800000,'cap-session',0,0,'eve')",
);
const limits = async (data, revision = 1, owner = "eve", id = "cap-session") =>
  integrations(
    new Request("https://example.invalid/api/free/integrations", {
      method: data ? "POST" : "GET",
      headers: {
        "content-type": "application/json",
        "x-revision": String(revision),
      },
      body: data
        ? JSON.stringify({ password: "test", action: "limit", ...data })
        : undefined,
    }),
    env,
    auth,
    { user: { id: owner }, session: { id } },
  );
const update = { id: cap.id, preview: null, previous: 2, limit: 3 };
for (const limit of [undefined, 0, 121, "3", false, 1.5, 2]) {
  assert.equal((await limits({ ...update, limit })).status, 400);
}
assert.equal((await limits({ ...update, password: "wrong" })).status, 403);
db.exec(
  "SAVEPOINT limit_owner;DELETE FROM workspace WHERE owner='bob';INSERT INTO workspace(owner,name,revision,image) VALUES('bob','Other',1,x'01');INSERT INTO session(id,expiresAt,token,createdAt,updatedAt,userId) VALUES('other',4102444800000,'other',0,0,'bob')",
);
const halt = { action: "pause-app", id: third.id, preview: null, version: 0 };
assert.equal((await limits(halt, 1, "bob", "other")).status, 409);
assert.equal((await limits(update, 1, "bob", "other")).status, 409);
db.exec("ROLLBACK TO limit_owner; RELEASE limit_owner");
assert.equal((await limits(update, 2)).status, 409);
assert.equal((await limits(update, 1, "eve", "revoked")).status, 409);
assert.equal(
  (await limits({ ...update, id: third.id, previous: null })).status,
  409,
);
const inventory = async (id) =>
  (await (await limits()).json()).apps.find((a) => a.id === id);
assert.equal((await inventory(cap.id)).used_today, 2);
assert.equal((await limits({ ...halt, version: "0" })).status, 400);
assert.equal((await limits(halt, 2)).status, 409);
assert.equal((await limits({ ...halt, password: "wrong" })).status, 403);
assert.equal((await limits(halt)).status, 204);
assert.equal((await limits(halt)).status, 409);
const beforeDenied = used();
assert.equal((await query(third.token)).status, 401);
assert.equal((await inspect(third.token)).status, 401);
assert.equal(used(), beforeDenied);
for (const view of [
  "metered_sql_key",
  "authorized_sql_key",
  "enabled_sql_key",
  "active_sql_key",
])
  assert.equal(
    db.prepare("SELECT count(*) n FROM " + view + " WHERE id=?").get(third.id)
      .n,
    0,
  );
assert(
  (await (await accessReview(env.DB, "eve")).json()).grants.some(
    (g) => g.paused && g.access.includes("Individually paused"),
  ),
);
assert.equal((await inspect(cap.token)).status, 200);
const restart = { ...halt, action: "resume-app", version: 1 };
assert.equal((await limits(restart)).status, 204);
const originalCompute = env.COMPUTE.query;
env.COMPUTE.query = async () => {
  assert.equal((await limits({ ...halt, version: 2 })).status, 204);
  assert.equal((await limits(restart)).status, 409);
  assert.equal((await limits({ ...restart, version: 3 })).status, 204);
  return { image: Uint8Array.of(42), results: [] };
};
assert.equal((await query(third.token, save)).status, 401);
env.COMPUTE.query = originalCompute;
assert.equal(
  db.prepare("SELECT revision FROM workspace WHERE owner='eve'").get().revision,
  1,
);
assert.equal((await inspect(third.token)).status, 200);
assert.equal(
  db
    .prepare(
      "SELECT count(*) n FROM security_event WHERE owner='eve' AND action LIKE 'Project SQL connection %'",
    )
    .get().n,
  4,
);
assert.equal((await limits(update)).status, 204);
assert.equal((await limits({ ...update, limit: 4 })).status, 409);
assert.equal((await inventory(cap.id)).daily_limit, 3);
assert.equal((await query(cap.token)).status, 200);
assert.equal((await query(cap.token)).status, 429);
assert.equal(
  (await limits({ ...update, previous: 3, limit: null })).status,
  204,
);
assert.equal((await query(cap.token)).status, 200);
assert.equal(
  (await limits({ ...update, previous: null, limit: 2 })).status,
  204,
);
assert.equal((await query(cap.token)).status, 429);
assert.equal((await inventory(cap.id)).used_today, 4);
const report = await (await accessReview(env.DB, "eve")).json();
assert(report.grants.some((g) => g.access === "Can save · Daily limit 2"));
assert.equal(
  db
    .prepare(
      "SELECT count(*) n FROM security_event WHERE owner='eve' AND action LIKE 'Project SQL daily limit changed%'",
    )
    .get().n,
  3,
);
console.log(
  "Live limit changes, stale edits, all-branch rejection, counters and history passed",
);
assert.equal((await query(third.token)).status, 200);
db.prepare("UPDATE sql_key SET usage_day=date('now','-1 day') WHERE id=?").run(
  cap.id,
);
assert.equal((await counters()).used_today, 0);
assert.equal((await query(cap.token)).status, 200);
assert.equal((await counters()).used_today, 1);
db.exec("UPDATE query_budget SET used=120 WHERE owner='eve'");
assert.equal((await query(cap.token)).status, 429);
assert.equal((await counters()).used_today, 1);
console.log(
  "Per-grant caps, admission race, independent grants, UTC rollover and shared daily budget passed",
);
db.exec("UPDATE query_budget SET used=120 WHERE owner='eve'");
assert.equal((await query(third.token)).status, 429);
db.exec("DELETE FROM workspace WHERE owner='eve'");
assert.equal((await query(third.token)).status, 401);
console.log(
  "SQL token scopes, owner isolation, quota, expiry, in-flight revocation and deletion passed",
);

// Same owner and PR number, different connections. No token may select its own target.
const p = crypto.randomUUID(),
  sibling = crypto.randomUUID();
db.exec(`
INSERT INTO workspace(owner,name,revision,image) VALUES('eve','Source',1,x'01');
UPDATE query_budget SET used=0 WHERE owner='eve';
INSERT INTO github_access(owner,id,repository,repository_id,repository_owner_id,previews) VALUES
 ('eve','first','studio/web','21','15',1),('eve','second','studio/ui','22','15',1);
INSERT INTO cloud_preview(owner,connection,id,name,source_revision,image,expires) VALUES
 ('eve','first','${p}','pr-7',1,x'02',unixepoch()+300),
 ('eve','second','${sibling}','pr-7',1,x'03',unixepoch()+400);`);
const managePreview = (
  target,
  method = "POST",
  data = { password: "test", writable: true },
  owner = "eve",
  revision = 1,
) =>
  manageTokens(
    new Request(
      "https://example.invalid/api/free/previews/access?id=" + target,
      {
        method,
        headers: {
          "content-type": "application/json",
          "x-revision": String(revision),
        },
        body: method === "GET" ? undefined : JSON.stringify(data),
      },
    ),
    env,
    owner,
    auth,
    "preview",
  );
assert.equal((await managePreview("")).status, 400);
assert.equal((await managePreview(p, "POST", undefined, "bob")).status, 409);
assert.equal((await managePreview(p, "POST", undefined, "eve", 2)).status, 409);
const trial = await (await managePreview(p, "POST", limited(1))).json();
env.COMPUTE.query = async () => ({ results: [] });
assert.equal((await query(trial.token)).status, 200);
assert.equal((await query(trial.token)).status, 429);
assert.equal(
  (await (await managePreview(p, "GET", null)).json()).keys[0].used_today,
  1,
);
const trialChange = { id: trial.id, preview: p, previous: 1, limit: 5 };
assert.equal((await limits({ ...trialChange, preview: sibling })).status, 409);
assert.equal((await limits({ ...trialChange, preview: null })).status, 409);
db.exec(
  "INSERT INTO integration_pause(owner,id) VALUES('eve',lower(hex(randomblob(16))))",
);
const pausePreview = {
  action: "pause-app",
  id: trial.id,
  preview: p,
  version: 0,
};
const resumePreview = { ...pausePreview, action: "resume-app", version: 1 };
assert.equal((await limits({ ...pausePreview, preview: sibling })).status, 409);
assert.equal((await limits(pausePreview)).status, 204);
assert.equal((await limits(resumePreview)).status, 409);
assert.equal((await limits(trialChange)).status, 204);
assert.equal((await query(trial.token)).status, 401);
db.exec("DELETE FROM integration_pause WHERE owner='eve'");
assert.equal((await query(trial.token)).status, 401);
assert((await inventory(trial.id)).paused_at);
assert.equal((await limits(resumePreview)).status, 204);
assert.equal((await inventory(trial.id)).used_today, 1);
assert.equal((await query(trial.token)).status, 200);
assert.equal(
  db
    .prepare(
      "SELECT count(*) n FROM security_event WHERE owner='eve' AND action='Preview SQL daily limit changed from 1 to 5'",
    )
    .get().n,
  1,
);
assert.equal((await managePreview(p, "DELETE", { id: trial.id })).status, 204);
const a = await (await managePreview(p)).json();
const b = await (await managePreview(sibling)).json();
assert.equal(
  a.keys[0].expires,
  db.prepare("SELECT expires FROM cloud_preview WHERE id=?").get(p).expires,
);
assert.equal(
  (await managePreview(sibling, "DELETE", { id: a.id })).status,
  404,
);
assert.equal(
  (await managePreview(p, "DELETE", { id: a.id }, "bob")).status,
  404,
);
const otherKey = await (await managePreview(p)).json();
assert.equal((await managePreview(p)).status, 409);
assert.equal((await query(a.token, { ...read, preview: sibling })).status, 400);
let before;
env.COMPUTE = {
  query: async (bytes) => {
    before = bytes[0];
    return { image: new Uint8Array([4]), results: [] };
  },
};
pause();
assert.equal((await query(a.token, save)).status, 401);
resume();
assert.equal((await query(a.token, save)).status, 200);
assert.equal(before, 2);
assert.equal((await query(b.token)).status, 200);
assert.equal(before, 3);
assert.equal(
  db.prepare("SELECT hex(image) current FROM workspace WHERE owner='eve'").get()
    .current,
  "01",
);
assert.equal(
  db.prepare("SELECT hex(image) current FROM cloud_preview WHERE id=?").get(p)
    .current,
  "04",
);
assert.equal((await query(a.token, save)).status, 409);
env.COMPUTE.query = async () => {
  await managePreview(p, "DELETE", { id: a.id });
  return { image: new Uint8Array([5]), results: [] };
};
assert.equal((await query(a.token, { ...save, revision: 2 })).status, 401);
assert.equal(
  db.prepare("SELECT revision FROM cloud_preview WHERE id=?").get(p).revision,
  2,
);
db.exec("UPDATE github_access SET expires=unixepoch() WHERE id='second'");
assert.equal((await query(b.token)).status, 401);
db.exec("DELETE FROM github_access WHERE id='first'");
assert.equal((await query(otherKey.token)).status, 401);
assert.equal(
  db.prepare("SELECT count(*) n FROM preview_sql_key WHERE preview=?").get(p).n,
  0,
);
console.log(
  "Preview app owner, PR isolation, rotation, guarded write, connection expiry and revocation passed",
);

// Vercel has distinct production and per-deployment preview grants.
{
  const { generateKeyPair, exportJWK, SignJWT } = await import("jose");
  const { publicKey, privateKey } = await generateKeyPair("RS256");
  const jwk = await exportJWK(publicKey);
  const original = globalThis.fetch;
  env.ORIGIN = "https://example.invalid";
  const rule = {
    team: "studio",
    team_id: "team_0123456789",
    project_id: "prj_0123456789",
  };
  const deployment_id = "dpl_0123456789";
  const iss = "https://oidc.vercel.com/studio";
  globalThis.fetch = async (input) => {
    assert.equal(String(input), iss + "/.well-known/jwks");
    return Response.json({ keys: [jwk] });
  };
  try {
    const issueV = (vercel) =>
      manage("POST", {
        password: "test",
        access: { branch: "main", writable: false },
        vercel,
      });
    for (const extra of [
      { team: "x/other" },
      { team_id: "abc" },
      { deployment_id },
      { project_id: "invalid" },
    ])
      assert.equal((await issueV({ ...rule, ...extra })).status, 400);
    const grant = await (await issueV(rule)).json();
    assert.equal(grant.token, undefined);
    const sign = (id, environment, claims = {}) =>
      new SignJWT({
        iss,
        owner: rule.team,
        owner_id: rule.team_id,
        project_id: rule.project_id,
        project: "store",
        deployment_id,
        environment,
        sub: "owner:studio:project:store:environment:" + environment,
        aud: url + "/" + id,
        ...claims,
      })
        .setIssuedAt()
        .setExpirationTime("2h")
        .setProtectedHeader({ alg: "RS256" })
        .sign(privateKey);
    for (const patch of [
      { owner_id: "team_9999999999" },
      { project_id: "prj_1234567890" },
      { iss: "https://oidc.vercel.com" },
      { aud: "https://vercel.com/studio" },
      { aud: [url + "/" + grant.id] },
      { sub: "invalid" },
      { environment: "development" },
      { custom_environment_id: "env_demo" },
    ])
      assert.equal(
        (await query(await sign(grant.id, "production", patch))).status,
        401,
      );
    assert.equal((await query(await sign(grant.id, "preview"))).status, 401);
    const jwt = await sign(grant.id, "production");
    assert.equal((await inspect(await sign(grant.id, "preview"))).status, 401);
    assert.equal((await (await inspect(jwt)).json()).id, grant.id);
    assert.equal((await query(jwt, save)).status, 403);
    assert.equal((await query(jwt, { ...read, branch: "review" })).status, 403);
    env.COMPUTE.query = async (bytes) => {
      before = bytes[0];
      return { results: [], image: new Uint8Array([9]) };
    };
    assert.equal((await query(jwt)).status, 200);
    assert.equal(before, 1);
    assert.equal(
      (
        await managePreview(sibling, "POST", {
          password: "test",
          writable: true,
          vercel: rule,
        })
      ).status,
      400,
    );
    db.exec(
      "UPDATE github_access SET expires=unixepoch()+300 WHERE id='second'",
    );
    const reserve = (user = "eve", revision = 1) =>
      managePreview(sibling, "POST", { reserve: true }, user, revision);
    assert.equal((await reserve("bob")).status, 409);
    assert.equal((await reserve("eve", 2)).status, 409);
    assert.equal((await manage("POST", { reserve: true })).status, 400);
    const { reservation } = await (await reserve()).json();
    assert.match(reservation, /^[a-f0-9-]{36}$/);
    assert.equal((await (await reserve()).json()).reservation, reservation);
    const previewJWT = await sign(reservation, "preview");
    assert.equal((await query(previewJWT)).status, 401);
    const pin = {
      password: "test",
      access: { branch: "main", writable: true },
      vercel: { ...rule, deployment_id },
      reservation,
    };
    assert.equal(
      (await managePreview(sibling, "POST", { ...pin, password: "wrong" }))
        .status,
      403,
    );
    assert.equal(
      (await managePreview(sibling, "POST", { ...pin, vercel: undefined }))
        .status,
      400,
    );
    assert.equal(
      (
        await managePreview(sibling, "POST", {
          ...pin,
          reservation: crypto.randomUUID(),
        })
      ).status,
      409,
    );
    assert.equal((await managePreview(p, "POST", pin)).status, 409);
    const staged = await (await managePreview(sibling, "POST", pin)).json();
    assert.equal(staged.id, reservation);
    assert.equal((await managePreview(sibling, "POST", pin)).status, 409);
    assert.notEqual((await (await reserve()).json()).reservation, reservation);
    assert.equal(
      (await query(await sign(staged.id, "production"))).status,
      401,
    );
    assert.equal(
      (
        await query(
          await sign(staged.id, "preview", { deployment_id: "dpl_9876543210" }),
        )
      ).status,
      401,
    );

    pause();
    assert.equal((await query(previewJWT, save)).status, 401);
    assert.equal((await query(jwt)).status, 401);
    resume();
    assert.equal(
      (await query(previewJWT, { ...save, branch: "review" })).status,
      403,
    );
    assert.equal((await query(previewJWT, save)).status, 200);
    assert.equal(before, 3);
    assert.equal((await query(previewJWT, save)).status, 409);
    assert.equal((await manage("DELETE", { id: grant.id })).status, 204);
    assert.equal((await query(jwt)).status, 401);
    db.exec("DELETE FROM cloud_preview");
    assert.equal(
      db.prepare("SELECT count(*) AS n FROM preview_audience").get().n,
      0,
    );
    assert.equal((await query(previewJWT)).status, 401);
    console.log(
      "Vercel team, project, audience, production and exact preview pin, authorization and revocation passed",
    );
  } finally {
    globalThis.fetch = original;
  }
}
