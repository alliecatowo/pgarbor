// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createRemoteJWKSet, jwtVerify, type JWTVerifyGetKey } from "jose";
import type { Pool } from "pg";
import { githubId, ruleFor, type Policy } from "./fixture-policy.ts";
import { access, projectEnabled, organizationPaused } from "./projects.ts";

const issuer = "https://token.actions.githubusercontent.com";
const github = createRemoteJWKSet(new URL(issuer + "/.well-known/jwks"), {
  timeoutDuration: 4000,
});
const headers = { "Cache-Control": "private, no-store" };
const missing = () => new Response(null, { status: 404, headers });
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
      !githubId.test(p.run_id) ||
      typeof p.run_attempt !== "string" ||
      !githubId.test(p.run_attempt) ||
      typeof p.jti !== "string" ||
      !p.jti ||
      !p.iat ||
      !p.exp ||
      p.exp <= p.iat ||
      p.exp - p.iat > 600
    )
      return;
    return {
      actor:
        "github:" + rule.repository_id + ":" + p.run_id + ":" + p.run_attempt,
      issued: p.iat,
    };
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
  const identity = await authenticate(request, rule, origin, keys);
  if (!identity) return missing();
  const { actor, issued } = identity;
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
    // An owner pause invalidates unused CI identities across every team.
    if (
      (
        await db.query(
          "SELECT FROM (SELECT at FROM public.pga_owner_pauses WHERE organization=$1 ORDER BY revision DESC LIMIT 1) latest WHERE extract(epoch FROM at) >= $2::numeric",
          [rule.organization, issued],
        )
      ).rowCount
    )
      return missing();
    // Read after pga_locked_grant acquires the same team lock as a policy change.
    // A resume requires a fresh GitHub identity, even for previously unused runs.
    const {
      rows: [gate],
    } = await db.query(
      `SELECT action, extract(epoch FROM at) AS changed
         FROM public.pga_events WHERE team=$1 AND project=$2 AND fixture_revision IS NOT NULL
         ORDER BY fixture_revision DESC LIMIT 1`,
      [team, project],
    );
    if (
      gate &&
      (gate.action !== "fixture-resumed" || issued <= Number(gate.changed))
    )
      return missing();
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
