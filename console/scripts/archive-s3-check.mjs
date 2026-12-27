// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { summarize } from "./drill-history.mjs";
import { health, healthy } from "./backup-health.mjs";
import { coverage } from "../lib/coverage.ts";
import { spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdir, readFile, writeFile, readdir, stat } from "node:fs/promises";
import { createInterface } from "node:readline";

// Disposable S3-compatible transport. External cloud credentials never enter this test.
export async function checkObjectStore({
  file,
  run,
  recipient,
  identity,
  env,
  inspect,
  download,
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
    const destination = "vault:pgarbor/canary";
    const synthetic = (path) =>
      JSON.parse(
        run(process.execPath, ["scripts/archive-canary.mjs", path], {
          RCLONE_CONFIG: remote,
          PGARBOR_RECIPIENT: recipient,
          PGHOST: "invalid.example",
          PGDATABASE: "never_connect",
        }),
      );
    assert.throws(() => synthetic(archive), /check the destination/);
    const sample = synthetic(destination);
    assert.equal(sample.archive, destination);
    assert.equal(sample.images.count, 1);
    const samplePath = file("canary.json");
    await writeFile(samplePath, JSON.stringify(sample), { mode: 0o600 });
    const restored = JSON.parse(
      run(process.execPath, ["scripts/restore-check.mjs", samplePath], {
        RCLONE_CONFIG: remote,
        PGARBOR_ARCHIVE: destination,
        PGARBOR_IDENTITY: identity,
      }),
    );
    assert.equal(restored.canaryRowVerified, true);
    assert.equal(restored.inventorySha256, sample.images.sha256);
    assert.equal(restored.digest, sample.digest);
    console.log(
      "Synthetic S3 archive restored and queried independently of the live stack",
    );
    const receipt = op("backup");
    assert.deepEqual(op("backup-status"), receipt);
    assert.equal(receipt.images.count, 2);
    const receiptPath = file(receipt.object + ".json");
    const history = file("drills");
    await mkdir(history, { mode: 0o700 });
    const drill = (path, tracked = true) =>
      JSON.parse(
        run(
          process.execPath,
          [
            "scripts/restore-check.mjs",
            ...(tracked ? ["--track", history] : []),
            path,
          ],
          {
            RCLONE_CONFIG: remote,
            PGARBOR_ARCHIVE: archive,
            PGARBOR_IDENTITY: identity,
            PGHOST: "invalid.example",
            PGDATABASE: "never_connect",
          },
        ),
      );
    const proof = drill(receiptPath);
    assert.equal(proof.projects, 2);
    assert.equal(proof.bytes, receipt.images.bytes);
    assert.equal(proof.digest, receipt.digest);
    assert.ok(proof.elapsedMs > 0 && proof.snapshotAgeMs >= 0);
    const month = proof.started.slice(0, 7);
    const summary = JSON.parse(
      run(process.execPath, ["scripts/drill-history.mjs", history, month]),
    );
    assert.equal(summary.succeeded, 1);
    assert.equal(summary.restore.p95Ms, proof.elapsedMs);
    assert.equal(summary.snapshotAge.worstMs, proof.snapshotAgeMs);
    assert.equal(summary.largestBytes, proof.bytes);
    assert.ok(!JSON.stringify(summary).includes(receipt.digest));
    const delayed = drill(receiptPath, false);
    assert.equal(delayed.digest, receipt.digest);
    const report = file("restore-report.json");
    const record = async (data) => {
      await writeFile(report, JSON.stringify(data), { mode: 0o600 });
      run(process.execPath, ["scripts/stack.mjs", "record-restore", report]);
    };
    await assert.rejects(record(restored));
    await assert.rejects(record({ ...proof, digest: "f".repeat(64) }));
    await assert.rejects(record({ ...proof, projects: 1 }));
    await assert.rejects(record({ ...proof, elapsedMs: -1 }));
    assert.equal(proof.inventorySha256, receipt.images.sha256);
    await assert.rejects(record({ ...proof, inventorySha256: undefined }));
    await assert.rejects(record({ ...proof, inventorySha256: "0".repeat(64) }));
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
    const requestPath = file("project-request.json");
    const request = JSON.parse(await readFile(requestPath));
    const deliveryKey = file("delivery-key");
    run("age-keygen", ["-o", deliveryKey]);
    const customer = run("age-keygen", ["-y", deliveryKey]);
    const output = file("recovered.pga.age");
    const deliver = (target, key = customer) =>
      JSON.parse(
        run(
          process.execPath,
          [
            "scripts/restore-check.mjs",
            "--project",
            receiptPath,
            requestPath,
            target,
          ],
          {
            RCLONE_CONFIG: remote,
            PGARBOR_ARCHIVE: archive,
            PGARBOR_IDENTITY: identity,
            PGARBOR_EXPORT_RECIPIENT: key,
            PGHOST: "invalid.example",
            PGDATABASE: "never_connect",
          },
        ),
      );
    assert.throws(() => deliver(output, recipient), /validate request/);
    const attempt = async (change) => {
      await writeFile(requestPath, JSON.stringify({ ...request, ...change }));
      assert.throws(
        () => deliver(output),
        /validate request|match the requested project/,
      );
      await assert.rejects(stat(output), { code: "ENOENT" });
    };
    await attempt({ origin: "https://other.example.org" });
    await attempt({ started: new Date(0).toISOString() });
    await attempt({ recipient: customer });
    await attempt({ organization: "other" });
    await attempt({ team: "other" });
    await attempt({ generation: 2 });
    await attempt({ bytes: request.bytes + 1 });
    await attempt({ project: "00000000-0000-0000-0000-000000000000" });
    await writeFile(requestPath, JSON.stringify(request));
    const result = deliver(output);
    const ciphertext = await readFile(output);
    assert.equal(
      result.delivery.encryptedSha256,
      createHash("sha256").update(ciphertext).digest("hex"),
    );
    assert.equal(result.delivery.project, request.project);
    assert.equal(result.delivery.recipient, customer);
    assert.equal(result.digest, receipt.digest);
    assert.equal((await stat(output)).mode & 0o777, 0o600);
    assert.throws(() => run("age", ["-d", "-i", identity, output]));
    const recovered = file("recovered.pga");
    run("age", ["-d", "-i", deliveryKey, "-o", recovered, output]);
    assert.ok(
      (await readFile(recovered)).equals(await readFile(download)),
      "Recovered file differs from browser download",
    );
    assert.throws(() => deliver(output), /publish encrypted project/);
    assert.ok((await readFile(output)).equals(ciphertext));
    await assert.rejects(record(result));
    console.log(
      "Scoped project export, separate recipient, byte-exact recovery and overwrite protection passed",
    );
    const path = file("coverage.json");
    process.env.PGARBOR_COVERAGE = path;
    try {
      const { included } = JSON.parse(await readFile(path));
      const current = { ...included[0], status: "ready" };
      const read = (team, change = {}) =>
        coverage(receipt.origin, receipt.issuer, current.organization, team, [
          { ...current, ...change },
        ]);
      const other = await coverage(
        receipt.origin,
        receipt.issuer,
        "other-org",
        current.team,
        [current],
      );
      assert.deepEqual(other.included, []);
      assert.equal(other.restore, undefined);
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
    const beforeFailure = new Date().toISOString().slice(0, 7);
    assert.throws(() => drill(altered), /compare project inventory/);
    const months = new Set([
      month,
      beforeFailure,
      new Date().toISOString().slice(0, 7),
    ]);
    const reports = [...months].map((m) => summarize(history, m));
    assert.equal(
      reports.reduce((n, r) => n + r.attempts, 0),
      2,
    );
    assert.equal(
      reports.reduce((n, r) => n + r.failuresByStep.inventory, 0),
      1,
    );
    console.log(
      "Monthly history counted a full restore and a failed inventory check, excluding project deliveries",
    );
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
    // Two backups arrived before the isolated operator delivered the second drill.
    const current = op("backup");
    assert.equal(next.previous.object, receipt.object);
    assert.equal(current.previous.object, next.object);
    await record(delayed);
    assert.equal(
      metrics().restored_seconds,
      Math.floor((Date.parse(delayed.started) + delayed.elapsedMs) / 1000),
    );
    assert.deepEqual(op("backup-status"), current);
    await assert.rejects(
      stat(file("coverage.json." + current.object + ".restore")),
      { code: "ENOENT" },
    );
    const latestProof = drill(file(current.object + ".json"), false);
    await record(latestProof);
    const recent = metrics();
    assert.ok(healthy(recent));
    await record(proof);
    assert.equal(
      metrics().restore_deadline_seconds,
      recent.restore_deadline_seconds,
    );
    assert.equal(
      JSON.parse(await readFile(file("last-tested-backup.json"))).object,
      current.object,
    );
    const oldProof = JSON.parse(
      await readFile(file("coverage.json." + receipt.object + ".restore")),
    );
    assert.equal(oldProof.started, Date.parse(delayed.started));
    // A new drill of a superseded snapshot cannot reset the active deadline.
    await assert.rejects(record(drill(receiptPath, false)));
    await inspect("Backup verified", true);
    console.log(
      "Delayed restore across two rotations, current coverage and replay ordering passed",
    );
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
