// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash } from "node:crypto";
import { open, readFile } from "node:fs/promises";
import { join } from "node:path";
import { parseArgs } from "node:util";
import {
  Worker,
  isMainThread,
  workerData,
  parentPort,
} from "node:worker_threads";
import { unlock } from "../lib/age-files.ts";
import { readManifest } from "../lib/backup-manifest.ts";

const usage = `mise run verify-backup -- DIRECTORY KEY_FILE [--checks TRUSTED_JSON] [--max-age-hours 36] [--sha256 EXPECTED_DIGEST] [--revision EXPECTED_REVISION] [--prometheus]
Read project.pga.age and manifest.json from an extracted GitHub artifact.
Use a separate, trusted checks file containing an array of {branch, sql} objects.
Each statement must return one Boolean true. All writes are discarded.
Prepare dependencies with mise exec -- pnpm --dir console install --frozen-lockfile and mise run wasm.`;

async function input(path, max) {
  const handle = await open(path, "r");
  try {
    const info = await handle.stat();
    if (!info.isFile() || !info.size || info.size > max) throw Error();
    const bytes = Buffer.alloc(info.size + 1);
    const { bytesRead } = await handle.read(bytes, 0, bytes.length, 0);
    if (bytesRead !== info.size) throw Error();
    return new File([bytes.subarray(0, bytesRead)], "input");
  } finally {
    await handle.close();
  }
}

async function verify(options, progress) {
  const { directory, key, checks, sha256, maxAge } = options;
  let tests = [];
  if (checks) {
    progress("checks-file");
    tests = JSON.parse(
      new TextDecoder("utf-8", { fatal: true }).decode(
        await (await input(checks, 65536)).arrayBuffer(),
      ),
    );
    if (
      !Array.isArray(tests) ||
      !tests.length ||
      tests.length > 16 ||
      tests.some(
        (t) =>
          !t ||
          Object.keys(t).length !== 2 ||
          typeof t.branch !== "string" ||
          !t.branch ||
          t.branch.length > 200 ||
          typeof t.sql !== "string" ||
          !t.sql.trim() ||
          t.sql.length > 8192 ||
          !t.branch.isWellFormed() ||
          !t.sql.isWellFormed() ||
          t.sql.includes("\0") ||
          t.branch.includes("\0"),
      )
    )
      throw Error();
  }
  progress("manifest");
  const manifest = await readManifest(
    await input(join(directory, "manifest.json"), 4096),
  );
  if (options.revision !== undefined && manifest.revision !== options.revision)
    throw Error();
  progress("freshness");
  const received = Date.parse(manifest.received);
  const age = Date.now() - received;
  if (age < -120000 || age > maxAge * 3600000) throw Error();
  progress("checksum");
  const file = await input(join(directory, "project.pga.age"), 1048576 + 8192);
  const digest = createHash("sha256")
    .update(new Uint8Array(await file.arrayBuffer()))
    .digest("hex");
  if (digest !== manifest.sha256 || (sha256 !== undefined && sha256 !== digest))
    throw Error();
  progress("decrypt");
  const image = new Uint8Array(
    await (await unlock(file, await input(key, 16384))).arrayBuffer(),
  );
  if (!image.length || image.length > 1048576) throw Error();
  progress("engine");
  const wasm = await WebAssembly.compile(
    await readFile(
      new URL("../../demo/web/pkg/pgarbor_wasm_bg.wasm", import.meta.url),
    ),
  );
  async function fresh(id) {
    const engine = await import(
      "../../demo/web/pkg/pgarbor_wasm.js?check=" + id
    );
    await engine.default({ module_or_path: wasm });
    const names = engine.open_image(image);
    if (!names.includes("main")) throw Error();
    return { engine, names };
  }
  function run({ engine, names }, branch, sql) {
    if (
      !names.includes(branch) ||
      !JSON.parse(engine.switch_branch(branch)).ok ||
      engine.current_branch() !== branch
    )
      throw Error();
    const { ok, results } = JSON.parse(engine.exec(sql));
    if (!ok || results.length !== 1 || engine.transaction_status() !== "I")
      throw Error();
    return results[0];
  }
  progress("branches");
  const db = await fresh(0);
  for (const branch of db.names)
    run(
      db,
      branch,
      "SELECT table_name, column_name FROM information_schema.columns WHERE table_schema = 'public'",
    );
  for (const [i, t] of tests.entries()) {
    progress("assertion", i + 1);
    const r = run(await fresh(i + 1), t.branch, t.sql);
    if (
      r.columns.length !== 1 ||
      r.columns[0].type_oid !== 16 ||
      r.rows.length !== 1 ||
      r.rows[0][0] !== "t"
    )
      throw Error();
  }
  return {
    branches: db.names.length,
    checks: tests.length,
    received: Math.floor(received / 1000),
    revision: Number(manifest.revision),
  };
}

if (!isMainThread) {
  // Keep worker output private, including diagnostics emitted by the WASM runtime.
  try {
    const result = await verify(workerData, (stage, index) =>
      parentPort.postMessage({ stage, index }),
    );
    parentPort.postMessage({ result });
  } catch {
    process.exitCode = 1;
  }
} else {
  let stage = "arguments",
    index;
  const args = process.argv.slice(2);
  function finish(result) {
    const checked = Math.floor(Date.now() / 1000);
    if (args.includes("--prometheus")) {
      console.log("pgarbor_backup_verify_success " + Number(!!result));
      console.log("pgarbor_backup_verify_timestamp_seconds " + checked);
      if (result)
        console.log(
          "pgarbor_backup_verify_received_seconds " +
            result.received +
            "\npgarbor_backup_verify_checks " +
            result.checks,
        );
    } else
      console.log(
        JSON.stringify(
          result
            ? { ok: true, checked, ...result }
            : { ok: false, checked, stage, index },
        ),
      );
    if (!result) process.exitCode = 1;
  }
  async function main() {
    const { values, positionals } = parseArgs({
      args,
      allowPositionals: true,
      options: {
        checks: { type: "string" },
        sha256: { type: "string" },
        revision: { type: "string" },
        "max-age-hours": { type: "string", default: "36" },
        prometheus: { type: "boolean" },
        help: { type: "boolean", short: "h" },
      },
    });
    if (values.help) return console.log(usage);
    const [directory, key] = positionals;
    const { checks, sha256, revision } = values;
    const hours = values["max-age-hours"];
    if (
      positionals.length !== 2 ||
      !directory ||
      !key ||
      checks === "" ||
      (revision !== undefined && !/^[1-9]\d*$/.test(revision)) ||
      !/^\d{1,5}$/.test(hours) ||
      Number(hours) < 1 ||
      (sha256 !== undefined && !/^[a-f0-9]{64}$/.test(sha256))
    )
      throw Error();
    stage = "worker";
    const worker = new Worker(new URL(import.meta.url), {
      workerData: {
        directory,
        key,
        checks,
        sha256,
        revision,
        maxAge: Number(hours),
      },
      stdout: true,
      stderr: true,
    });
    worker.stdout.resume();
    worker.stderr.resume();
    let result,
      expired = false;
    const timer = setTimeout(() => {
      expired = true;
      void worker.terminate();
    }, 60000);
    worker.on("message", (msg) => {
      if (msg.result) result = msg.result;
      else {
        stage = msg.stage;
        index = msg.index;
      }
    });
    worker.on("error", () => {
      result = undefined;
    });
    worker.on("exit", (code) => {
      clearTimeout(timer);
      if (expired) stage = "timeout";
      finish(code === 0 && !expired ? result : undefined);
    });
  }
  main().catch(() => finish());
}
