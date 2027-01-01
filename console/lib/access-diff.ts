// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export type Report = {
  version: 1;
  accountTag?: string;
  project: string;
  organization: string | null;
  requireTeamSso: boolean;
  captured: number;
  revision: number;
  pausedSince: number | null;
  protectedBranches: string[];
  grants: {
    group: string;
    principal: string;
    access: string;
    scope: string;
    expires: number | null;
    save: boolean;
    paused: boolean;
  }[];
};
type Grant = Report["grants"][number];

export async function accountTag(owner: string) {
  const bytes = new TextEncoder().encode("pgarbor-access-review-v1:" + owner);
  const hash = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(hash), (b) =>
    b.toString(16).padStart(2, "0"),
  ).join("");
}

const text = (s: unknown) =>
  typeof s === "string" &&
  s.length > 0 &&
  s.length <= 1024 &&
  !/[\u202a-\u202e\u2066-\u2069]/u.test(s);
const time = (n: number) =>
  Number.isSafeInteger(n) && n > 0 && n <= 253402300799;
function validGrant(g: Grant) {
  return (
    g &&
    ["Apps", "People", "Automation"].includes(g.group) &&
    text(g.principal) &&
    text(g.access) &&
    text(g.scope) &&
    typeof g.save === "boolean" &&
    typeof g.paused === "boolean" &&
    (g.expires === null || time(g.expires))
  );
}
export function readBaseline(raw: string, current: Report): Report {
  const old = JSON.parse(raw) as Report;
  if (
    old?.version !== 1 ||
    !text(old.project) ||
    old.project !== current.project ||
    (old.accountTag !== undefined && old.accountTag !== current.accountTag) ||
    !time(old.captured) ||
    old.captured > current.captured ||
    !Number.isSafeInteger(old.revision) ||
    old.revision < 1 ||
    old.revision > current.revision ||
    (old.organization !== null && !text(old.organization)) ||
    typeof old.requireTeamSso !== "boolean" ||
    (old.pausedSince !== null && !time(old.pausedSince)) ||
    !Array.isArray(old.protectedBranches) ||
    old.protectedBranches.length > 512 ||
    !old.protectedBranches.every(text) ||
    !Array.isArray(old.grants) ||
    old.grants.length > 512 ||
    !old.grants.every(validGrant)
  )
    throw Error("Invalid baseline");
  return old;
}

// Compare complete exported rows. Names and short token labels are not unique IDs.
function difference(from: Grant[], other: Grant[]) {
  const key = (g: Grant) =>
    JSON.stringify([
      g.group,
      g.principal,
      g.access,
      g.scope,
      g.expires,
      g.save,
      g.paused,
    ]);
  const remaining = new Map<string, number>();
  for (const row of other) {
    const id = key(row);
    remaining.set(id, (remaining.get(id) ?? 0) + 1);
  }
  return from.filter((row) => {
    const id = key(row);
    const count = remaining.get(id) ?? 0;
    if (!count) return true;
    remaining.set(id, count - 1);
    return false;
  });
}

export function changes(old: Report, current: Report) {
  const policies: string[] = [];
  if (old.organization !== current.organization)
    policies.push(
      "Organization · " +
        (old.organization ?? "none") +
        " → " +
        (current.organization ?? "none"),
    );
  if (old.requireTeamSso !== current.requireTeamSso)
    policies.push(
      current.requireTeamSso
        ? "Team SSO now required"
        : "Team SSO no longer required",
    );
  if (old.pausedSince !== current.pausedSince)
    policies.push(
      current.pausedSince
        ? old.pausedSince
          ? "Integration pause start changed"
          : "Integrations paused"
        : "Integrations resumed",
    );
  for (const name of current.protectedBranches)
    if (!old.protectedBranches.includes(name))
      policies.push("Protection added · " + name);
  for (const name of old.protectedBranches)
    if (!current.protectedBranches.includes(name))
      policies.push("Protection removed · " + name);
  return {
    policies,
    added: difference(current.grants, old.grants),
    removed: difference(old.grants, current.grants),
  };
}
