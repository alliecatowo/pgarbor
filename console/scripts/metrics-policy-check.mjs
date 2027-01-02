// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { inspectSample } from "../app/(site)/integrations/sample.ts";
import { checkHealth } from "./health-workflow-check.mjs";
import { db, env } from "./cloud-test-db.mjs";
import assert from "node:assert/strict";
import { manageMetrics, scrape } from "../free/metrics.mjs";
db.exec(`INSERT INTO workspace(owner,name,revision,image) VALUES('alice','Private',1,x'0123'),('bob','Other',1,x'01');
 INSERT INTO query_budget(owner,day,used) VALUES('alice',date('now'),42);
 INSERT INTO cloud_activity(owner,operation,outcome,started) VALUES('bob','run','failed',unixepoch()),('alice','run','failed',unixepoch()-901),('alice','run','pending',unixepoch()-70);`);
const url = "https://example.invalid/api/free/metrics";
const issue = (password, revision = 1) =>
  manageMetrics(
    new Request(url + "/access", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-revision": String(revision),
      },
      body: JSON.stringify({ password }),
    }),
    env,
    "alice",
    {
      api: {
        verifyPassword: ({ body }) => ({ status: body.password === "test" }),
      },
    },
  );
assert.equal((await issue("wrong")).status, 403);
assert.equal((await issue("test", 2)).status, 409);
const { token } = await (await issue("test")).json();
assert.ok(
  !JSON.stringify(db.prepare("SELECT * FROM metrics_key").all()).includes(
    token,
  ),
);
const read = (headers = {}, qs = "") =>
  scrape(
    new Request(url + qs, {
      headers: { authorization: "Bearer " + token, ...headers },
    }),
    env.DB,
  );
for (const headers of [
  { cookie: "a=b" },
  { origin: "https://example.invalid" },
])
  assert.equal((await read(headers)).status, 403);
assert.equal((await read({}, "?test=1")).status, 403);
for (let i = 1; i <= 20; i++)
  db.prepare(
    "INSERT INTO cloud_activity(owner,operation,outcome,elapsed,branch) VALUES('alice','run','ok',?,'Private')",
  ).run(i * 100);
const body = await (await read()).text();
assert.doesNotMatch(body, /alice|bob|Private|Other|pgam_/);
for (const [key, value] of Object.entries({
  backup_configured: 0,
  backup_overdue: 0,
  backup_stalled: 0,
  requests_15m: 21,
  timed_15m: 20,
  failed_15m: 0,
  unconfirmed_15m: 1,
  requests_today: 42,
  capped_apps: 0,
  exhausted_apps: 0,
  compute_p95_seconds: 1.9,
  file_bytes: 2,
  retained_image_bytes: 2,
  staged_bytes: 0,
  preview_bytes: 0,
  window_full: 0,
}))
  assert.ok(body.includes("pgarbor_cloud_" + key + " " + value + "\n"), key);
const sample = inspectSample(body);
assert.equal(sample.requests, 42);
assert.equal(sample.p95, 1.9);
for (const [timed, p95, slow] of [
  [4, 2.1, false],
  [5, 2, false],
  [5, 2.1, true],
]) {
  const varied = body
    .replace("timed_15m 20", "timed_15m " + timed)
    .replace("compute_p95_seconds 1.9", "compute_p95_seconds " + p95);
  assert.equal(
    inspectSample(varied).alerts.some((a) => a.startsWith("Slow compute")),
    slow,
  );
}
assert.match(sample.alerts.join(" "), /Interrupted SQL/);
for (const invalid of [
  body + body,
  body.replace("daily_limit 120", "daily_limit 0"),
  body.replace("timed_15m 20", "timed_15m 0"),
  body.replace("exhausted_apps 0", "exhausted_apps 1"),
])
  assert.throws(() => inspectSample(invalid));
