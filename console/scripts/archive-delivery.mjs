// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { writeFileSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";

const repo = "alliecatowo/pgarbor";
function gh(...args) {
  const result = spawnSync("gh", args, { encoding: "utf8", timeout: 30000 });
  if (result.status !== 0) throw Error("GitHub " + args[0] + " failed");
  return result.stdout.trim();
}

// Only called with a newly created synthetic project and one-time test identity.
export async function checkArchive(id, key, data, status) {
  const out = gh(
    "workflow",
    "run",
    "pgarbor-backup.yml",
    "--repo",
    repo,
    "--ref",
    "main",
    "-f",
    "connection=" + id,
  );
  const run = out.match(/runs\/(\d+)/)?.[1];
  if (!run) throw Error("GitHub did not return a run ID");
  console.log("Backup workflow", run);
  for (let i = 0; i < 60; i++) {
    await delay(5000);
    const result = JSON.parse(
      gh("run", "view", run, "--repo", repo, "--json", "status,conclusion"),
    );
    if (result.status === "completed") {
      assert.equal(result.conclusion, "success");
      break;
    }
    if (i === 59) throw Error("Workflow still running after five minutes");
  }
  const delivery = await status();
  assert.equal(delivery.run_id, run);
  const name = "pgarbor-backup-" + run + "-1";
  const root = "repos/" + repo + "/actions";
  const item = JSON.parse(
    gh("api", root + "/runs/" + run + "/artifacts"),
  ).artifacts.find((x) => x.name === name);
  assert.ok(
    item && (!item.workflow_run || item.workflow_run.id === Number(run)),
  );
  assert.equal(delivery.artifact, String(item.id));
  assert.equal(delivery.confirmed_run, run);
  assert.equal(delivery.confirmed_revision, delivery.revision);
  const dir = mkdtempSync(join(tmpdir(), "pgarbor-archive-"));
  try {
    gh("run", "download", run, "--repo", repo, "-n", name, "-D", dir);
    const bytes = readFileSync(join(dir, "project.pga.age"));
    const manifest = JSON.parse(
      readFileSync(join(dir, "manifest.json"), "utf8"),
    );
    assert.equal(manifest.version, 1);
    assert.equal(manifest.sha256, delivery.confirmed_digest);
    assert.equal(manifest.file, "project.pga.age");
    assert.equal(manifest.revision, String(delivery.revision));
    assert.equal(
      manifest.sha256,
      createHash("sha256").update(bytes).digest("hex"),
    );
    const plain = spawnSync("age", ["-d", "-i", key], {
      input: bytes,
      maxBuffer: 2097152,
    });
    assert.equal(plain.status, 0);
    assert.ok(plain.stdout.equals(data));
    console.log(
      "Artifact revision, digest, standalone decryption and exact bytes verified",
    );
    const checks = join(dir, "trusted-checks.json");
    writeFileSync(
      checks,
      JSON.stringify([
        { branch: "main", sql: "SELECT id=41 FROM cloud_test" },
        { branch: "review", sql: "SELECT id=42 FROM cloud_test" },
      ]),
      { flag: "wx", mode: 0o600 },
    );
    const verified = spawnSync(
      process.execPath,
      [
        fileURLToPath(new URL("./verify-backup.mjs", import.meta.url)),
        dir,
        key,
        "--revision",
        String(delivery.confirmed_revision),
        "--sha256",
        delivery.confirmed_digest,
        "--checks",
        checks,
      ],
      { encoding: "utf8", timeout: 70000 },
    );
    assert.equal(verified.status, 0);
    assert.equal(JSON.parse(verified.stdout).checks, 2);
    console.log(
      "Offline branch checks passed against the confirmed GitHub download",
    );
    assert.equal(manifest.connection, id);
    const fetched = spawnSync(
      "python3",
      [
        "-I",
        fileURLToPath(new URL("./github_backup.py", import.meta.url)),
        repo,
        id,
        key,
        "--run",
        run,
        "--revision",
        String(delivery.confirmed_revision),
        "--sha256",
        delivery.confirmed_digest,
        "--checks",
        checks,
      ],
      { encoding: "utf8", timeout: 170000 },
    );
    assert.equal(fetched.status, 0, fetched.stdout);
    assert.equal(JSON.parse(fetched.stdout).checks, 2);
    console.log(
      "Pinned GitHub run download and automated branch checks passed",
    );
    return { bytes, manifest };
  } finally {
    rmSync(dir, { recursive: true, force: true });
    gh("api", "--method", "DELETE", root + "/artifacts/" + item.id);
    console.log("Disposable backup artifact removed");
  }
}
