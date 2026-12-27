import type { Pool, PoolClient } from "pg";
import { ruleFor } from "./fixture-policy.ts";
import { randomUUID } from "node:crypto";

type Actor = { userId: string; organizationId: string };
type Access = { role: string };
type Store = Pool | PoolClient;
const uuid = /^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i;
const headers = { "Cache-Control": "private, no-store", Vary: "Cookie" };
function json(data: unknown, status = 200) {
  return Response.json(data, { status, headers });
}
const missing = () => json({ message: "Team or project unavailable." }, 404);

// Never infer project access from an organization role alone.
export async function access(
  db: Store,
  team: string,
  actor: Actor,
  lock = false,
): Promise<Access | undefined> {
  const res = await db.query<Access>(
    lock
      ? "SELECT role FROM public.pga_locked_grant($1,$2,$3)"
      : `
 SELECT m.role FROM "team" t
 JOIN "teamMember" tm ON tm."teamId"=t.id
 JOIN "member" m ON m."userId"=tm."userId" AND m."organizationId"=t."organizationId"
 WHERE t.id=$1 AND t."organizationId"=$2 AND tm."userId"=$3`,
    [team, actor.organizationId, actor.userId],
  );
  return res.rows[0];
}

export async function projectEnabled(
  db: Store,
  team: string,
  organization: string,
  settings: Record<string, string | undefined> = process.env,
) {
  return (
    !!settings.PGARBOR_PROJECT_TEAMS?.split(/\s+/).includes(team) ||
    !!(
      await db.query(
        "SELECT FROM public.pga_enabled_teams WHERE team=$1 AND organization=$2",
        [team, organization],
      )
    ).rowCount
  );
}

// Called inside a READ COMMITTED transaction. Lock even when there is no
// window yet, then use a new statement snapshot after a waiting operator.
export async function organizationPaused(db: PoolClient, org: string) {
  if (
    !(
      await db.query("SELECT FROM public.organization WHERE id=$1 FOR SHARE", [
        org,
      ])
    ).rowCount
  )
    return true;
  return !!(
    await db.query(
      "SELECT FROM public.pga_export_windows WHERE organization=$1",
      [org],
    )
  ).rowCount;
}

