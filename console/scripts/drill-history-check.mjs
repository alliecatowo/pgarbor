// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  chmodSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { startDrill, steps, summarize } from "./drill-history.mjs";

const dir = mkdtempSync(join(tmpdir(), "pga-history-"));
const month = "2020-02";
const start = Date.parse("2020-02-29T23:59:59.999Z");
const boundary = {
  origin: "private-origin",
  issuer: "private-issuer",
  recipient: "private-recipient",
  archive: "private-bucket",
};
const proof = {
  digest: "a".repeat(64),
  elapsedMs: 1800000,
  snapshotAgeMs: 300000,
  projects: 2,
  bytes: 512,
};
const run = () =>
  spawnSync(process.execPath, ["scripts/drill-history.mjs", dir, month], {
    encoding: "utf8",
  });
try {
  chmodSync(dir, 0o755);
  assert.throws(() => startDrill(dir, start));
  assert.throws(() => summarize(dir, month));
  chmodSync(dir, 0o700);
  assert.equal(run().status, 2);
  assert.equal(summarize(dir, month).restore.p95Ms, null);
  for (const bad of ["2020-2", "2020-00", "2020-13", "9999-01"])
    assert.throws(() => summarize(dir, bad));
  startDrill(dir, start + 1)(null, null, steps.setup);
  const path = join(
    dir,
    readdirSync(dir).find((n) => n.endsWith(".start")),
  );
  const complete = startDrill(dir, start);
  complete(proof, boundary);
  assert.throws(() => complete(proof, boundary), { code: "EEXIST" });
  assert.equal(run().status, 0);
  assert.equal(summarize(dir, month).attempts, 1);
  assert.equal(summarize(dir, "2020-03").failuresByStep.setup, 1);
  assert.throws(() => summarize(dir, month, start + 100));
  for (let i = 1; i <= 18; i++)
    startDrill(dir, start - i)(
      { ...proof, elapsedMs: i, snapshotAgeMs: i },
      boundary,
    );
  startDrill(dir, start - 20)(
    {
      ...proof,
      digest: "b".repeat(64),
      elapsedMs: 1800001,
      snapshotAgeMs: 300001,
    },
    boundary,
  );
  const slow = run();
  assert.equal(slow.status, 2);
  const report = JSON.parse(slow.stdout);
  assert.equal(report.periodEnded, true);
  assert.equal(report.distinctArchives, 2);
  assert.equal(report.succeeded, 20);
  assert.deepEqual(report.restore, {
    targetMs: 1800000,
    p95Ms: 1800000,
    worstMs: 1800001,
    overTarget: 1,
  });
  assert.deepEqual(report.snapshotAge, {
    targetMs: 300000,
    p95Ms: 300000,
    worstMs: 300001,
    overTarget: 1,
  });
  assert.ok(!slow.stdout.includes(proof.digest));
  startDrill(dir, start - 21)(null, null, steps.restore);
  startDrill(dir, start - 22);
  const incomplete = summarize(dir, month);
  assert.equal(incomplete.attempts, 22);
  assert.equal(incomplete.unfinished, 1);
  assert.equal(incomplete.failed, 1);
  assert.equal(incomplete.failuresByStep.restore, 1);
  assert.deepEqual(incomplete.restore, report.restore);
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    assert.equal(statSync(path).mode & 0o777, 0o600);
    assert.ok(!readFileSync(path, "utf8").includes("private-"));
  }
  chmodSync(path, 0o644);
  assert.throws(() => summarize(dir, month));
  chmodSync(path, 0o600);
  startDrill(dir, start - 23)(proof, { ...boundary, issuer: "rotated" });
  const mixed = run();
  assert.equal(mixed.status, 1);
  assert.equal(mixed.stdout, "");
  assert.ok(!mixed.stderr.includes(dir));
  unlinkSync(path);
  assert.throws(() => summarize(dir, "2020-03"));
  writeFileSync(path, "invalid", { mode: 0o600 });
  assert.throws(() => summarize(dir, "2020-03"));
  console.log(
    "Recovery history, UTC cutoff, interrupted checks, private records and exact target boundaries passed",
  );
} finally {
  rmSync(dir, { recursive: true, force: true });
}
