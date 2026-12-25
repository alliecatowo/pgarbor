// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { spawn, spawnSync, execFileSync } from "node:child_process";
import { randomBytes, randomUUID, createHash } from "node:crypto";
import { once } from "node:events";
import {
  mkdtemp,
  rm,
  writeFile,
  mkdir,
  symlink,
  rename,
  chmod,
} from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";

import { storage } from "../scripts/storage-health.mjs";

const dir = await mkdtemp(join(tmpdir(), "recovery-check-"));
const project =
  "pgarbor-recovery-" +
  createHash("sha256").update(dir).digest("hex").slice(0, 16);
const admin = randomBytes(24).toString("hex");
const env = {
  ...process.env,
  PGARBOR_STACK_HOME: dir,
  PGARBOR_RECOVERY_PORT: "0",
  GF_SECURITY_ADMIN_PASSWORD: admin,
};
delete env.PGARBOR_ALERT_WEBHOOK_FILE;
const compose = (...args) =>
  execFileSync(
    "docker",
    ["compose", "-p", project, "-f", "ops/recovery.yml", ...args],
    {
      env: { ...env, PGARBOR_RECOVERY_GAUGES: dir + "/unused" },
      encoding: "utf8",
      stdio: "pipe",
      timeout: 30000,
    },
  ).trim();
