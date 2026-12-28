// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createServer } from "node:http";
import { once } from "node:events";
import { execFile } from "node:child_process";
import { promisify } from "node:util";
import { mkdtemp, readFile, writeFile, stat, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { batch } from "./databricks-usage.mjs";

const header =
  "day_utc,requests,project,preview,migration,github,editor,review,unclassified,storage_samples,mean_image_bytes,peak_image_bytes,timed_requests,sql_cpu_ms,sql_wall_ms,report_id,transfer_full_day,sql_response_bytes,file_response_bytes,backup_response_bytes,monitor_response_bytes,api_response_bytes";
const report = "meter_" + "a".repeat(32);
const csv = (start) =>
  [
    header,
    ...Array.from({ length: 31 }, (_, i) => {
      const date = new Date(Date.UTC(2025, 0, start + i))
        .toISOString()
        .slice(0, 10);
      return (
        date +
        (date === "2025-01-01"
          ? ",0,0,0,0,0,0,0,0,0,,,0,,,"
          : ",1,1,0,0,0,0,0,0,12,50,100,1,5,8,") +
        report +
        (date === "2025-01-01" ? ",,,,,," : ",1,1,2,3,4,5")
      );
    }),
  ].join("\r\n");
const a = csv(1),
  b = csv(2);
const data = batch([a, b]);
assert.equal(data.days, 31);
assert.deepEqual(batch([b, a, a]), data);
assert.ok(!data.body.includes(report));
const lines = data.body
  .trim()
  .split("\n")
  .map((line) => JSON.parse(line));
assert.equal(lines[0].sql_cpu_ms, null);
assert.equal(lines[0].sql_response_bytes, null);
assert.equal(lines[0].mean_image_bytes, null);
assert.equal(lines[1].preview, 0);
assert.equal(lines.at(-1).day_utc, "2025-01-31");
assert.throws(() => batch([a, b.replace(",5,8,", ",7,8,")]), /Overlapping/);
assert.throws(
  () => batch([a, b.replaceAll(report, "meter_" + "b".repeat(32))]),
  /Different account/,
);
assert.throws(() => batch([a.replace(",5,8,", ",5,abc,")]));
assert.throws(() => batch([a.replace(",50,100,", ",150,100,")]));
assert.throws(() => batch([a.replace("project", "payload")]));
assert.throws(() => batch([a], Date.UTC(2025, 0, 2)));

// Test the portable review and aggregate SQL over the actual prepared rows.
const sql = await readFile(
  new URL("../ops/hosted/usage.sql", import.meta.url),
  "utf8",
);
const schema = sql.match(/schema => '([^']+)'/)[1];
const keys = Object.keys(lines[0]);
assert.deepEqual(
  schema.split(", ").map((col) => col.split(" ")[0]),
  keys,
);
const db = new DatabaseSync(":memory:");
db.exec("CREATE TABLE pgarbor_usage_source (" + schema + ")");
const add = db.prepare(
  "INSERT INTO pgarbor_usage_source VALUES (" +
    keys.map(() => "?").join(",") +
    ")",
);
for (const line of [
  ...lines,
  lines[0],
  lines[1],
  { ...lines[1], sql_cpu_ms: 42 },
  { ...lines[2], day_utc: "2025-02-01", version: 2 },
])
  add.run(...Object.values(line));
const [, review, exceptions, summary] = sql.split(";");
db.exec(review.replace("CREATE OR REPLACE TEMPORARY", "CREATE TEMPORARY"));
assert.deepEqual(
  db
    .prepare(exceptions)
    .all()
    .map((x) => x.day_status)
    .sort(),
  ["conflict", "conflict", "invalid"],
);
const totals = db.prepare(summary).get();
assert.equal(totals.reported_days, 30);
assert.equal(totals.requests, 29);
assert.equal(totals.full_transfer_days, 29);
assert.equal(totals.full_day_bytes, 29 * 15);
db.close();

const dir = await mkdtemp(join(tmpdir(), "pgarbor-volume-check-"));
const prefix = "/api/2.0/fs/";
const volume = "/Volumes/main/usage/pgarbor";
const file = prefix + "files" + volume + "/" + data.name;
let object,
  puts = 0,
  reads = 0,
  invalid = false;
const server = createServer(async (req, res) => {
  const missing = () =>
    res
      .writeHead(404, {
        "Content-Type": "application/json",
        "x-databricks-error-code": "RESOURCE_DOES_NOT_EXIST",
      })
      .end();
  if (req.url === "/.well-known/databricks-config") return missing();
  if (req.headers.authorization !== "Bearer fixture-only") {
    invalid = true;
    return res.writeHead(403).end();
  }
  if (req.method === "HEAD") {
    if (
      req.url === prefix + "directories" + volume ||
      (req.url === file && object)
    )
      return res
        .writeHead(200, { "content-length": object?.length ?? 0 })
        .end();
    return missing();
  }
  if (req.method === "PUT" && req.url === file + "?overwrite=false") {
    if (object) return res.writeHead(409).end();
    const chunks = [];
    for await (const c of req) chunks.push(c);
    object = Buffer.concat(chunks);
    puts++;
    return res.writeHead(204).end();
  }
  if (req.method === "GET" && req.url === file && object) {
    reads++;
    return res.end(object);
  }
  invalid = true;
  res.writeHead(400).end();
});
try {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const config = join(dir, "config");
  await writeFile(
    config,
    `[localtest]\nhost=http://127.0.0.1:${server.address().port}\ntoken=fixture-only\n`,
    { mode: 0o600 },
  );
  const script = fileURLToPath(
    new URL("./databricks-usage.mjs", import.meta.url),
  );
  const run = (...args) =>
    promisify(execFile)(process.execPath, [script, ...args, "a.csv", "b.csv"], {
      cwd: dir,
      timeout: 20000,
      env: {
        PATH: process.env.PATH,
        HOME: dir,
        DATABRICKS_HOST: "http://127.0.0.1:1",
        DATABRICKS_TOKEN: "wrong",
        DATABRICKS_CONFIG_FILE: config,
      },
    });
  await writeFile(join(dir, "a.csv"), a);
  await writeFile(join(dir, "b.csv"), b);
  await run("prepare", dir);
  assert.equal(await readFile(join(dir, data.name), "utf8"), data.body);
  assert.equal((await stat(join(dir, data.name))).mode & 0o077, 0);
  await assert.rejects(run("prepare", dir));
  const upload = () => run("upload", "localtest", "dbfs:" + volume);
  await assert.rejects(
    run("upload", "localtest", "dbfs:" + volume + "/../bad"),
  );
  await upload();
  assert.equal(object.toString(), data.body);
  await upload();
  object = Buffer.from("different");
  await assert.rejects(upload(), /Could not verify/);
  assert.equal(puts, 1);
  assert.equal(reads, 3);
  assert.equal(invalid, false);
  console.log(
    "Hosted usage exports, overlap checks, CLI create-only upload, replay and read-back mismatch passed",
  );
} finally {
  server.close();
  await rm(dir, { recursive: true, force: true });
}
