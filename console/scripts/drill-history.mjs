// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash, randomUUID } from "node:crypto";
import { lstatSync, readFileSync, readdirSync, writeFileSync } from "node:fs";
import { isAbsolute, join } from "node:path";
import { pathToFileURL } from "node:url";

export const steps = {
  setup: "check the trusted receipt and recovery settings",
  init: "initialize isolated cluster",
  startup: "start isolated cluster",
  restore: "download, decrypt and verify project files",
  inventory: "compare project inventory with snapshot",
  shutdown: "stop isolated cluster",
};

const durationTarget = 30 * 60000;
const ageTarget = 5 * 60000;

function requireValid(ok) {
  if (!ok) throw Error("Invalid recovery history");
}

function privatePath(path, directory) {
  requireValid(isAbsolute(path));
  const info = lstatSync(path);
  requireValid(
    (directory ? info.isDirectory() : info.isFile()) &&
      info.uid === process.getuid() &&
      !(info.mode & 0o077),
  );
}

function append(path, value) {
  writeFileSync(path, JSON.stringify(value) + "\n", {
    mode: 0o600,
    flag: "wx",
    flush: true,
  });
}

// Separate start and outcome files keep interrupted checks visible, even if
// decryption, cluster startup or the final history write never completes.
export function startDrill(directory, started) {
  privatePath(directory, true);
  const id = randomUUID();
  const prefix = join(directory, id);
  append(prefix + ".start", { version: 1, id, started });
  return (proof, receipt, stage) => {
    const result = { version: 1, id, started, ok: !!proof };
    if (proof) {
      const boundary = [
        receipt.origin,
        receipt.issuer,
        receipt.archive,
        receipt.recipient,
      ];
      requireValid(boundary.every((s) => typeof s === "string" && s.length));
      Object.assign(result, {
        scope: createHash("sha256")
          .update(JSON.stringify(boundary))
          .digest("hex"),
        digest: proof.digest,
        elapsedMs: proof.elapsedMs,
        snapshotAgeMs: proof.snapshotAgeMs,
        projects: proof.projects,
        bytes: proof.bytes,
      });
    } else {
      result.step =
        Object.keys(steps).find((key) => steps[key] === stage) ?? "other";
    }
    append(prefix + ".result", result);
  };
}

function read(directory, id, suffix) {
  const path = join(directory, id + suffix);
  privatePath(path, false);
  const data = JSON.parse(readFileSync(path, "utf8"));
  requireValid(data.version === 1 && data.id === id);
  return data;
}

function distribution(values, targetMs) {
  values.sort((a, b) => a - b);
  return {
    targetMs,
    p95Ms: values[Math.ceil(values.length * 0.95) - 1] ?? null,
    worstMs: values.at(-1) ?? null,
    overTarget: values.filter((v) => v > targetMs).length,
  };
}

export function summarize(directory, month, now = Date.now()) {
  privatePath(directory, true);
  const current = new Date(now).toISOString().slice(0, 7);
  requireValid(
    typeof month === "string" &&
      /^[1-9]\d{3}-(0[1-9]|1[0-2])$/.test(month) &&
      month <= current,
  );
  const files = new Set(readdirSync(directory));
  const scopes = new Set(),
    archives = new Set();
  const durations = [],
    ages = [];
  const failuresByStep = Object.fromEntries(
    [...Object.keys(steps), "other"].map((key) => [key, 0]),
  );
  let failed = 0,
    unfinished = 0;
  let largestBytes = 0,
    mostProjects = 0;
  for (const filename of files) {
    const match =
      /^([a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12})\.(start|result)$/.exec(
        filename,
      );
    requireValid(match);
    const id = match[1];
    if (match[2] === "result") {
      requireValid(files.has(id + ".start"));
      continue;
    }
    const { started } = read(directory, id, ".start");
    requireValid(
      Number.isSafeInteger(started) && started > 0 && started <= now,
    );
    if (new Date(started).toISOString().slice(0, 7) !== month) continue;
    if (!files.has(id + ".result")) {
      unfinished++;
      continue;
    }
    const r = read(directory, id, ".result");
    requireValid(r.started === started && typeof r.ok === "boolean");
    if (!r.ok) {
      requireValid(
        typeof r.step === "string" && Object.hasOwn(failuresByStep, r.step),
      );
      failuresByStep[r.step]++;
      failed++;
      continue;
    }
    requireValid(
      [r.digest, r.scope].every(
        (s) => typeof s === "string" && /^[0-9a-f]{64}$/.test(s),
      ) &&
        [r.elapsedMs, r.projects, r.bytes].every(
          (v) => Number.isSafeInteger(v) && v > 0,
        ) &&
        Number.isSafeInteger(r.snapshotAgeMs) &&
        r.snapshotAgeMs >= 0 &&
        r.snapshotAgeMs < started &&
        started + r.elapsedMs <= now,
    );
    scopes.add(r.scope);
    archives.add(r.digest);
    durations.push(r.elapsedMs);
    ages.push(r.snapshotAgeMs);
    largestBytes = Math.max(largestBytes, r.bytes);
    mostProjects = Math.max(mostProjects, r.projects);
  }
  requireValid(scopes.size <= 1);
  return {
    month,
    periodEnded: month < current,
    attempts: durations.length + failed + unfinished,
    succeeded: durations.length,
    failed,
    failuresByStep,
    unfinished,
    distinctArchives: archives.size,
    largestBytes,
    mostProjects,
    restore: distribution(durations, durationTarget),
    snapshotAge: distribution(ages, ageTarget),
  };
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  try {
    requireValid(process.argv.length === 4);
    const report = summarize(process.argv[2], process.argv[3]);
    console.log(JSON.stringify(report, null, 2));
    if (
      !report.succeeded ||
      report.failed ||
      report.unfinished ||
      report.restore.overTarget ||
      report.snapshotAge.overTarget
    )
      process.exitCode = 2;
  } catch {
    console.error(
      "Check the private drill directory, evidence, recovery scope and UTC YYYY-MM.",
    );
    process.exitCode = 1;
  }
}
