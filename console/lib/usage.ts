// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { Pool, PoolClient } from "pg";

export type SqlDay = {
  day: string;
  runs: number;
  failed: number;
  disconnected: number;
  disconnectedMs: string;
  missing: number;
  elapsedMs: string;
  failedMs: string;
};

type Line = {
  sqlDays: SqlDay[];
  team: string;
  teamId: string;
  project: string;
  name: string;
  builtInPeriod: boolean;
  buildMs: number | null;
  bytes: number;
  byteSeconds: string;
  exports: number;
  exportBytes: string;
};
export type TeamCap = {
  teamId: string;
  team: string;
  used: number;
  limit: number | null;
  revision: number;
};
export type Statement = {
  runLimits: TeamCap[];
  canEditLimits: boolean;
  organizationId: string;
  start: string;
  end: string;
  capacity: { members: number; previews: number } | null;
  lines: Line[];
};

// One snapshot for membership, the cutoff, immutable images, exports and SQL.
// PostgreSQL numeric products stay decimal strings through JSON serialization.
export async function usage(
  db: Pool | PoolClient,
  actor: { organizationId: string; userId: string },
  period: string,
  settings: Record<string, string | undefined> = process.env,
): Promise<Statement | null> {
  const allowed = settings.PGARBOR_PROJECT_TEAMS?.trim().split(/\s+/);
  if (!["current", "previous"].includes(period)) return null;
  const { rows } = await db.query<
    Line & {
      revision: number;
      monthly: number | null;
      paused: boolean;
      members: number;
      previews: number;
      start: string;
      end: string;
    }
  >(
    `
    WITH clock AS (
      SELECT date_trunc('month', statement_timestamp() AT TIME ZONE 'UTC') AS month
    ), bounds AS (
      SELECT (month - CASE WHEN $4 THEN interval '1 month' ELSE interval '0' END)
               AT TIME ZONE 'UTC' AS start,
             CASE WHEN $4 THEN month AT TIME ZONE 'UTC' ELSE statement_timestamp() END AS cutoff
      FROM clock
    ), scope AS (
      SELECT t.id,t.name FROM public.team t
      WHERE t."organizationId"=$1 AND (t.id=ANY($3::text[]) OR EXISTS (SELECT FROM public.pga_enabled_teams e WHERE e.team=t.id AND e.organization=$1))
        AND EXISTS (SELECT FROM public.member m WHERE m."organizationId"=$1
                    AND m."userId"=$2 AND m.role='owner')
        AND EXISTS (SELECT FROM public."teamMember" tm
                    WHERE tm."teamId"=t.id AND tm."userId"=$2)
    )
    SELECT coalesce(l.revision,0) AS revision, l.monthly,
           EXISTS (SELECT FROM public.pga_export_windows WHERE organization=$1) AS paused,
           (SELECT count(*)::int FROM public.member WHERE "organizationId"=$1) AS members,
           (SELECT count(*)::int FROM public.pga_reviews r JOIN scope s ON s.id=r.team
            WHERE r.expires>statement_timestamp()) AS previews,
           to_char(b.start AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS start,
           to_char(b.cutoff AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS end,t.name AS team,t.id AS "teamId",p.id AS project,p.name,
           p.finished_at >= b.start AS "builtInPeriod",
           CASE WHEN p.finished_at >= b.start THEN p.build_ms END AS "buildMs",
           octet_length(p.image) AS bytes,
           floor(octet_length(p.image) * extract(epoch FROM
             b.cutoff - greatest(b.start,p.finished_at)))::text AS "byteSeconds",
           e.n::int AS exports,(e.n * octet_length(p.image))::text AS "exportBytes",
           coalesce(q.days,'[]'::jsonb) AS "sqlDays"
    FROM scope t CROSS JOIN bounds b
    LEFT JOIN LATERAL (
      SELECT revision, monthly FROM public.pga_run_limits
      WHERE organization=$1 AND team=t.id AND at < b.cutoff
      ORDER BY revision DESC LIMIT 1
    ) l ON true
    LEFT JOIN public.pga_projects p ON p.team=t.id AND p.status='ready' AND p.finished_at<b.cutoff
    LEFT JOIN LATERAL (
      SELECT count(*) AS n FROM public.pga_events e
      WHERE e.team=t.id AND e.project=p.id AND e.action='export'
        AND e.at>=b.start AND e.at<b.cutoff
    ) e ON true
    -- A result belongs to the day the run started, even across a UTC cutoff.
    -- Aggregate before joining to keep each export and admission independent.
    LEFT JOIN LATERAL (
      SELECT jsonb_agg(d ORDER BY d.day) AS days FROM (
        SELECT to_char(a.at AT TIME ZONE 'UTC','YYYY-MM-DD') AS day,
          count(*)::int AS runs,
          (count(*) FILTER (WHERE r.action='query-failed'))::int AS failed,
          (count(*) FILTER (WHERE r.action='query-disconnected'))::int AS disconnected,
          coalesce(sum(r.query_ms) FILTER (WHERE r.action='query-disconnected'),0)::text AS "disconnectedMs",
          (count(*) FILTER (WHERE r.query_ms IS NULL))::int AS missing,
          coalesce(sum(r.query_ms),0)::text AS "elapsedMs",
          coalesce(sum(r.query_ms) FILTER (WHERE r.action='query-failed'),0)::text AS "failedMs"
        FROM public.pga_events a
        LEFT JOIN public.pga_events r ON r.query_start=a.event_id AND r.organization_id=$1
        WHERE a.team=t.id AND a.project=p.id AND a.organization_id=$1
          AND a.action='query-started' AND a.at>=b.start AND a.at<b.cutoff
        GROUP BY 1
      ) d
    ) q ON true
    ORDER BY t.name,t.id,p.id
  `,
    [actor.organizationId, actor.userId, allowed ?? [], period === "previous"],
  );
  if (!rows.length) return null;
  const teams = new Map<string, TeamCap>();
  for (const row of rows) {
    if (!row.project) continue;
    const team = teams.get(row.teamId) ?? {
      team: row.team,
      teamId: row.teamId,
      used: 0,
      limit: row.monthly,
      revision: row.revision,
    };
    team.used += row.sqlDays.reduce((n, day) => n + day.runs, 0);
    teams.set(row.teamId, team);
  }
  return {
    runLimits: [...teams.values()],
    canEditLimits:
      period === "current" &&
      !rows[0].paused &&
      settings.PGARBOR_EXPORT_ONLY !== "1" &&
      !!process.env.PGARBOR_COMPUTE_SOCKET,
    organizationId: actor.organizationId,
    start: rows[0].start,
    end: rows[0].end,
    capacity:
      period === "current"
        ? { members: rows[0].members, previews: rows[0].previews }
        : null,
    lines: rows
      .filter((r) => r.project)
      .map(
        ({
          team,
          teamId,
          project,
          name,
          builtInPeriod,
          buildMs,
          bytes,
          byteSeconds,
          exports,
          exportBytes,
          sqlDays,
        }) => ({
          team,
          teamId,
          project,
          name,
          builtInPeriod,
          buildMs,
          bytes,
          byteSeconds,
          exports,
          exportBytes,
          sqlDays,
        }),
      ),
  };
}
