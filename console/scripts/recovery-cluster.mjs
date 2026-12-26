// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { steps } from "./drill-history.mjs";

// The callback is synchronous. Use a private Unix socket and no ambient PG settings.
export function recoveryCluster(progress, task) {
  const { PATH } = process.env;
  const work = mkdtempSync(join(tmpdir(), "pga-"));
  const data = join(work, "db");
  const env = {
    PATH,
    HOME: work,
    LANG: "C",
    TMPDIR: work,
    PGUSER: "postgres",
    PGDATABASE: "postgres",
    PGHOST: data,
  };
  const run = (cmd, args, extra = {}) =>
    execFileSync(cmd, args, {
      env: { ...env, ...extra },
      encoding: "utf8",
      stdio: "pipe",
      maxBuffer: 32 * 1024 * 1024,
    }).trim();
  let startedCluster = false,
    starting = false;
  try {
    progress(steps.init);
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
    progress(steps.startup);
    starting = true;
    run("pg_ctl", [
      "-D",
      data,
      "-l",
      join(work, "cluster.log"),
      "-o",
      "-h '' -k .",
      "-w",
      "start",
    ]);
    starting = false;
    startedCluster = true;
    return task({ run, env, work });
  } finally {
    // Never delete a cluster directory while a postmaster could still be running.
    if (startedCluster) {
      const previous = progress(steps.shutdown);
      run("pg_ctl", ["-D", data, "-m", "fast", "-w", "stop"]);
      progress(previous);
    }
    if (!starting) rmSync(work, { recursive: true, force: true });
  }
}
