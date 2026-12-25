// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { spawn, execFileSync } from "node:child_process";
import { randomBytes, randomUUID, createHash } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";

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
const child = spawn(
  process.execPath,
  ["scripts/recovery-monitor.mjs", "monitor"],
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
    assert.equal(dashboard.panels.length, 4);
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
    }
  });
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
    "Recovery alerts fired and cleared. All four dashboard queries returned aggregate measurements.",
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
