// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, rmdirSync } from "node:fs";
import { isAbsolute } from "node:path";

function validObject(value) {
  return (
    typeof value === "string" &&
    /^pgarbor-[0-9a-f-]{36}\.dump\.age$/.test(value)
  );
}

function bound(receipt, scope) {
  return (
    validObject(receipt.object) &&
    receipt.origin === scope.origin &&
    receipt.issuer === scope.issuer &&
    receipt.archive === scope.archive &&
    receipt.recipient === scope.recipient &&
    Date.parse(receipt.started) > 0 &&
    Date.parse(receipt.verified) >= Date.parse(receipt.started)
  );
}

function fingerprint(raw) {
  return createHash("sha256").update(raw).digest("hex");
}

// Called under the backup writer lock. Missing or invalid history starts a new
// chain without preventing a fresh backup. Receipts never embed their ancestors.
export function previousBackup(latest, privatePath, receipt) {
  try {
    privatePath(latest);
    const raw = readFileSync(latest);
    const previous = JSON.parse(raw);
    if (
      bound(previous, receipt) &&
      previous.object !== receipt.object &&
      Date.parse(previous.verified) < Date.parse(receipt.verified)
    )
      return { object: previous.object, sha256: fingerprint(raw) };
  } catch {
    // First backup or unavailable history.
  }
}

// The snapshot current at drill start is the only eligible one. Walk back
// through strictly decreasing verification times, never through a report path.
function atStart(read, scope, started, now) {
  let receipt = JSON.parse(read("latest-backup.json"));
  if (!bound(receipt, scope) || Date.parse(receipt.verified) > now)
    throw Error();
  while (Date.parse(receipt.verified) > started) {
    const link = receipt.previous;
    if (!validObject(link?.object)) throw Error();
    const raw = read(link.object + ".json");
    if (fingerprint(raw) !== link.sha256) throw Error();
    const prior = JSON.parse(raw);
    if (
      !bound(prior, scope) ||
      prior.object !== link.object ||
      Date.parse(prior.verified) >= Date.parse(receipt.verified)
    )
      throw Error();
    receipt = prior;
  }
  return receipt;
}

function completed(read, receipt, now) {
  try {
    const proof = JSON.parse(
      read("coverage.json." + receipt.object + ".restore"),
    );
    if (
      proof.object === receipt.object &&
      Number.isSafeInteger(proof.started) &&
      proof.started >= Date.parse(receipt.verified) &&
      Number.isSafeInteger(proof.elapsedMs) &&
      proof.elapsedMs > 0 &&
      proof.started + proof.elapsedMs <= now
    )
      return proof.started + proof.elapsedMs;
  } catch {
    // A verified report can repair missing or damaged evidence.
  }
  return 0;
}

export function recordRestore({ file, privatePath, publish, scope, report }) {
  if (!isAbsolute(report)) throw Error();
  privatePath(report);
  const evidence = JSON.parse(readFileSync(report, "utf8"));
  const { object, elapsedMs, snapshotAgeMs, projects, bytes, digest } =
    evidence;
  const started = Date.parse(evidence.started);
  const now = Date.now();
  if (
    !validObject(object) ||
    typeof digest !== "string" ||
    !/^[0-9a-f]{64}$/.test(digest) ||
    typeof evidence.started !== "string" ||
    !Number.isSafeInteger(started) ||
    ![projects, bytes, elapsedMs].every(
      (v) => Number.isSafeInteger(v) && v > 0,
    ) ||
    !Number.isSafeInteger(snapshotAgeMs) ||
    snapshotAgeMs < 0 ||
    started + elapsedMs > now ||
    Object.hasOwn(evidence, "kind") ||
    Object.hasOwn(evidence, "delivery")
  )
    throw Error();
  const read = (name) => {
    const path = file(name);
    privatePath(path);
    return readFileSync(path);
  };
  const receipt = atStart(read, scope, started, now);
  if (
    receipt.object !== object ||
    receipt.digest !== digest ||
    receipt.images?.count !== projects ||
    receipt.images.bytes !== bytes ||
    (receipt.images.version === undefined
      ? evidence.inventorySha256 !== undefined
      : receipt.images.version !== 2 ||
        typeof receipt.images.sha256 !== "string" ||
        !/^[a-f0-9]{64}$/.test(receipt.images.sha256) ||
        evidence.inventorySha256 !== receipt.images.sha256) ||
    started - Date.parse(receipt.started) !== snapshotAgeMs
  )
    throw Error();

  // Recorders can run with PostgreSQL down. Serialize the two local updates
  // and never move either completion time backwards on delayed delivery.
  const lock = file("record-restore.lock");
  mkdirSync(lock, { mode: 0o700 });
  try {
    const finish = started + elapsedMs;
    const tested = "last-tested-backup.json";
    let last;
    try {
      last = JSON.parse(read(tested));
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
    }
    const observed = Date.now();
    const previous =
      last && bound(last, scope) ? completed(read, last, observed) : 0;
    if (finish < completed(read, receipt, observed)) return false;
    publish(file("coverage.json." + object + ".restore"), {
      object,
      started,
      elapsedMs,
    });
    if (finish > previous) publish(file(tested), receipt);
    return true;
  } finally {
    rmdirSync(lock);
  }
}