const data = join(dir, "postgres");
const wal = join(data, "pg_wal");
const state = join(dir, "pressure-test");
const inject = async (mode) => {
  await writeFile(state + ".tmp", mode, { mode: 0o600 });
  await rename(state + ".tmp", state);
};
async function checkStorage() {
  const probe =
    (free, total = 100n) =>
    () => ({ bsize: 1n, frsize: 1024n ** 3n, blocks: total, bavail: free });
  assert.equal(storage(dir, probe(50n)).storage_unknown, 2);
  await mkdir(data, { mode: 0o700 });
  await symlink(data, wal);
  assert.equal(storage(dir, probe(50n)).storage_unknown, 1);
  await rm(wal);
  await mkdir(wal, { mode: 0o700 });
  await chmod(data, 0o755);
  assert.equal(storage(dir, probe(50n)).storage_unknown, 2);
  await chmod(data, 0o700);
  assert.equal(storage(dir, probe(0n, 0n)).storage_unknown, 3);
  assert.equal(storage(dir, probe(101n)).storage_unknown, 3);
  for (const [free, total, level] of [
    [11n, 100n, 0],
    [10n, 100n, 1],
    [2n, 100n, 2],
    [5n, 12n, 1],
    [1n, 12n, 2],
    [0n, 12n, 2],
  ]) {
    const report = storage(dir, probe(free, total));
    assert.equal(report.storage_pressure, level);
    assert.equal(report.wal_available_bytes, Number(free) * 1024 ** 3);
  }
  const real = storage(dir);
  assert.equal(real.storage_unknown, 0);
  assert.ok(real.data_available_bytes >= 0);
  const result = spawnSync(
    process.execPath,
    ["scripts/recovery-monitor.mjs", "storage-health"],
    { env, encoding: "utf8" },
  );
  assert.equal(result.status, real.storage_pressure ? 1 : 0);
  assert.equal(JSON.parse(result.stdout).storage_unknown, 0);
  assert.ok(!result.stdout.includes(dir));
  await inject("normal");
}
await checkStorage();
const child = spawn(
  process.execPath,
  [
    "--import",
    "./ops/storage-fixture.mjs",
    "scripts/recovery-monitor.mjs",
    "monitor",
  ],
  { env, stdio: "inherit" },
);
const exited = once(child, "exit");
async function wait(test) {
  for (let i = 0; ; i++) {
    assert.equal(child.exitCode, null);
    try {
      await test();
      return;
    } catch (e) {
      if (i >= 90) throw e;
      await delay(1000);
    }
  }
}
try {
  let origin;
  const get = async (path) => {
    const r = await fetch(origin + "/api/" + path, {
      headers: {
        Authorization:
          "Basic " + Buffer.from("admin:" + admin).toString("base64"),
      },
      redirect: "error",
      signal: AbortSignal.timeout(3000),
    });
    assert.equal(r.status, 200);
    return r.json();
  };
  const query = async (path) =>
    (await get("datasources/proxy/uid/pgarbor/api/v1/" + path)).data;
  const firing = async () =>
    (await query("alerts")).alerts
      .filter((a) => a.state === "firing")
      .map((a) => a.labels.alertname)
      .sort();
  await wait(async () => {
    if (!origin) {
      const address = compose("port", "grafana", "3000");
      assert.match(address, /^127\.0\.0\.1:\d+$/);
      origin = "http://" + address;
    }
    assert.deepEqual(await firing(), [
      "BackupUnavailable",
      "RestoreDrillOverdue",
    ]);
  });
  const file = (name, data) =>
    writeFile(join(dir, name), JSON.stringify(data), { mode: 0o600 });
  const object = "pgarbor-" + randomUUID() + ".dump.age";
  const started = Date.now() - 60000,
    verified = started + 5000;
  const identity = {
    origin: "https://example.invalid",
    issuer: "https://issuer.invalid",
  };
  const policy = {
    archive: "vault:private",
    recipient: "age1fixture",
    maxAgeHours: 12,
  };
  const receipt = {
    object,
    ...identity,
    ...policy,
    started: new Date(started).toISOString(),
    verified: new Date(verified).toISOString(),
  };
  await file("identity.json", {
    BETTER_AUTH_URL: identity.origin,
    PGARBOR_OIDC_ISSUER: identity.issuer,
  });
  await file("archive.json", policy);
  await file("latest-backup.json", receipt);
  await file("coverage.json", {
    ...identity,
    object,
    started,
    verified,
    maxAgeHours: 12,
  });
  await file("coverage.json." + object, { ok: true, checked: verified });
  await file("last-tested-backup.json", receipt);
  await file("coverage.json." + object + ".restore", {
    object,
    started: verified + 1000,
    elapsedMs: 100,
  });
  await wait(async () => {
    assert.deepEqual(await firing(), []);
    const { dashboard } = await get("dashboards/uid/pgarbor-recovery");
    assert.equal(dashboard.panels.length, 10);
    for (const panel of dashboard.panels) {
      const { result } = await query(
        "query?query=" + encodeURIComponent(panel.targets[0].expr),
      );
      assert.equal(result.length, 1);
      assert.ok(
        Object.keys(result[0].metric).every((k) =>
          ["instance", "job", "__name__"].includes(k),
        ),
      );
      assert.ok(Number(result[0].value[1]) >= 0);
      if (panel.id >= 5)
        assert.equal(
          Number(result[0].value[1]),
          panel.id % 2 ? 50 * 1024 ** 3 : 50,
        );
    }
  });
  for (const [mode, expected] of [
    ["low", ["StackStorageLow"]],
    ["critical", ["StackStorageCritical"]],
    ["unreadable", ["StackStorageUnknown"]],
    ["normal", []],
  ]) {
    await inject(mode);
    await wait(async () => {
      assert.deepEqual(await firing(), expected);
      const { result } = await query(
        "query?query=pgarbor_recovery_storage_unknown",
      );
      assert.equal(result[0].value[1], mode === "unreadable" ? "1" : "0");
    });
  }
  console.log(
    "Private filesystem checks, low space, critical space and missing readings passed",
  );
  compose("stop", "collector");
  await wait(async () =>
    assert.deepEqual(await firing(), ["RecoveryMonitorStale"]),
  );
  compose("start", "collector");
  await wait(async () => {
    assert.deepEqual(await firing(), []);
    const { result } = await query("query?query=pgarbor_recovery_backup_ok");
    assert.equal(result[0]?.value[1], "1");
  });
  console.log(
    "Recovery alerts fired and cleared. All ten dashboard queries returned aggregate measurements.",
  );
} finally {
  if (child.exitCode === null) child.kill("SIGTERM");
  await exited;
  try {
    compose("down", "-v");
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}