export async function projects(
  pool: Pool,
  team: string,
  actor: Actor,
  request: Request,
  origin: string,
  settings: Record<string, string | undefined> = process.env,
) {
  if (!team) return missing();
  const fixed = settings.PGARBOR_PROJECT_TEAMS?.split(/\s+/).includes(team);
  const activation = request.method === "PUT" || request.method === "DELETE";
  if (
    activation &&
    (fixed ||
      request.headers.get("origin") !== origin ||
      request.headers.get("content-type") !== "application/json")
  )
    return missing();
  const url = new URL(request.url);
  const id = url.searchParams.get("download");
  const create = request.method === "POST";
  if (
    create &&
    (request.headers.get("origin") !== origin ||
      request.headers.get("content-type") !== "application/json")
  )
    return json({ message: "Use the console to submit this request." }, 403);
  let fixture: { id: string; paused: boolean; revision: number } | undefined;
  let retry: { id: string; generation: number } | undefined;
  let name = "",
    template = "",
    source: string | null = null;
  if (create) {
    if (!request.body)
      return json({ message: "Missing project details." }, 400);
    const reader = request.body.getReader();
    let size = 0;
    const chunks: Uint8Array[] = [];
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      size += value.byteLength;
      if (size > 2048) {
        await reader.cancel();
        return json({ message: "Project details too large." }, 413);
      }
      chunks.push(value);
    }
    let data;
    try {
      data = JSON.parse(Buffer.concat(chunks).toString());
    } catch {
      return json({ message: "Invalid project details." }, 400);
    }
    if (data?.action === "fixture-access") {
      if (
        typeof data.id !== "string" ||
        !uuid.test(data.id) ||
        typeof data.paused !== "boolean" ||
        !Number.isSafeInteger(data.revision) ||
        data.revision < 0 ||
        data.revision >= 2147483647
      )
        return json({ message: "Invalid CI access change." }, 400);
      fixture = { id: data.id, paused: data.paused, revision: data.revision };
    } else if (data?.action === "retry") {
      if (
        typeof data.id !== "string" ||
        !uuid.test(data.id) ||
        ![0, 1].includes(data.generation)
      )
        return json({ message: "Invalid retry request." }, 400);
      retry = { id: data.id, generation: data.generation };
    } else {
      name = typeof data?.name === "string" ? data.name.trim() : "";
      template = data?.template;
      if (
        !name ||
        name.length > 60 ||
        Array.from(name).some((c) => c.charCodeAt(0) < 32) ||
        !["blank", "orchard", "copy"].includes(template)
      )
        return json({ message: "Choose a name and a template." }, 400);
      source = template === "copy" ? data.source : null;
    }
  }
  const db = await pool.connect();
  let committed = false;
  try {
    await db.query("BEGIN ISOLATION LEVEL READ COMMITTED");
    const allow = await access(db, team, actor, true);
    if (!allow) return missing();
    const stackPaused = settings.PGARBOR_EXPORT_ONLY === "1";
    const exportOnly =
      stackPaused || (await organizationPaused(db, actor.organizationId));
    if (exportOnly && request.method !== "GET")
      return json(
        {
          message:
            "Project changes are paused. Download a ready snapshot instead.",
        },
        409,
      );
    if (activation) {
      const {
        rows: [{ state }],
      } = await db.query("SELECT public.pga_activate($1,$2,$3,$4) AS state", [
        team,
        actor.organizationId,
        actor.userId,
        request.method === "PUT",
      ]);
      if (state === "missing") return missing();
      if (state === "full")
        return json({ message: "No team slots available." }, 409);
      if (state === "occupied")
        return json(
          { message: "A team with projects must keep its slot." },
          409,
        );
      await db.query("COMMIT");
      committed = true;
      return json({ state });
    }
    const manage = ["owner", "admin"].includes(allow.role);
    const enabled = await projectEnabled(
      db,
      team,
      actor.organizationId,
      settings,
    );
    const allocation =
      !fixed && allow.role === "owner" && !create && !id
        ? (
            await db.query(
              `SELECT c.slots, (SELECT count(*)::int FROM public.pga_enabled_teams a WHERE a.organization=c.organization) AS used
        FROM public.pga_capacity c WHERE c.organization=$1 AND c.slots>0`,
              [actor.organizationId],
            )
          ).rows[0]
        : undefined;
    if (!enabled) {
      if (!allocation) return missing();
      return json({
        exportOnly,
        stackPaused,
        projects: [],
        events: [],
        manage: false,
        activation: { ...allocation, enabled: false },
      });
    }
    if (!create && !id) {
      const { rows } = await db.query(
        `SELECT id,name,template,status,generation,created_at,finished_at,octet_length(image) AS bytes,
   gate.fixture_revision,gate.action AS fixture_action,
   greatest(0, floor(extract(epoch FROM coalesce(finished_at, now())-coalesce(retried_at,created_at))))::integer AS seconds
 FROM pga_projects p LEFT JOIN LATERAL (
   SELECT fixture_revision,action FROM public.pga_events e WHERE e.team=p.team AND e.project=p.id
     AND fixture_revision IS NOT NULL ORDER BY fixture_revision DESC LIMIT 1
 ) gate ON true WHERE p.team=$1 ORDER BY created_at DESC`,
        [team],
      );
      const events = await db.query(
        `SELECT project,action,at,
          CASE WHEN actor ~ '^github:[0-9]+:[0-9]+:[0-9]+$' THEN split_part(actor,':',3) END AS github_run
         FROM pga_events WHERE team=$1 ORDER BY at DESC LIMIT 12`,
        [team],
      );
      return json({
        exportOnly,
        stackPaused,
        projects: rows.map(
          ({ fixture_revision, fixture_action, ...project }) => {
            if (
              !manage ||
              project.status !== "ready" ||
              project.template === "copy"
            )
              return project;
            const rule = ruleFor(team, project.id, settings);
            const workflow =
              rule && rule.organization === actor.organizationId
                ? {
                    repository: rule.repository,
                    workflow: rule.workflow,
                    environment: rule.environment,
                    event: rule.event,
                  }
                : null;
            return {
              ...project,
              ci: {
                paused: fixture_action === "fixture-paused",
                revision: fixture_revision ?? 0,
                workflow,
              },
            };
          },
        ),
        events: events.rows,
        manage,
        activation: allocation ? { ...allocation, enabled: true } : undefined,
      });
    }
    if (!manage)
      return json(
        {
          message:
            "Only a team member with an organization admin or owner role can do that.",
        },
        403,
      );
    if (fixture) {
      // access(..., true) already serializes delivery and all transitions for this team.
      const {
        rows: [current],
      } = await db.query(
        `SELECT gate.fixture_revision, gate.action FROM public.pga_projects p
         LEFT JOIN LATERAL (
           SELECT fixture_revision,action FROM public.pga_events e WHERE e.team=p.team AND e.project=p.id
             AND fixture_revision IS NOT NULL ORDER BY fixture_revision DESC LIMIT 1
         ) gate ON true
         WHERE p.team=$1 AND p.id=$2 AND p.template IN ('blank','orchard') AND p.status='ready'`,
        [team, fixture.id],
      );
      if (!current) return missing();
      if (
        (current.fixture_revision ?? 0) !== fixture.revision ||
        (current.action === "fixture-paused") === fixture.paused
      )
        return json(
          {
            message:
              "CI access changed. Review the current setting and try again.",
          },
          409,
        );
      const revision = fixture.revision + 1;
      await db.query(
        "INSERT INTO public.pga_events(team,project,actor,action,fixture_revision) VALUES($1,$2,$3,$4,$5)",
        [
          team,
          fixture.id,
          actor.userId,
          fixture.paused ? "fixture-paused" : "fixture-resumed",
          revision,
        ],
      );
      await db.query("COMMIT");
      committed = true;
      return json({ paused: fixture.paused, revision });
    }
    if (retry) {
      const {
        rows: [{ accepted }],
      } = await db.query(
        "SELECT public.pga_retry($1,$2,$3,$4,$5) AS accepted",
        [retry.id, team, actor.organizationId, actor.userId, retry.generation],
      );
      if (!accepted)
        return json(
          {
            message:
              "This build cannot be retried. Refresh projects to check its status.",
          },
          409,
        );
      await db.query("COMMIT");
      committed = true;
      return json({ id: retry.id }, 202);
    }
    if (!create) {
      if (!id || !uuid.test(id)) return missing();
      const { rows } = await db.query(
        "SELECT image FROM pga_projects WHERE team=$1 AND id=$2 AND status='ready'",
        [team, id],
      );
      if (!rows.length) return missing();
      await db.query(
        "INSERT INTO pga_events(team,project,actor,action) VALUES($1,$2,$3,'export')",
        [team, id, actor.userId],
      );
      await db.query("COMMIT");
      committed = true;
      return new Response(rows[0].image, {
        headers: {
          ...headers,
          "Content-Type": "application/octet-stream",
          "Content-Disposition": 'attachment; filename="' + id + '.pga"',
        },
      });
    }
    if (
      template === "copy" &&
      (typeof source !== "string" ||
        !uuid.test(source) ||
        !(
          await db.query(
            "SELECT 1 FROM pga_projects WHERE team=$1 AND id=$2 AND status='ready'",
            [team, source],
          )
        ).rowCount)
    )
      return missing();
    const quota = await db.query(
      "SELECT count(*)::int AS count FROM pga_projects WHERE team=$1",
      [team],
    );
    if (quota.rows[0].count >= 5)
      return json({ message: "Five project slots are in use." }, 409);
    const project = randomUUID();
    await db.query(
      "INSERT INTO pga_projects(id,team,name,template,source,creator) VALUES($1,$2,$3,$4,$5,$6)",
      [project, team, name, template, source, actor.userId],
    );
    await db.query(
      "INSERT INTO pga_events(team,project,actor,action) VALUES($1,$2,$3,'queued')",
      [team, project, actor.userId],
    );
    await db.query("SELECT public.pga_enqueue_project($1)", [project]);
    await db.query("COMMIT");
    committed = true;
    return json({ id: project }, 202);
  } catch (e) {
    if ((e as { code?: string }).code === "23505")
      return json({ message: "A project with that name already exists." }, 409);
    throw e;
  } finally {
    try {
      if (!committed) await db.query("ROLLBACK");
    } finally {
      db.release();
    }
  }
}
