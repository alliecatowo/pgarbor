// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import {
  realpathSync,
  mkdtempSync,
  writeFileSync,
  readFileSync,
  rmSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { randomBytes } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import assert from "node:assert/strict";

const cwd = fileURLToPath(new URL("../ops/hosted/", import.meta.url));
const dir = mkdtempSync(tmpdir() + "/pgarbor-alert-");
const env = {
  ...process.env,
  PGARBOR_METRICS_FILE: dir + "/token",
  PGARBOR_METRICS_UID: String(process.getuid()),
  PGARBOR_ALERT_WEBHOOK_FILE: cwd + "../test-url.txt",
  TEST_DIR: dir,
  PGARBOR_SENTRY_DSN_FILE: dir + "/dsn",
  SENTRY_CORE_DIR: realpathSync(cwd + "../../node_modules/@sentry/core"),
  SENTRY_CONVENTIONS_DIR: realpathSync(
    realpathSync(cwd + "../../node_modules/@sentry/core") + "/../conventions",
  ),
  GF_SECURITY_ADMIN_PASSWORD: "unused",
};
async function check(slack, backup = false, sentry = false, scenario) {
  const alert =
    scenario?.alert ??
    (backup ? "PGArborBackupMissing" : "PGArborRepeatedFailures");
  const name = "pgarbor-alert-" + randomBytes(6).toString("hex");
  const files = sentry
    ? ["compose", "sentry", "test", "sentry-test"]
    : ["compose", "notify", ...(slack ? ["slack"] : []), "test"];
  const compose = (...args) =>
    execFileSync(
      "docker",
      [
        "compose",
        "-p",
        name,
        ...files.flatMap((f) => ["-f", f + ".yml"]),
        ...args,
      ],
      {
        cwd,
        env: { ...env, ALERT_SCENARIO: scenario?.name ?? (backup ? "1" : "0") },
        encoding: "utf8",
        stdio: "pipe",
      },
    );
  const config = JSON.parse(compose("config", "--format", "json"));
  for (const n of Object.values(config.networks))
    assert.equal(n.internal, true);
  assert(!config.services.prometheus.secrets?.length);
  assert(
    !JSON.stringify(config.services.alertmanager).includes(dir + "/token"),
  );
  if (sentry) {
    assert(!JSON.stringify(config.services.sentry).includes(dir + "/token"));
    assert(
      !JSON.stringify(config.services.alertmanager).includes(dir + "/dsn"),
    );
    assert(!config.services.sentry.ports);
    assert(!config.services.alertmanager.networks.delivery);
  }
  try {
    compose("up", "-d", "prometheus", "receiver", "alertmanager");
    if (sentry) {
      compose(
        "exec",
        "-T",
        "sentry",
        "node",
        "--input-type=module",
        "-e",
        `
        for(const [alertname,status] of [["unknown","firing"],["PGArborRepeatedFailures","resolved"]]){
          const res=await fetch("http://127.0.0.1:8090/alerts",{method:"POST",body:JSON.stringify({groupLabels:{alertname},status})});
          if(res.status!==400)process.exit(1);
        }
      `,
      );
    }
    for (let n = 0; n < 50; n++) {
      await delay(2000);
      const logs = compose("logs", "--no-log-prefix", "receiver").trim();
      if (!logs) continue;
      assert(!logs.includes("sample-only"));
      const entries = logs.split("\n").map((line) => JSON.parse(line));
      if (sentry) {
        if (entries.length < 2) continue;
        assert.deepEqual(
          entries.map((e) => e.code),
          [503, 200],
        );
        for (const { body } of entries) {
          assert.deepEqual(body.fingerprint, ["pgarbor-cloud", alert]);
          assert.deepEqual(body.tags, { rule: alert });
          assert.match(
            body.message,
            scenario?.message ?? (backup ? /Backup upload/ : /SQL failures/),
          );
          assert.deepEqual(Object.keys(body).sort(), [
            "event_id",
            "fingerprint",
            "level",
            "message",
            "platform",
            "tags",
            "timestamp",
          ]);
        }
        const relay = compose("logs", "sentry");
        assert(!relay.includes("ingest"));
        assert(!relay.includes("sample-only"));
        console.log("Sentry", alert, "firing, retry and redaction passed");
        return;
      }
      if (entries.length < 3) continue;
      assert.deepEqual(
        entries.map((e) => e.code),
        [503, 200, 200],
      );
      entries.forEach(({ body }, i) => {
        const status = i === 2 ? "resolved" : "firing";
        if (slack) {
          const [card] = body.attachments;
          assert.equal(
            card.title,
            "PGArbor · " + status.toUpperCase() + " · " + alert,
          );
          assert.match(
            card.text,
            scenario?.message ?? (backup ? /Backup upload/ : /Five or more/),
          );
          assert.equal(card.title_link, "https://pgarbor.vercel.app/console");
        } else {
          assert.equal(body.groupLabels.alertname, alert);
          assert.equal(body.status, status);
        }
      });
      console.log(
        slack ? "Slack" : "Webhook",
        alert,
        "firing, retry and resolved passed",
      );
      return;
    }
    throw Error("No complete alert cycle");
  } catch (e) {
    console.error(
      compose(
        "logs",
        "--tail",
        "6",
        "prometheus",
        "alertmanager",
        "receiver",
      ).slice(-2500),
    );
    throw e;
  } finally {
    compose("down", "-v", "--timeout", "1");
  }
}
try {
  const dsn = "https://" + "a".repeat(32) + "@o123.ingest.us.sentry.io/456";
  const validate = () =>
    execFileSync(process.execPath, ["sentry.mjs", "validate"], {
      env,
      cwd,
      stdio: "pipe",
    });
  writeFileSync(dir + "/dsn", dsn + ".example.com", { mode: 0o600 });
  assert.throws(validate);
  writeFileSync(dir + "/dsn", dsn);
  validate();
  const drill = execFileSync(
    process.execPath,
    ["--import", "./sentry-intake.mjs", "sentry.mjs", "drill"],
    { cwd, env: { ...env, DRILL_CHECK: "1" }, encoding: "utf8" },
  );
  assert.match(drill, /^Sentry accepted PGArborDeliveryTest [a-f0-9]{32}\n$/);
  const rules = [
    ...readFileSync(cwd + "alerts.yml", "utf8").matchAll(/- alert: (\w+)/g),
  ].map((m) => m[1]);
  for (const name of rules)
    assert(readFileSync(cwd + "sentry.mjs", "utf8").includes('"' + name + '"'));
  writeFileSync(dir + "/token", "sample-only", { mode: 0o600 });
  writeFileSync(
    dir + "/prometheus.yml",
    readFileSync(cwd + "prometheus.yml", "utf8")
      .replace("scheme: https", "scheme: http")
      .replace("pgarbor.vercel.app", "receiver:8000")
      .replace("interval: 1m", "interval: 1s")
      .replace("interval: 30s", "interval: 1s"),
  );
  writeFileSync(
    dir + "/alerts.yml",
    readFileSync(cwd + "alerts.yml", "utf8").replaceAll("for: 1m", "for: 2s"),
  );
  // Each stack needs three or four isolated networks. Bound parallelism
  // to stay within Docker's default address pool on a shared runner.
  const checks = [
    () => check(false, false, true),
    () => check(false, true, true),
    () =>
      check(false, false, true, {
        name: "app",
        alert: "PGArborAppBudget",
        message: /daily SQL limit/,
      }),
    () =>
      check(false, false, true, {
        name: "slow",
        alert: "PGArborSlowCompute",
        message: /Compute p95/,
      }),
    () =>
      check(true, false, false, {
        name: "conflict",
        alert: "PGArborWriteConflicts",
        message: /conflicts/,
      }),
    () =>
      check(false, false, false, {
        name: "capacity",
        alert: "PGArborFileCapacity",
      }),
    () => check(true),
    () => check(false),
    () => check(true, true),
    () => check(false, true),
  ];
  while (checks.length) {
    const results = await Promise.allSettled(
      checks.splice(0, 4).map((run) => run()),
    );
    for (const r of results) if (r.status === "rejected") throw r.reason;
  }
} finally {
  rmSync(dir, { recursive: true, force: true });
}
