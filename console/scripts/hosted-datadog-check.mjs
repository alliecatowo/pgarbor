// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync, spawnSync } from "node:child_process";
import {
  mkdtempSync,
  readFileSync,
  writeFileSync,
  rmSync,
  chmodSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";
import { randomBytes } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";
import { db, env as gateway } from "./cloud-test-db.mjs";
import { manageMetrics, scrape } from "../free/metrics.mjs";

const cwd = fileURLToPath(new URL("../ops/hosted/", import.meta.url));
const dir = mkdtempSync(tmpdir() + "/pgarbor-dd-");
const name = "pgarbor-test-" + randomBytes(6).toString("hex");
const env = {
  ...process.env,
  PGARBOR_DD_SITE: "datadoghq.com",
  PGARBOR_DD_ALIAS: "test-project",
  PGARBOR_METRICS_UID: String(process.getuid()),
  PGARBOR_METRICS_FILE: dir + "/token",
  PGARBOR_DD_API_KEY_FILE: dir + "/key",
  TEST_DIR: dir,
};
const compose = (...args) =>
  execFileSync(
    "docker",
    [
      "compose",
      "-p",
      name,
      "-f",
      "datadog.yml",
      "-f",
      "datadog-test.yml",
      ...args,
    ],
    { cwd, env, encoding: "utf8", stdio: "pipe" },
  );
const check = (override) =>
  spawnSync(process.execPath, ["datadog.mjs", "validate"], {
    cwd,
    env: { ...env, ...override },
    stdio: "pipe",
  }).status;
try {
  writeFileSync(dir + "/token", "pgam_" + "a".repeat(64), { mode: 0o600 });
  writeFileSync(dir + "/key", "b".repeat(32), { mode: 0o600 });
  for (const override of [
    { PGARBOR_DD_ALIAS: "bad.alias" },
    { PGARBOR_DD_SITE: "other.invalid" },
    { PGARBOR_METRICS_FILE: dir + "/key" },
    { PGARBOR_DD_API_KEY_FILE: dir + "/token" },
  ])
    assert.equal(check(override), 2);
  chmodSync(dir + "/key", 0o644);
  assert.equal(check({}), 2);
  chmodSync(dir + "/key", 0o600);
  const config = readFileSync(cwd + "datadog.yaml", "utf8");
  assert.match(config, /follow_redirects: false/);
  writeFileSync(
    dir + "/collector.yaml",
    config
      .replace("scheme: https", "scheme: http")
      .replace("pgarbor.vercel.app", "fixture:8000")
      .replace(
        "https://otlp.datadoghq.com/v1/metrics",
        "http://fixture:8000/v1/metrics",
      )
      .replace("scrape_interval: 60s", "scrape_interval: 12s"),
  );
  db.exec(`INSERT INTO workspace(owner,name,revision,image) VALUES('alice','Private',1,x'0102');
 INSERT INTO cloud_activity(owner,operation,outcome,elapsed,branch) VALUES('alice','run','ok',1700,'Private');
 INSERT INTO github_backup(owner,id,repository,repository_id,repository_owner_id,recipient,confirmed) VALUES('alice','Private','Secret','1','2','recipient',unixepoch());`);
  const url = "https://example.invalid/api/free/metrics";
  const issued = await manageMetrics(
    new Request(url + "/access", {
      method: "POST",
      headers: { "content-type": "application/json", "x-revision": "1" },
      body: JSON.stringify({ password: "test" }),
    }),
    gateway,
    "alice",
    { api: { verifyPassword: () => ({ status: true }) } },
  );
  const { token } = await issued.json();
  const sample = await scrape(
    new Request(url, { headers: { authorization: "Bearer " + token } }),
    gateway.DB,
  );
  assert.equal(sample.status, 200);
  writeFileSync(dir + "/metrics", await sample.text());
  const stack = JSON.parse(compose("config", "--format", "json"));
  for (const network of Object.values(stack.networks))
    assert.equal(network.internal, true);
  assert.ok(stack.services.datadog.volumes.every((v) => v.read_only));
  assert.ok(!stack.services.datadog.ports?.length);
  compose(
    "run",
    "--rm",
    "--no-deps",
    "datadog",
    "validate",
    "--config=/etc/otelcol/datadog.yaml",
  );
  compose("up", "-d");
  for (let i = 0; i < 45; i++) {
    await delay(1000);
    const logs = compose("logs", "--no-log-prefix", "--no-color", "fixture");
    if (logs.includes("failed")) throw Error(logs);
    if (logs.includes("retry verified 24")) {
      assert.doesNotMatch(compose("logs", "datadog"), /pgam_|bbbbbbbbbbbbbbbb/);
      console.log(
        "Hosted Datadog relay passed 24 real gateway gauges, scoped headers, redaction, 503 retry and secret checks",
      );
      break;
    }
    if (i === 44) throw Error("No verified OTLP retry");
  }
} finally {
  try {
    compose("down", "--timeout", "2", "--volumes");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
