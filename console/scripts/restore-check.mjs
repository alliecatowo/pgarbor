// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { startDrill, steps } from "./drill-history.mjs";
import { recoveryCluster } from "./recovery-cluster.mjs";
import { lstatSync, readFileSync, writeFileSync } from "node:fs";
import { isAbsolute, join } from "node:path";
import { isDeepStrictEqual } from "node:util";
import {
  projectRequest,
  sealProject,
  publishProject,
} from "./project-recovery.mjs";
import { inventory, inventoryQuery } from "./image-inventory.mjs";

process.umask(0o077);
let stage = steps.setup;
function privateFile(path) {
  if (!path || !isAbsolute(path)) throw Error();
  const stat = lstatSync(path);
  if (!stat.isFile() || stat.uid !== process.getuid() || stat.mode & 0o077)
    throw Error();
}

function drill(started, begin, tracked) {
  const {
    PGARBOR_ARCHIVE: archive,
    PGARBOR_IDENTITY: identity,
    PGARBOR_BIN: bin,
    HOME,
    RCLONE_CONFIG,
  } = process.env;
  const exporting = process.argv[2] === "--project";
  const [path, requestPath, output] = process.argv.slice(
    exporting ? 3 : tracked ? 4 : 2,
  );
  if (process.argv.length !== (exporting ? 6 : tracked ? 5 : 3)) throw Error();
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
  const canary = receipt.kind === "pgarbor-archive-canary-v1";
  if (receipt.kind !== undefined && !canary) throw Error();
  if (
    canary &&
    (tracked || exporting || images.version !== 2 || images.count !== 1)
  )
    throw Error();
  if (exporting) {
    stage = "validate request, trusted recipient and output location";
    privateFile(requestPath);
    selection = projectRequest(requestPath, output, receipt);
  }
  recoveryCluster(
    (next) => {
      const previous = stage;
      stage = next;
      return previous;
    },
    ({ run, env, work }) => {
      stage = steps.restore;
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
      stage = steps.inventory;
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
        !isDeepStrictEqual(
          inventory(rows, images.version === undefined ? 1 : images.version),
          images,
        )
      )
        throw Error();
      if (canary) {
        stage = "verify the restored canary row";
        const path = join(work, "restored.pga");
        const hex = query(
          "SELECT encode(image,'hex') FROM public.pga_projects WHERE status='ready'",
        );
        writeFileSync(path, Buffer.from(hex, "hex"), { flag: "wx" });
        const result = JSON.parse(
          run(bin, [
            "--json",
            "exec",
            path,
            "-c",
            "SELECT marker FROM archive_canary",
          ]),
        );
        if (!isDeepStrictEqual(result.statements[0].rows, [[rows[0].id]]))
          throw Error();
      }
      if (selection) {
        stage = "match the requested project and encrypt the recovered file";
        encrypted = sealProject(selection, rows, query, env);
      }
    },
  );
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
  return {
    receipt,
    proof: {
      ...(canary ? { kind: receipt.kind, canaryRowVerified: true } : {}),
      object,
      digest,
      started: new Date(started).toISOString(),
      snapshotAgeMs: started - snapshotTime,
      elapsedMs: Math.ceil(performance.now() - begin),
      inventorySha256: images.version === 2 ? images.sha256 : undefined,
      projects: images.count,
      bytes: images.bytes,
    },
  };
}
try {
  const tracked = process.argv[2] === "--track";
  const started = Date.now(),
    begin = performance.now();
  let finish;
  if (tracked) {
    stage = "create a private restore history entry";
    if (process.argv.length !== 5) throw Error();
    finish = startDrill(process.argv[3], started);
  }
  stage = steps.setup;
  let result;
  try {
    result = drill(started, begin, tracked);
  } catch (error) {
    finish?.(null, null, stage);
    throw error;
  }
  if (result) {
    stage = "record the completed restore check";
    finish?.(result.proof, result.receipt);
    console.log(JSON.stringify(result.proof));
  }
} catch {
  console.error("Recovery check failed at step — " + stage);
  process.exitCode = 1;
}
