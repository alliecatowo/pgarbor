// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { health, healthy } from "./backup-health.mjs";
import { coverage } from "../lib/coverage.ts";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdir, readFile, writeFile, readdir } from "node:fs/promises";
import { createInterface } from "node:readline";

// Disposable S3-compatible transport. External cloud credentials never enter this test.
export async function checkObjectStore({
  file,
  run,
  recipient,
  identity,
  env,
  inspect,
}) {
  const secret = randomBytes(32).toString("hex");
  const archive = "vault:pgarbor/studio";
  const remote = file("rclone.conf");
  await mkdir(file("storage/pgarbor"), { recursive: true });
  const server = spawn(
    "rclone",
    ["serve", "s3", file("storage"), "--addr", "127.0.0.1:0"],
    {
      env: {
        PATH: env.PATH,
        HOME: env.PGARBOR_STACK_HOME,
        RCLONE_AUTH_KEY: '"fixture,' + secret + '"',
      },
      stdio: ["ignore", "ignore", "pipe"],
    },
  );
  const stopped = once(server, "exit");
  const timeout = setTimeout(() => server.kill(), 10000);
  try {
    let endpoint;
    for await (const line of createInterface({ input: server.stderr })) {
      endpoint = line.match(/http:\/\/127\.0\.0\.1:\d+/)?.[0];
      if (endpoint) break;
    }
    assert.ok(endpoint, "S3 fixture did not start");
    clearTimeout(timeout);
    await writeFile(
      remote,
      `[vault]
type = s3
provider = Cloudflare
access_key_id = fixture
secret_access_key = ${secret}
endpoint = ${endpoint}
no_check_bucket = true
`,
      { mode: 0o600 },
    );
    await writeFile(
      file("archive.json"),
      JSON.stringify({ archive, recipient, maxAgeHours: 24 }),
    );
    const op = (mode) =>
      JSON.parse(
        run(process.execPath, ["scripts/stack.mjs", mode], {
          RCLONE_CONFIG: remote,
        }),
      );
    const receipt = op("backup");
    assert.deepEqual(op("backup-status"), receipt);
    assert.equal(receipt.images.count, 2);
    const receiptPath = file(receipt.object + ".json");
    const drill = (path) =>
      JSON.parse(
        run(process.execPath, ["scripts/restore-check.mjs", path], {
          RCLONE_CONFIG: remote,
          PGARBOR_ARCHIVE: archive,
          PGARBOR_IDENTITY: identity,
          PGHOST: "invalid.example",
          PGDATABASE: "never_connect",
        }),
      );
    const proof = drill(receiptPath);
    assert.equal(proof.projects, 2);
    assert.equal(proof.bytes, receipt.images.bytes);
    assert.equal(proof.digest, receipt.digest);
    assert.ok(proof.elapsedMs > 0 && proof.snapshotAgeMs >= 0);
    const report = file("restore-report.json");
    const record = async (data) => {
      await writeFile(report, JSON.stringify(data), { mode: 0o600 });
      run(process.execPath, ["scripts/stack.mjs", "record-restore", report]);
    };
    await assert.rejects(record({ ...proof, digest: "f".repeat(64) }));
    await assert.rejects(record({ ...proof, projects: 1 }));
    await assert.rejects(record({ ...proof, elapsedMs: -1 }));
    await record(proof);
    assert.deepEqual(op("backup-status"), receipt);
    const metrics = () => health(file("."));
    const first = metrics();
    assert.ok(healthy(first));
    const cli = JSON.parse(
      run(process.execPath, ["scripts/recovery-monitor.mjs", "backup-health"]),
    );
    assert.equal(cli.restored_seconds, first.restored_seconds);
    assert.ok(!JSON.stringify(cli).includes(receipt.object));
    assert.equal(healthy(health(file("."), Date.now() + 169 * 3600000)), false);
    await inspect("Backup verified", true);
    const path = file("coverage.json");
    process.env.PGARBOR_COVERAGE = path;
    try {
      const { included } = JSON.parse(await readFile(path));
      const current = { ...included[0], status: "ready" };
      const read = (team, change = {}) =>
        coverage(receipt.origin, receipt.issuer, team, [
          { ...current, ...change },
        ]);
      const result = await read(current.team);
      assert.deepEqual(result.restore, {
        started: Date.parse(proof.started),
        elapsedMs: proof.elapsedMs,
      });
      assert.equal((await read("other-team")).restore, undefined);
      assert.equal(
        (await read(current.team, { generation: current.generation + 1 }))
          .restore,
        undefined,
      );
      assert.ok(!JSON.stringify(result).includes(receipt.object));
      const sidecar = path + "." + receipt.object + ".restore";
      await writeFile(sidecar, "invalid");
      assert.equal(metrics().restored_seconds, 0);
      const missing = await read(current.team);
      assert.equal(missing.state, "verified");
      assert.equal(missing.restore, undefined);
      await record(proof);
    } finally {
      delete process.env.PGARBOR_COVERAGE;
    }
    const altered = file("altered.json");
    await writeFile(
      altered,
      JSON.stringify({
        ...receipt,
        images: { ...receipt.images, sha256: "0".repeat(64) },
      }),
      { mode: 0o600 },
    );
    assert.throws(() => drill(altered), /compare project inventory/);
    assert.deepEqual(await readdir(file("storage/pgarbor/studio")), [
      receipt.object,
    ]);
    const config = file("archive.json");
    await writeFile(
      config,
      JSON.stringify({ archive, recipient: "age1other", maxAgeHours: 24 }),
    );
    assert.equal(metrics().restored_seconds, 0);
    assert.equal(metrics().backup_ok, 0);
    await writeFile(
      config,
      JSON.stringify({
        archive,
        recipient,
        maxAgeHours: 24,
        maxRestoreAgeHours: 1,
      }),
    );
    const next = op("backup");
    assert.notEqual(next.object, receipt.object);
    assert.equal(metrics().restored_seconds, first.restored_seconds);
    assert.ok(healthy(metrics()));
    const later = health(file("."), Date.now() + 2 * 3600000);
    assert.ok(later.backup_deadline_seconds > later.observed_seconds);
    assert.equal(healthy(later), false);
    console.log(
      "Backup and independent restore deadlines, rotation and missing evidence passed",
    );
    console.log(
      "S3 fixture restored and verified",
      proof.projects,
      "projects in",
      proof.elapsedMs,
      "ms and rejected an altered inventory",
    );
  } finally {
    clearTimeout(timeout);
    server.kill();
    await stopped;
  }
}
