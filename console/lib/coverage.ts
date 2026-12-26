// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { readFile } from "node:fs/promises";

type ProjectRef = { id: string; generation: number; status: string };
export type Coverage =
  | { state: "unknown" }
  | {
      state: "verified" | "overdue" | "failed";
      started: number;
      checked: number;
      included: string[];
      restore?: { started: number; elapsedMs: number };
    };

// Only the private stack sets this path. No receipt, project inventory or storage details
// leave the server. Return IDs solely from the already authorized project list.
export async function coverage(
  origin: string,
  issuer: string | undefined,
  organization: string,
  team: string,
  projects: ProjectRef[],
): Promise<Coverage> {
  const unknown = { state: "unknown" } as const;
  const path = process.env.PGARBOR_COVERAGE;
  if (!path) return unknown;
  try {
    const report = JSON.parse(await readFile(path, "utf8"));
    const { object, started, verified, maxAgeHours, included } = report;
    if (
      report.origin !== origin ||
      !issuer ||
      report.issuer !== issuer ||
      typeof object !== "string" ||
      !/^pgarbor-[0-9a-f-]{36}\.dump\.age$/.test(object) ||
      !Number.isSafeInteger(started) ||
      !Number.isSafeInteger(verified) ||
      started <= 0 ||
      verified < started ||
      !Number.isInteger(maxAgeHours) ||
      maxAgeHours < 1 ||
      maxAgeHours > 168 ||
      !organization ||
      !Array.isArray(included) ||
      included.some(
        (row) => typeof row.organization !== "string" || !row.organization,
      )
    )
      return unknown;
    const check = JSON.parse(await readFile(path + "." + object, "utf8"));
    const { checked, ok } = check;
    const now = Date.now();
    if (
      !Number.isSafeInteger(checked) ||
      checked < verified ||
      checked > now ||
      typeof ok !== "boolean"
    )
      return unknown;
    const matches = projects
      .filter(
        (p) =>
          p.status === "ready" &&
          included.some(
            (row) =>
              row.organization === organization &&
              row.team === team &&
              row.id === p.id &&
              row.generation === p.generation,
          ),
      )
      .map((p) => p.id);
    let restore;
    if (ok && matches.length) {
      try {
        const proof = JSON.parse(
          await readFile(path + "." + object + ".restore", "utf8"),
        );
        if (
          proof.object === object &&
          Number.isSafeInteger(proof.started) &&
          proof.started >= verified &&
          Number.isSafeInteger(proof.elapsedMs) &&
          proof.elapsedMs > 0 &&
          proof.started + proof.elapsedMs <= now
        )
          restore = { started: proof.started, elapsedMs: proof.elapsedMs };
      } catch {
        // Missing or unreadable evidence must never hide the checksum result.
      }
    }
    return {
      state: !ok
        ? "failed"
        : now - started > maxAgeHours * 3600000
          ? "overdue"
          : "verified",
      started,
      checked,
      included: matches,
      ...(restore ? { restore } : {}),
    };
  } catch {
    return unknown;
  }
}
