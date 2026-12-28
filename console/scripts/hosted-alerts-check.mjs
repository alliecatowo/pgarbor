// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { mkdtempSync, writeFileSync, readFileSync, rmSync } from "node:fs";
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
  GF_SECURITY_ADMIN_PASSWORD: "unused",
};
async function check(slack, backup = false) {
  const alert = backup ? "PGArborBackupMissing" : "PGArborRepeatedFailures";
  const name = "pgarbor-alert-" + randomBytes(6).toString("hex");
  const files = ["compose", "notify", ...(slack ? ["slack"] : []), "test"];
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
        env: { ...env, BACKUP_TEST: backup ? "1" : "0" },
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
  try {
    compose("up", "-d", "prometheus", "receiver", "alertmanager");
    for (let n = 0; n < 50; n++) {
      await delay(2000);
      const logs = compose("logs", "--no-log-prefix", "receiver").trim();
      if (!logs) continue;
      assert(!logs.includes("sample-only"));
      const entries = logs.split("\n").map((line) => JSON.parse(line));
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
          assert.match(card.text, backup ? /Backup upload/ : /Five or more/);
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
    compose("down", "-v");
  }
}
try {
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
  await Promise.allSettled([
    check(true),
    check(false),
    check(true, true),
    check(false, true),
  ]).then((results) => {
    for (const r of results) if (r.status === "rejected") throw r.reason;
  });
} finally {
  rmSync(dir, { recursive: true, force: true });
}
