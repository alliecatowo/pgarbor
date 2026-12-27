// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { lstatSync, readFileSync } from "node:fs";
import { join } from "node:path";

function check(value) {
  if (!value) throw Error();
}

// Only return aggregate numbers. This check never contacts the archive.
export function health(home, now = Date.now()) {
  const result = {
    observed_seconds: Math.floor(now / 1000),
    backup_ok: 0,
    backup_deadline_seconds: 0,
    checked_seconds: 0,
    restore_deadline_seconds: 0,
    restored_seconds: 0,
  };
  const privatePath = (path, dir = false) => {
    const info = lstatSync(path);
    check(
      info.uid === process.getuid() &&
        !(info.mode & 0o077) &&
        (dir ? info.isDirectory() : info.isFile()),
    );
  };
  const read = (name) => {
    const path = join(home, name);
    privatePath(path);
    return JSON.parse(readFileSync(path, "utf8"));
  };
  try {
    privatePath(home, true);
    const { BETTER_AUTH_URL: origin, PGARBOR_OIDC_ISSUER: issuer } =
      read("identity.json");
    const {
      archive,
      recipient,
      maxAgeHours,
      maxRestoreAgeHours = 168,
    } = read("archive.json");
    check(
      [origin, issuer, archive, recipient].every(
        (v) => typeof v === "string" && v.length,
      ),
    );
    check(
      Number.isInteger(maxAgeHours) && maxAgeHours >= 1 && maxAgeHours <= 168,
    );
    check(
      Number.isInteger(maxRestoreAgeHours) &&
        maxRestoreAgeHours >= 1 &&
        maxRestoreAgeHours <= 2160,
    );
    const receipt = (r) => {
      check(
        r.origin === origin &&
          r.issuer === issuer &&
          r.archive === archive &&
          r.recipient === recipient,
      );
      check(
        typeof r.object === "string" &&
          /^pgarbor-[0-9a-f-]{36}\.dump\.age$/.test(r.object),
      );
      const started = Date.parse(r.started),
        verified = Date.parse(r.verified);
      check(started > 0 && started <= verified && verified <= now);
      return { started, verified, object: r.object };
    };
    try {
      // New backups don't reset the cadence of successful recovery drills.
      const { object, verified } = receipt(read("last-tested-backup.json"));
      const proof = read("coverage.json." + object + ".restore");
      check(
        proof.object === object &&
          Number.isSafeInteger(proof.started) &&
          proof.started >= verified,
      );
      check(Number.isSafeInteger(proof.elapsedMs) && proof.elapsedMs > 0);
      const finished = proof.started + proof.elapsedMs;
      check(finished <= now);
      result.restored_seconds = Math.floor(finished / 1000);
      result.restore_deadline_seconds =
        result.restored_seconds + maxRestoreAgeHours * 3600;
    } catch {
      // Missing drill evidence does not invalidate a successful read-back.
    }
    const { object, started, verified } = receipt(read("latest-backup.json"));
    const report = read("coverage.json");
    check(
      report.object === object &&
        report.origin === origin &&
        report.issuer === issuer &&
        report.started === started &&
        report.verified === verified,
    );
    check(
      Number.isInteger(report.maxAgeHours) &&
        report.maxAgeHours >= 1 &&
        report.maxAgeHours <= 168,
    );
    const { checked, ok } = read("coverage.json." + object);
    check(
      Number.isSafeInteger(checked) && checked >= verified && checked <= now,
    );
    result.checked_seconds = Math.floor(checked / 1000);
    result.backup_deadline_seconds =
      Math.floor(started / 1000) +
      Math.min(report.maxAgeHours, maxAgeHours) * 3600;
    result.backup_ok = ok === true ? 1 : 0;
  } catch {
    // A stale, unreadable or mismatched receipt cannot grant a green check.
  }
  return result;
}

export function healthy(m) {
  return (
    m.backup_ok === 1 &&
    m.backup_deadline_seconds > m.observed_seconds &&
    m.restore_deadline_seconds > m.observed_seconds
  );
}

export function render(m) {
  return Object.entries(m)
    .map(([key, value]) => "pgarbor_recovery_" + key + " " + value + "\n")
    .join("");
}
