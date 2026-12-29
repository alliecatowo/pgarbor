// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { db, env } from "./cloud-test-db.mjs";
import { usage, sampleUsage, recordResponse } from "../free/usage.mjs";
import { reserveQuery } from "../free/budget.mjs";
import { activity } from "../free/activity.mjs";
import meter from "../free/meter/tail.mjs";
import { cloudQuery } from "../free/query.mjs";

const report = async (id) => (await usage(env.DB, id)).json();
const { today } = await report("alice");
for (const [path, body] of [
  ["/sql", "£"],
  ["/teams/query", "😀"],
  ["/previews/migrate", "A"],
  ["/metrics", "hi"],
  ["/github/backup", new Uint8Array(1024)],
  ["/workspace", new Uint8Array(256)],
  ["/usage", "{}"],
]) {
  const binary = typeof body !== "string";
  const res = new Response(
    body,
    binary ? { headers: { "content-type": "application/octet-stream" } } : {},
  );
  await recordResponse(env.DB, "alice", path, res);
  assert.equal(
    (await res.arrayBuffer()).byteLength,
    binary ? body.length : Buffer.byteLength(body),
  );
}
const metered = await report("alice");
assert.equal(metered.transfer_start, today);
assert.deepEqual(
  Object.fromEntries(metered.transfers.map((t) => [t.scope, t.bytes])),
  { sql: 7, monitor: 2, backup: 1024, file: 256, api: 2 },
);
assert.deepEqual((await report("bob")).transfers, []);
db.exec(
  "INSERT INTO response_meter VALUES('alice',date('now','-31 days'),'file',50)",
);
const yesterday = db.prepare("SELECT date('now','-1 day') AS day").get().day;
db.exec(`
INSERT INTO workspace(owner,name,revision,image) VALUES('alice','Confidential',1,zeroblob(200)),('bob','Other',1,zeroblob(11));
UPDATE workspace SET image=zeroblob(300),revision=2,editor_event=1 WHERE owner='alice';
INSERT INTO cloud_preview(id,owner,name,source_revision,image,expires) VALUES('p','alice','hidden',2,zeroblob(400),unixepoch()+3600);
INSERT INTO preview_plan(owner,id,preview,revision,branch,expires,image) VALUES('alice','test','p',1,'main',unixepoch()+300,zeroblob(500));
`);
const reserve = db.prepare(reserveQuery);
assert.equal(reserve.get(yesterday, "project", "alice", 2).used, 1);
assert.equal(reserve.get(today, "github", "alice", 2).used, 1);
assert.equal(reserve.get(yesterday, "project", "alice", 2), undefined);
let trace;
env.COMPUTE = {
  query: async (...args) => {
    trace = args.at(-1);
    return { error: "unavailable fixture" };
  },
};
const run = (revision) =>
  cloudQuery(
    env,
    "alice",
    revision,
    { sql: "SELECT 1", branch: "main", save: false },
    "console",
  );
const stale = await run(1);
assert.equal(stale.status, 409);
assert.equal(stale.headers.has("x-pgarbor-request-id"), false);
const failure = await run(2);
assert.equal(failure.status, 422);
const requestId = failure.headers.get("x-pgarbor-request-id");
assert.match(requestId, /^[0-9a-f]{32}$/);
assert.notEqual(requestId, trace);
const events = async (owner) =>
  (await (await activity(env.DB, owner)).json()).events;
const [unmeasured] = await events("alice");
assert.equal(unmeasured.requestId, requestId);
assert.equal(unmeasured.cpuMs, null);
assert.equal((await events("bob")).length, 0);
assert.match(trace, /^[a-f0-9]{32}$/);
const event = {
  scriptName: "pgarbor-sql",
  logs: [{ message: ["pgarbor:sql:" + trace] }],
  cpuTime: 19,
  wallTime: 47,
};
await meter.tail(
  [
    { ...event, scriptName: "unrelated" },
    { ...event, logs: [] },
    { ...event, logs: event.logs.concat(event.logs) },
    { ...event, cpuTime: -1 },
    { ...event, wallTime: null },
  ],
  env,
);
assert.equal(db.prepare("SELECT count(*) n FROM sql_timing").get().n, 0);
await meter.tail([event, { ...event, cpuTime: 123 }], env);
const [measured] = await events("alice");
assert.deepEqual(measured, { ...unmeasured, cpuMs: 19 });
assert(!JSON.stringify(measured).includes(trace));
db.prepare(
  "INSERT INTO cloud_activity(owner,operation,compute_trace) VALUES('bob','run',?)",
).run(trace);
const [foreign] = await events("bob");
assert.equal(foreign.cpuMs, null);
assert.equal(foreign.requestId, null);
assert(!JSON.stringify(foreign).includes(trace));
await sampleUsage(env.DB);
await sampleUsage(env.DB);
const initial = await report("alice");
assert.equal(initial.used, 2);
assert(!JSON.stringify(initial).includes(trace));
const current = initial.requests.filter((r) => r.day === today);
assert.equal(current[0].cpu_ms, null);
assert.equal(current[0].timed, 0);
assert.equal(current[1].cpu_ms, 19);
assert.equal(current[1].wall_ms, 47);
assert.equal(current[1].timed, 1);
assert.equal(initial.recorded_today, 2);
assert.deepEqual(
  initial.requests
    .filter((r) => r.day === today)
    .map((r) => [r.scope, r.requests]),
  [
    ["github", 1],
    ["project", 1],
  ],
);
assert.deepEqual(initial.storage, {
  current_bytes: 300,
  history_bytes: 200,
  checkpoint_bytes: 200,
  preview_bytes: 400,
  staged_bytes: 500,
  total_bytes: 1600,
  active_previews: 1,
});
assert.deepEqual(initial.samples, [
  { day: today, samples: 1, mean_bytes: 1600, peak_bytes: 1600 },
]);
assert.doesNotMatch(
  JSON.stringify(initial),
  /Confidential|hidden|alice|test|SELECT/,
);
const other = await report("bob");
assert.equal(other.storage.total_bytes, 11);
assert.deepEqual(other.requests, []);
const { checkCollection } = await import("./hosted-usage-check.mjs");
await checkCollection(db, initial, other);
db.exec(`INSERT INTO image_sample VALUES('alice',unixepoch()/3600-800,1);
INSERT INTO request_meter(owner,day,scope,units) VALUES('alice',date('now','-31 days'),'project',1);
DELETE FROM workspace WHERE owner='alice';`);
await sampleUsage(env.DB);
assert.equal((await report("alice")).storage, null);
assert.equal(
  db.prepare("SELECT count(*) n FROM response_meter WHERE owner='alice'").get()
    .n,
  5,
);
assert.equal((await report("alice")).used, 2);
assert.equal(
  db.prepare("SELECT count(*) AS n FROM image_sample WHERE owner='alice'").get()
    .n,
  1,
);
assert.equal(
  db
    .prepare("SELECT count(*) AS n FROM request_meter WHERE owner='alice'")
    .get().n,
  3,
);
db.exec("DELETE FROM user WHERE id='alice'");
await meter.tail([event], env);
await recordResponse(env.DB, "alice", "/sql", new Response("late"));
assert.equal(db.prepare("SELECT count(*) n FROM sql_timing").get().n, 0);
for (const table of [
  "meter_start",
  "response_meter",
  "image_sample",
  "request_meter",
  "query_budget",
])
  assert.equal(
    db
      .prepare("SELECT count(*) AS n FROM " + table + " WHERE owner='alice'")
      .get().n,
    0,
  );
console.log(
  "Usage scope, midnight rollover, storage accounting, duplicate samples, retention and erasure passed",
);
