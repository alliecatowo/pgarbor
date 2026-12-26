// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import {
  chmodSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { previousBackup, recordRestore } from "./restore-record.mjs";

const home = mkdtempSync(join(tmpdir(), "pga-rotation-"));
const file = (name) => join(home, name);
const read = (name) => JSON.parse(readFileSync(file(name)));
const publish = (path, data) =>
  writeFileSync(path, JSON.stringify(data) + "\n", { mode: 0o600 });
const privatePath = (path) => {
  const info = lstatSync(path);
  assert.ok(info.isFile() && !(info.mode & 0o077));
};
const scope = {
  origin: "https://stack.example",
  issuer: "https://id.example",
  archive: "local",
  recipient: "first",
};
const latest = file("latest-backup.json");
const report = file("report.json");
const iso = (n) => new Date(Date.UTC(2020, 0, 1) + n).toISOString();
function backup(time) {
  const receipt = {
    ...scope,
    started: iso(time - 100),
    verified: iso(time),
    object: "pgarbor-" + randomUUID() + ".dump.age",
    digest: "a".repeat(64),
    images: { count: 1, bytes: 80 },
  };
  receipt.previous = previousBackup(latest, privatePath, receipt);
  publish(file(receipt.object + ".json"), receipt);
  publish(latest, receipt);
  return receipt;
}
function record(receipt, time, elapsedMs = 10, override = {}) {
  publish(report, {
    object: receipt.object,
    digest: receipt.digest,
    started: iso(time),
    snapshotAgeMs: Date.parse(iso(time)) - Date.parse(receipt.started),
    projects: 1,
    bytes: 80,
    elapsedMs,
    ...override,
  });
  return recordRestore({ file, privatePath, publish, scope, report });
}

try {
  const a = backup(1000),
    b = backup(2000),
    c = backup(3000);
  assert.equal(a.previous, undefined);
  assert.equal(c.previous.object, b.object);
  assert.throws(() => record(a, 2000));
  assert.throws(() => record(b, 1999));
  assert.throws(() =>
    record(a, 1000, 1, { kind: "pgarbor-archive-canary-v1" }),
  );
  assert.throws(() => record(a, 1000, 1, { delivery: {} }));
  assert.throws(() => record(a, 1000, 1, { digest: "b".repeat(64) }));
  const middle = file(b.object + ".json");
  publish(middle, { ...b, images: { count: 1, bytes: 81 } });
  assert.throws(() => record(a, 1000));
  publish(middle, b);
  chmodSync(middle, 0o644);
  assert.throws(() => record(a, 1000));
  chmodSync(middle, 0o600);
  const lock = file("record-restore.lock");
  mkdirSync(lock);
  assert.throws(() => record(c, 3000), { code: "EEXIST" });
  rmSync(lock, { recursive: true });
  const tested = "last-tested-backup.json";
  assert.throws(() => read(tested), { code: "ENOENT" });
  assert.equal(record(a, 1000), true);
  assert.equal(read(tested).object, a.object);
  assert.equal(record(c, 3000), true);
  assert.equal(record(b, 2000), true);
  assert.equal(read(tested).object, c.object);
  // The oldest archive had the longest restore and actually finished last.
  assert.equal(record(a, 1999, 2000), true);
  assert.equal(read(tested).object, a.object);
  assert.equal(record(a, 1000), false);
  assert.equal(read("coverage.json." + a.object + ".restore").elapsedMs, 2000);
  assert.equal(read("latest-backup.json").object, c.object);
  assert.throws(() => record(b, 2000, 10, { snapshotAgeMs: 0 }));
  scope.recipient = "rotated";
  assert.throws(() => record(c, 3000));
  const d = backup(4000);
  assert.equal(d.previous, undefined);
  assert.throws(() => record(a, 1200));
  assert.equal(record(d, 4000), true);
  assert.equal(read(tested).object, d.object);
  console.log(
    "Private receipt chain, cutoff, scope change, out-of-order reports and writer exclusion passed",
  );
} finally {
  rmSync(home, { recursive: true, force: true });
}
