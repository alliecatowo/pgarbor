// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { Pool, PoolClient } from "pg";

type Line = {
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
export type Statement = {
  organizationId: string;
  start: string;
  end: string;
  capacity: { members: number; previews: number } | null;
  lines: Line[];
};

// One snapshot for membership, the cutoff, immutable images and export events.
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
    Line & { members: number; previews: number; start: string; end: string }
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
    SELECT (SELECT count(*)::int FROM public.member WHERE "organizationId"=$1) AS members,
           (SELECT count(*)::int FROM public.pga_reviews r JOIN scope s ON s.id=r.team
            WHERE r.expires>statement_timestamp()) AS previews,
           to_char(b.start AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS start,
           to_char(b.cutoff AT TIME ZONE 'UTC','YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS end,t.name AS team,t.id AS "teamId",p.id AS project,p.name,
           p.finished_at >= b.start AS "builtInPeriod",
           CASE WHEN p.finished_at >= b.start THEN p.build_ms END AS "buildMs",
           octet_length(p.image) AS bytes,
           floor(octet_length(p.image) * extract(epoch FROM
             b.cutoff - greatest(b.start,p.finished_at)))::text AS "byteSeconds",
           e.n::int AS exports,(e.n * octet_length(p.image))::text AS "exportBytes"
    FROM scope t CROSS JOIN bounds b
    LEFT JOIN public.pga_projects p ON p.team=t.id AND p.status='ready' AND p.finished_at<b.cutoff
    LEFT JOIN LATERAL (
      SELECT count(*) AS n FROM public.pga_events e
      WHERE e.team=t.id AND e.project=p.id AND e.action='export'
        AND e.at>=b.start AND e.at<b.cutoff
    ) e ON true
    ORDER BY t.name,t.id,p.id
  `,
    [actor.organizationId, actor.userId, allowed ?? [], period === "previous"],
  );
  if (!rows.length) return null;
  return {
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
        }),
      ),
  };
}