assert.equal((await read()).status, 429);
db.exec(`UPDATE metrics_key SET last_read=unixepoch()-16;
WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<241)
INSERT INTO cloud_activity(owner,operation,outcome) SELECT 'alice','run','failed' FROM seq`);
const full = await (await read()).text();
assert.equal(inspectSample(full).p95, undefined);
assert.match(inspectSample(full).alerts.join(" "), /Repeated failures/);
assert.match(full, /pgarbor_cloud_window_full 1\n/);
assert.match(full, /pgarbor_cloud_failed_15m 240\n/);
assert.doesNotMatch(full, /compute_p95/);
assert.doesNotMatch(full, /backup_expiry_seconds|backup_confirmed_seconds/);
db.exec(`
 SAVEPOINT app_limits;
 UPDATE metrics_key SET last_read=NULL;
 INSERT INTO sql_key(owner,id,writable,digest,branch_name,daily_limit,daily_used,usage_day,expires) VALUES
 ('alice','hidden-a',0,'a','Private',3,4,date('now'),unixepoch()+600),
 ('alice','hidden-b',0,'b','Private',5,5,date('now','-1 day'),unixepoch()+600),
 ('alice','hidden-paused',0,'paused','Private',2,2,date('now'),unixepoch()+600),
 ('alice','hidden-c',0,'c','Private',NULL,50,date('now'),unixepoch()+600),
 ('alice','hidden-d',0,'d','Private',1,1,date('now'),unixepoch()),
 ('bob','hidden-e',0,'e','Other',1,1,date('now'),unixepoch()+600);
 UPDATE sql_key SET paused_at=unixepoch() WHERE id='hidden-paused';
 INSERT INTO cloud_preview(owner,id,name,source_revision,image,expires) VALUES
 ('alice','test-preview','Private',1,x'01',unixepoch()+600);
 INSERT INTO preview_sql_key(preview,id,writable,digest,branch_name,daily_limit,daily_used,usage_day,expires) VALUES
 ('test-preview','hidden-preview',0,'f','Private',1,1,date('now'),unixepoch()+600);
`);
const apps = await (await read()).text();
assert.match(inspectSample(apps).alerts.join(" "), /App limit reached/);
assert.match(apps, /pgarbor_cloud_capped_apps 3\n/);
assert.match(apps, /pgarbor_cloud_exhausted_apps 2\n/);
assert.doesNotMatch(apps, /Private|hidden-|test-preview|alice|bob/);
assert.match(
  checkHealth(apps, { alarm: true }),
  /app reached its daily SQL limit/,
);
db.exec(
  "UPDATE metrics_key SET last_read=NULL; UPDATE cloud_preview SET expires=unixepoch(); UPDATE sql_key SET daily_limit=10 WHERE id='hidden-a'",
);
const updated = await (await read()).text();
assert.match(updated, /pgarbor_cloud_capped_apps 2\n/);
assert.match(updated, /pgarbor_cloud_exhausted_apps 0\n/);
db.exec("ROLLBACK TO app_limits; RELEASE app_limits");
const checkBackup = async (overdue, stalled) => {
  db.exec("UPDATE metrics_key SET last_read=NULL");
  const text = await (await read()).text();
  assert.match(text, /pgarbor_cloud_backup_configured 1\n/);
  assert.match(text, /pgarbor_cloud_backup_expiry_seconds [1-9][0-9]+\n/);
  assert.ok(text.includes("pgarbor_cloud_backup_overdue " + overdue + "\n"));
  assert.ok(text.includes("pgarbor_cloud_backup_stalled " + stalled + "\n"));
  assert.doesNotMatch(text, /Private|Secret|recipient|alice|bob/);
  return text;
};
db.exec(
  "INSERT INTO github_backup(owner,id,repository,repository_id,repository_owner_id,recipient) VALUES('alice','Private','Secret','1','2','recipient')",
);
await checkBackup(0, 0);
db.exec("UPDATE github_backup SET expires=expires-130000");
const overdue = await checkBackup(1, 0);
assert.match(
  inspectSample(overdue).alerts.join(" "),
  /Backup upload unconfirmed/,
);
assert.match(
  checkHealth(overdue, { alarm: true }),
  /Backup upload unconfirmed/,
);
assert.match(
  checkHealth(
    overdue.replace(/backup_expiry_seconds \d+/, "backup_expiry_seconds 1"),
    { alarm: true },
  ),
  /Reconnect daily backups/,
);
db.exec(
  "UPDATE github_backup SET attempted=unixepoch()-1200,confirmed=unixepoch()-86400",
);
assert.match(
  await checkBackup(0, 1),
  /pgarbor_cloud_backup_confirmed_seconds [1-9][0-9]+\n/,
);
db.exec("UPDATE github_backup SET confirmed=unixepoch()");
await checkBackup(0, 0);
db.exec("UPDATE metrics_key SET expires=unixepoch()");
assert.equal((await read()).status, 401);
assert.equal((await issue("test")).status, 200);
assert.equal((await issue("test")).status, 200);
assert.equal((await issue("test")).status, 409);
db.exec("DELETE FROM workspace");
assert.equal(db.prepare("SELECT count(*) n FROM metrics_key").get().n, 0);
console.log("Metrics expiry, retention, p95, isolation and key policy passed");

const healthy = body.replace("unconfirmed_15m 1", "unconfirmed_15m 0");
const alarm = (sample, options) =>
  checkHealth(sample, { ...options, alarm: true });
checkHealth(healthy);
const slow = healthy.replace(
  "compute_p95_seconds 1.9",
  "compute_p95_seconds 2.001",
);
checkHealth(
  healthy.replace("compute_p95_seconds 1.9", "compute_p95_seconds 2"),
);
checkHealth(slow.replace("timed_15m 20", "timed_15m 4"));
assert.match(alarm(slow.replace("timed_15m 20", "timed_15m 5")), /Compute p95/);
assert.match(
  alarm(slow.replace("timed_15m 20", "timed_15m 22")),
  /Could not verify/,
);
assert.match(
  alarm(healthy.replace("conflict_15m 0", "conflict_15m 3")),
  /concurrent writers/,
);
assert.match(alarm(body), /interrupted/);
assert.match(alarm(full), /Five or more/);
assert.match(alarm(healthy, { required: "true" }), /No backup schedule/);
assert.match(
  alarm(healthy.replace("requests_today 42", "requests_today 108")),
  /daily SQL/,
);
assert.match(
  alarm(healthy.replace("file_bytes 2", "file_bytes 950000")),
  /project file/,
);
assert.match(
  alarm(healthy.replace(/token_expiry_seconds \d+/, "token_expiry_seconds 1")),
  /Rotate/,
);
for (const sample of [
  "",
  healthy + healthy,
  healthy + "::warning::sensitive",
  healthy.replace("failed_15m 0", "failed_15m NaN"),
])
  assert.match(alarm(sample), /Could not verify/);
for (const status of [0, 401, 429, 502])
  assert.match(
    alarm("sensitive", { status }),
    /Could not verify|unavailable|throttled/,
  );
console.log(
  "GitHub health workflow, threshold alerts, scrape failures and redaction passed",
);
