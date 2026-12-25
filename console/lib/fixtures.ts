// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createRemoteJWKSet, jwtVerify, type JWTVerifyGetKey } from "jose";
import type { Pool } from "pg";
import { access, projectEnabled, organizationPaused } from "./projects.ts";

const issuer = "https://token.actions.githubusercontent.com";
const github = createRemoteJWKSet(new URL(issuer + "/.well-known/jwks"), {
  timeoutDuration: 4000,
});
const headers = { "Cache-Control": "private, no-store" };
const missing = () => new Response(null, { status: 404, headers });
const number = /^[1-9][0-9]{0,19}$/;
type Policy = {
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
function ruleFor(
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
    !number.test(r.repository_id) ||
    !number.test(r.repository_owner_id) ||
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

async function authenticate(
  request: Request,
  rule: Policy,
  origin: string,
  keys: JWTVerifyGetKey,
) {
  const auth = request.headers.get("authorization");
  if (!auth || auth.length > 16384 || !auth.startsWith("Bearer ")) return;
  const audience =
    origin + "/api/teams/" + rule.team + "/fixtures/" + rule.project;
  try {
    const { payload: p } = await jwtVerify(auth.slice(7), keys, {
      algorithms: ["RS256"],
      issuer,
      audience,
      maxTokenAge: 600,
      requiredClaims: ["iat", "nbf", "exp", "jti", "sub"],
    });
    const expected = {
      repository: rule.repository,
      repository_id: rule.repository_id,
      repository_owner_id: rule.repository_owner_id,
      environment: rule.environment,
      sub: rule.sub,
      event_name: rule.event,
      ref: "refs/heads/main",
      workflow_ref:
        rule.repository +
        "/.github/workflows/" +
        rule.workflow +
        "@refs/heads/main",
      aud: audience,
    };
    if (
      !Object.entries(expected).every(([key, value]) => p[key] === value) ||
      (p.job_workflow_ref !== undefined &&
        p.job_workflow_ref !== expected.workflow_ref) ||
      typeof p.run_id !== "string" ||
      !number.test(p.run_id) ||
      typeof p.run_attempt !== "string" ||
      !number.test(p.run_attempt) ||
      typeof p.jti !== "string" ||
      !p.jti ||
      !p.iat ||
      !p.exp ||
      p.exp <= p.iat ||
      p.exp - p.iat > 600
    )
      return;
    return (
      "github:" + rule.repository_id + ":" + p.run_id + ":" + p.run_attempt
    );
  } catch {
    return;
  }
}

// The route always uses the fixed GitHub key set. Local tests inject a fixture signer.
export async function fixture(
  pool: Pool,
  team: string,
  project: string,
  request: Request,
  origin: string,
  keys: JWTVerifyGetKey = github,
  settings: Record<string, string | undefined> = process.env,
) {
  const rule = ruleFor(team, project, settings);
  if (!rule || request.method !== "POST" || !origin.startsWith("https://"))
    return missing();
  if (!(await projectEnabled(pool, team, rule.organization, settings)))
    return missing();
  const actor = await authenticate(request, rule, origin, keys);
  if (!actor) return missing();
  const db = await pool.connect();
  let committed = false;
  try {
    await db.query("BEGIN ISOLATION LEVEL READ COMMITTED");
    const source = await db.query(
      "SELECT creator FROM pga_projects WHERE team=$1 AND id=$2 AND template IN ('blank','orchard') AND status='ready' FOR SHARE",
      [team, project],
    );
    if (!source.rowCount) return missing();
    // Serialize delivery with team membership changes and other requests for this team.
    const grant = await access(
      db,
      team,
      { organizationId: rule.organization, userId: source.rows[0].creator },
      true,
    );
    if (!grant || !["owner", "admin"].includes(grant.role)) return missing();
    if (await organizationPaused(db, rule.organization)) return missing();
    const recorded = await db.query(
      `INSERT INTO pga_events(team,project,actor,action)
       SELECT $1,$2,$3,'export' WHERE NOT EXISTS (
         SELECT FROM pga_events WHERE team=$1 AND project=$2 AND actor=$3 AND action='export'
       )`,
      [team, project, actor],
    );
    if (!recorded.rowCount) return new Response(null, { status: 409, headers });
    const result = await db.query(
      "SELECT image FROM pga_projects WHERE team=$1 AND id=$2",
      [team, project],
    );
    await db.query("COMMIT");
    committed = true;
    return new Response(result.rows[0].image, {
      headers: {
        ...headers,
        "Content-Type": "application/octet-stream",
        "Content-Disposition": 'attachment; filename="fixture.pga"',
      },
    });
  } finally {
    try {
      if (!committed) await db.query("ROLLBACK");
    } finally {
      db.release();
    }
  }
}
