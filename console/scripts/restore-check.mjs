// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { lstatSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { isAbsolute, join } from "node:path";
import { tmpdir } from "node:os";
import { isDeepStrictEqual } from "node:util";
import {
  projectRequest,
  sealProject,
  publishProject,
} from "./project-recovery.mjs";
import { inventory, inventoryQuery } from "./image-inventory.mjs";

process.umask(0o077);
let stage = "check the trusted receipt and recovery settings";
function privateFile(path) {
  if (!path || !isAbsolute(path)) throw Error();
  const stat = lstatSync(path);
  if (!stat.isFile() || stat.uid !== process.getuid() || stat.mode & 0o077)
    throw Error();
}

function drill() {
  const started = Date.now();
  const begin = performance.now();
  const {
    PGARBOR_ARCHIVE: archive,
    PGARBOR_IDENTITY: identity,
    PGARBOR_BIN: bin,
    PATH,
    HOME,
    RCLONE_CONFIG,
  } = process.env;
  const exporting = process.argv[2] === "--project";
  const [path, requestPath, output] = process.argv.slice(exporting ? 3 : 2);
  if (process.argv.length !== (exporting ? 6 : 3)) throw Error();
  privateFile(path);
  privateFile(identity);
  const receipt = JSON.parse(readFileSync(path, "utf8"));
  const {
    object,
    digest,
    started: snapshot,
    verified,
    images,
    archive: source,
  } = receipt;
  const snapshotTime = Date.parse(snapshot);
  if (
    !archive ||
    archive !== source ||
    !bin ||
    !isAbsolute(bin) ||
    typeof object !== "string" ||
    !/^pgarbor-[0-9a-f-]{36}\.dump\.age$/.test(object) ||
    typeof digest !== "string" ||
    !/^[a-f0-9]{64}$/.test(digest) ||
    !(
      snapshotTime > 0 &&
      snapshotTime <= Date.parse(verified) &&
      Date.parse(verified) <= started
    ) ||
    !Number.isSafeInteger(images?.count) ||
    images.count < 1
  )
    throw Error();

  let selection, encrypted;
  if (exporting) {
    stage = "validate request, trusted recipient and output location";
    privateFile(requestPath);
    selection = projectRequest(requestPath, output, receipt);
  }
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
  let startedCluster = false;
  try {
    stage = "initialize isolated cluster";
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
    stage = "start isolated cluster";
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
    startedCluster = true;
    stage = "download, decrypt and verify project files";
    const [database, count] = run(
      "bash",
      ["scripts/recovery.sh", "restore", object, digest],
      {
        HOME,
        RCLONE_CONFIG,
        PGARBOR_ARCHIVE: archive,
        PGARBOR_IDENTITY: identity,
        PGARBOR_BIN: bin,
      },
    ).split(" ");
    if (!/^quarantine_[0-9a-f]{32}$/.test(database)) throw Error();
    stage = "compare project inventory with snapshot";
    const query = (sql) =>
      run("psql", ["-XwAt", "-v", "ON_ERROR_STOP=1", "-c", sql], {
        PGDATABASE: database,
      });
    const rows = JSON.parse(
      query(
        "SELECT coalesce(json_agg(q ORDER BY id),'[]') FROM (" +
          inventoryQuery +
          ") q",
      ),
    );
    if (
      String(images.count) !== count ||
      !isDeepStrictEqual(inventory(rows), images)
    )
      throw Error();
    if (selection) {
      stage = "match the requested project and encrypt the recovered file";
      encrypted = sealProject(selection, rows, query, env);
    }
  } finally {
    // Never delete a cluster directory while a postmaster could still be running.
    if (startedCluster) {
      const previous = stage;
      stage = "stop isolated cluster";
      run("pg_ctl", ["-D", data, "-m", "fast", "-w", "stop"]);
      stage = previous;
    }
    if (stage !== "start isolated cluster")
      rmSync(work, { recursive: true, force: true });
  }
  if (selection) {
    stage = "publish encrypted project to a new file";
    const delivery = publishProject(selection, encrypted);
    console.log(
      JSON.stringify({
        delivery,
        object,
        digest,
        completed: new Date().toISOString(),
        elapsedMs: Math.ceil(performance.now() - begin),
      }),
    );
    return;
  }
  console.log(
    JSON.stringify({
      object,
      digest,
      started: new Date(started).toISOString(),
      snapshotAgeMs: started - snapshotTime,
      elapsedMs: Math.ceil(performance.now() - begin),
      projects: images.count,
      bytes: images.bytes,
    }),
  );
}
try {
  drill();
} catch {
  console.error("Recovery check failed at step — " + stage);
  process.exitCode = 1;
}
