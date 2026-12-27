// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const githubId = /^[1-9][0-9]{0,19}$/;
export type Policy = {
  organization: string;
  team: string;
  project: string;
  repository: string;
  repository_id: string;
  repository_owner_id: string;
  workflow: string;
  environment: string;
  event: "workflow_dispatch" | "workflow_run";
  sub: string;
};
export function ruleFor(
  team: string,
  project: string,
  settings: Record<string, string | undefined> = process.env,
): Policy | undefined {
  let rules;
  try {
    rules = JSON.parse(settings.PGARBOR_CI_FIXTURES || "[]");
  } catch {
    return;
  }
  if (!Array.isArray(rules)) return;
  const found = rules.filter((r) => r?.team === team && r.project === project);
  if (found.length !== 1) return;
  const r = found[0];
  if (
    !Object.values(r).every((v) => typeof v === "string") ||
    ![r.organization, team].every(
      (v) => v && /^[A-Za-z0-9_-]{1,128}$/.test(v),
    ) ||
    !/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(project) ||
    !githubId.test(r.repository_id) ||
    !githubId.test(r.repository_owner_id) ||
    !/^[a-zA-Z0-9-]+\/[a-zA-Z0-9_.-]+$/.test(r.repository) ||
    !/^[a-zA-Z0-9_-]+\.ya?ml$/.test(r.workflow) ||
    !r.environment ||
    !/^[a-zA-Z0-9_-]+$/.test(r.environment) ||
    !["workflow_dispatch", "workflow_run"].includes(r.event) ||
    !r.sub ||
    !/^\S{1,512}$/.test(r.sub)
  )
    return;
  return r;
}
