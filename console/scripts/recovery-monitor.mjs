// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash } from "node:crypto";
import { spawn, execFileSync } from "node:child_process";
import { once } from "node:events";
import {
  chmodSync,
  mkdirSync,
  mkdtempSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { homedir, tmpdir } from "node:os";
import { isAbsolute, join, resolve } from "node:path";
import { storage } from "./storage-health.mjs";
import { health, healthy, render } from "./backup-health.mjs";

const home = resolve(
  process.env.PGARBOR_STACK_HOME || join(homedir(), ".pgarbor-private"),
);
if (process.argv[2] === "storage-health") {
  const report = storage(home);
  console.log(JSON.stringify(report));
  if (report.storage_unknown || report.storage_pressure) process.exitCode = 1;
} else if (process.argv[2] === "backup-health") {
  const report = health(home);
  console.log(JSON.stringify(report));
  if (!healthy(report)) process.exitCode = 1;
} else {
  const name =
    "pgarbor-recovery-" +
    createHash("sha256").update(home).digest("hex").slice(0, 16);
  const args = ["compose", "-p", name, "-f", "ops/recovery.yml"];
  console.log("Recovery monitor project", name);
  if (process.env.PGARBOR_ALERT_WEBHOOK_FILE) {
    if (!isAbsolute(process.env.PGARBOR_ALERT_WEBHOOK_FILE))
      throw Error("Use an absolute webhook file path");
    execFileSync(process.execPath, ["ops/check-webhook.mjs"], {
      stdio: "inherit",
    });
    args.push("-f", "ops/notify.yml");
  }
  const root = mkdtempSync(join(tmpdir(), "pgarbor-health-"));
  chmodSync(root, 0o700);
  const dir = join(root, "gauges");
  mkdirSync(dir);
  chmodSync(dir, 0o755);
  // The read-only container mount begins below the private parent.
  const update = () => {
    const path = join(dir, "backup.prom");
    writeFileSync(path + ".tmp", render({ ...health(home), ...storage(home) }));
    chmodSync(path + ".tmp", 0o644);
    renameSync(path + ".tmp", path);
  };
  let timer;
  try {
    update();
    const child = spawn("docker", [...args, "up"], {
      stdio: "inherit",
      detached: true,
      env: {
        ...process.env,
        PGARBOR_RECOVERY_GAUGES: dir,
        PGARBOR_GRAFANA_PORT: process.env.PGARBOR_RECOVERY_PORT || "3002",
      },
    });
    const stop = () => child.kill("SIGINT");
    process.on("SIGINT", stop);
    process.on("SIGTERM", stop);
    timer = setInterval(() => {
      try {
        update();
      } catch {
        console.error("Recovery metrics write failed");
      }
    }, 10000);
    const [code] = await once(child, "exit");
    process.exitCode = code ?? 1;
  } finally {
    clearInterval(timer);
    rmSync(root, { recursive: true, force: true });
  }
}
