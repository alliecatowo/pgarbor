// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { inventory, inventoryQuery } from "./image-inventory.mjs";
import { checkObjectStore } from "./archive-s3-check.mjs";
import { health, healthy } from "./backup-health.mjs";
import { coverage } from "../lib/coverage.ts";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFile, writeFile, readdir } from "node:fs/promises";
import { join } from "node:path";

export async function checkArchive({ env, file, download, inspect }) {
  const run = (cmd, args, extra = {}) =>
    execFileSync(cmd, args, {
      env: { ...env, HOME: env.PGARBOR_STACK_HOME, ...extra },
      stdio: "pipe",
      encoding: "utf8",
      timeout: 90000,
    }).trim();
  const op = (mode) => run(process.execPath, ["scripts/stack.mjs", mode]);
  const metrics = () => health(file("."));
  assert.equal(healthy(metrics()), false);
  const archive = file("archives");
  const identity = file("restore-key");
  run("age-keygen", ["-o", identity]);
  const recipient = run("age-keygen", ["-y", identity]);
  await writeFile(
    file("archive.json"),
    JSON.stringify({ archive, recipient, maxAgeHours: 24 }),
    { mode: 0o600 },
  );
  assert.throws(() => op("backup-status"));
  const receipt = JSON.parse(op("backup"));
  assert.equal(receipt.recipient, recipient);
  assert.equal(metrics().backup_ok, 1);
  assert.equal(metrics().restored_seconds, 0);
  assert.equal(healthy(metrics()), false);
  const expired = health(file("."), Date.now() + 25 * 3600000);
  assert.ok(expired.backup_deadline_seconds < expired.observed_seconds);
  assert.deepEqual(JSON.parse(op("backup-status")), receipt);
  assert.deepEqual(
    JSON.parse(await readFile(file(receipt.object + ".json"))),
    receipt,
  );
  const reportPath = file("coverage.json");
  process.env.PGARBOR_COVERAGE = reportPath;
  const report = JSON.parse(await readFile(reportPath));
  assert.equal(report.included.length, 1);
  const [project] = report.included;
  assert.ok(project.organization);
  assert.equal(receipt.images.version, 2);
  assert.ok(!JSON.stringify(receipt).includes(project.organization));
  await writeFile(
    reportPath,
    JSON.stringify({
      ...report,
      included: [{ ...project, organization: undefined }],
    }),
  );
  assert.deepEqual(
    await coverage(
      receipt.origin,
      receipt.issuer,
      project.organization,
      project.team,
      [{ ...project, status: "ready" }],
    ),
    { state: "unknown" },
  );
  await writeFile(reportPath, JSON.stringify(report));
  const read = (team, issuer, change = {}) =>
    coverage(receipt.origin, issuer, project.organization, team, [
      { ...project, status: "ready", ...change },
    ]);
  assert.deepEqual((await read("other", receipt.issuer)).included, []);
  assert.deepEqual(
    (
      await read(project.team, receipt.issuer, {
        generation: project.generation + 1,
      })
    ).included,
    [],
  );
  assert.deepEqual(await read(project.team, "https://other.example.org"), {
    state: "unknown",
  });
  await writeFile(
    reportPath,
    JSON.stringify({ ...report, started: Date.now() - 2 * 86400000 }),
  );
  assert.equal((await read(project.team, receipt.issuer)).state, "overdue");
  await writeFile(reportPath, JSON.stringify(report));
  delete process.env.PGARBOR_COVERAGE;
  await inspect("Backup verified");
  const latest = file("latest-backup.json");
  await writeFile(
    latest,
    JSON.stringify({ ...receipt, started: "2001-01-01T00:00:00.000Z" }),
  );
  assert.throws(() => op("backup-status"));
  await writeFile(
    latest,
    JSON.stringify({ ...receipt, issuer: "https://different.example.org" }),
  );
  assert.throws(() => op("backup-status"));
  await writeFile(latest, JSON.stringify(receipt));
  assert.deepEqual(JSON.parse(op("backup-status")), receipt);
  // A real, intact one-project archive lacks the independent marker row.
  const mislabeled = file("mislabeled.json");
  await writeFile(
    mislabeled,
    JSON.stringify({ ...receipt, kind: "pgarbor-archive-canary-v1" }),
    { mode: 0o600 },
  );
  assert.throws(
    () =>
      run(process.execPath, ["scripts/restore-check.mjs", mislabeled], {
        PGARBOR_ARCHIVE: archive,
        PGARBOR_IDENTITY: identity,
      }),
    /verify the restored canary row/,
  );
  // Local Unix socket only. Restore into a second cluster with no runtime processes.
  const data = file("drill");
  run("initdb", [
    "-D",
    data,
    "-U",
    "postgres",
    "-A",
    "trust",
    "--locale=C",
    "--encoding=UTF8",
  ]);
  run("pg_ctl", [
    "-D",
    data,
    "-l",
    file("drill.log"),
    "-o",
    "-h '' -k .",
    "-w",
    "start",
  ]);
  try {
    const target = {
      PGHOST: data,
      PGUSER: "postgres",
      PGDATABASE: "postgres",
      PGARBOR_IDENTITY: identity,
      PGARBOR_ARCHIVE: archive,
    };
    const [database, count] = run(
      "bash",
      ["scripts/recovery.sh", "restore", receipt.object, receipt.digest],
      target,
    ).split(" ");
    assert.equal(count, "1");
    const rows = JSON.parse(
      run(
        "psql",
        [
          "-XwAt",
          "-c",
          "SELECT json_agg(q ORDER BY id) FROM (" + inventoryQuery + ") q",
        ],
        { ...target, PGDATABASE: database },
      ),
    );
    assert.deepEqual(inventory(rows), receipt.images);
    assert.equal(rows[0].organization, project.organization);
    const moved = [{ ...rows[0], organization: "other-organization" }];
    assert.notEqual(inventory(moved).sha256, receipt.images.sha256);
    assert.throws(() => inventory([{ ...rows[0], organization: null }]));
    assert.throws(() => inventory(rows, 3));
    const legacy = inventory(rows, 1);
    assert.deepEqual(legacy, inventory(moved, 1));
    const legacyPath = file("legacy-receipt.json");
    await writeFile(
      legacyPath,
      JSON.stringify({ ...receipt, images: legacy }),
      { mode: 0o600 },
    );
    const legacyProof = JSON.parse(
      run(process.execPath, ["scripts/restore-check.mjs", legacyPath], target),
    );
    assert.equal(legacyProof.projects, 1);
    assert.equal(legacyProof.inventorySha256, undefined);
    console.log("Organization-bound inventory and legacy recovery passed");
    const hex = run(
      "psql",
      [
        "-XwAt",
        "-c",
        "SELECT encode(image,'hex') FROM pga_projects WHERE status='ready'",
      ],
      { ...target, PGDATABASE: database },
    );
    assert.ok(
      hex === (await readFile(download)).toString("hex"),
      "Restored project differs from signed-in download",
    );
  } finally {
    run("pg_ctl", ["-D", data, "-m", "fast", "-w", "stop"]);
  }
  await writeFile(join(archive, receipt.object), "damaged");
  assert.throws(() => op("backup-status"));
  assert.equal(metrics().backup_ok, 0);
  await inspect("Backup check failed");
  const config = file("archive.json");
  await writeFile(
    config,
    JSON.stringify({ archive, recipient: "age1broken", maxAgeHours: 24 }),
  );
  assert.throws(() => op("backup"));
  assert.deepEqual(JSON.parse(await readFile(latest)), receipt);
  assert.equal(
    (await readdir(file("."))).some((name) => name.endsWith(".pgpass")),
    false,
  );
  await checkObjectStore({
    file,
    run,
    recipient,
    identity,
    env,
    inspect,
    download,
  });
  const keys = JSON.parse(await readFile(file("keys.json")));
  assert.equal(
    run(
      "psql",
      [
        "-XwAt",
        "-c",
        "SELECT count(*) FROM pg_roles WHERE rolname LIKE 'pga_backup_%'",
      ],
      {
        PGHOST: "127.0.0.1",
        PGPORT: env.PGARBOR_STACK_DB_PORT,
        PGUSER: "postgres",
        PGDATABASE: "postgres",
        PGPASSWORD: keys.postgres,
      },
    ),
    "0",
  );
  console.log(
    "Verified encrypted archive, isolated byte-exact restore, stale and damaged backup rejection, writer cleanup",
  );
}
