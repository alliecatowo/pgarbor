// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import {
  mkdtempSync,
  writeFileSync,
  rmSync,
  readdirSync,
  readFileSync,
} from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { fileURLToPath } from "node:url";
import { spawnSync } from "node:child_process";
import { generateIdentity } from "age-encryption";

export async function verifyBackupCheck(encrypted, key) {
  const dir = mkdtempSync(join(tmpdir(), "pgarbor-restore-"));
  const path = (name) => join(dir, name);
  const save = (name, value) =>
    writeFileSync(path(name), value, { mode: 0o600 });
  try {
    const digest = createHash("sha256").update(encrypted).digest("hex");
    const manifest = (received = Date.now()) =>
      save(
        "manifest.json",
        JSON.stringify({
          version: 1,
          file: "project.pga.age",
          revision: "52",
          sha256: digest,
          received: new Date(received).toISOString(),
        }),
      );
    const cli = (ok, ...args) => {
      const run = spawnSync(
        process.execPath,
        [
          fileURLToPath(new URL("./verify-backup.mjs", import.meta.url)),
          dir,
          path("identity"),
          ...args,
        ],
        { encoding: "utf8", timeout: 70000 },
      );
      assert.equal(run.status, ok ? 0 : 1);
      assert.equal(run.stderr.length, 0);
      assert(
        !run.stdout.includes(key) &&
          !run.stdout.includes("recovery_test") &&
          !run.stdout.includes(dir) &&
          !run.stdout.includes(digest),
      );
      return args.includes("--prometheus")
        ? run.stdout
        : JSON.parse(run.stdout);
    };
    save("project.pga.age", encrypted);
    save("identity", key);
    manifest();
    const good = [
      { branch: "main", sql: "SELECT id=41 FROM recovery_test" },
      { branch: "review", sql: "SELECT id=42 FROM recovery_test" },
    ];
    const tests = ["--checks", path("trusted.json")];
    save("trusted.json", JSON.stringify(good));
    const remote = spawnSync(
      "python3",
      [
        "-I",
        fileURLToPath(new URL("./github_backup_test.py", import.meta.url)),
        dir,
      ],
      { encoding: "utf8", timeout: 100000 },
    );
    assert.equal(remote.status, 0, remote.stderr);
    console.log(
      "Scheduled backup selection, artifact identity, ZIP validation and offline handoff passed",
    );
    const result = cli(true, ...tests, "--sha256", digest, "--revision", "52");
    assert.equal(result.branches, 2);
    assert.equal(result.checks, 2);
    assert.match(
      cli(true, "--prometheus", ...tests),
      /pgarbor_backup_verify_checks 2\n/,
    );
    assert.equal(cli(false, "--revision", "53").stage, "manifest");
    assert.equal(cli(false, "--sha256", "0".repeat(64)).stage, "checksum");
    for (const sql of [
      "SELECT false",
      "SELECT 't'::text",
      "SELECT NULL::boolean",
      "SELECT true, true",
      "SELECT true; SELECT true",
      "SELECT true WHERE false",
      "SELECT true UNION ALL SELECT true",
      "SELECT invalid FROM recovery_test",
    ]) {
      save(
        "trusted.json",
        JSON.stringify([good[0], { branch: "review", sql }]),
      );
      const failed = cli(false, ...tests);
      assert.equal(failed.index, 2);
      assert.equal(failed.stage, "assertion");
    }
    save(
      "trusted.json",
      JSON.stringify([{ branch: "absent", sql: "SELECT true" }]),
    );
    assert.equal(cli(false, ...tests).stage, "assertion");
    save(
      "trusted.json",
      JSON.stringify([
        { branch: "main", sql: "UPDATE recovery_test SET id=0 RETURNING true" },
        good[0],
      ]),
    );
    assert.equal(cli(true, ...tests).checks, 2);
    save("trusted.json", "[]");
    assert.equal(cli(false, ...tests).stage, "checks-file");
    manifest(Date.now() - 37 * 3600000);
    assert.equal(cli(false).stage, "freshness");
    assert.equal(cli(true, "--max-age-hours", "48").ok, true);
    manifest(Date.now() + 3600000);
    assert.equal(cli(false).stage, "freshness");
    manifest();
    save("identity", await generateIdentity());
    assert.equal(cli(false).stage, "decrypt");
    assert.match(
      cli(false, "--prometheus"),
      /^pgarbor_backup_verify_success 0\n/,
    );
    assert.deepEqual(readFileSync(path("project.pga.age")), encrypted);
    save("project.pga.age", encrypted.subarray(1));
    assert.equal(cli(false).stage, "checksum");
    assert.equal(readdirSync(dir).length, 4);
    console.log(
      "Offline artifact age, digest, revision, key, branch assertions, isolation and redacted metrics passed",
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
