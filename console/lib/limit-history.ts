// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { Pool } from "pg";

export type CapChange = {
  revision: number;
  at: string;
  actor: string;
  before: number | null;
  after: number | null;
};

export async function limitHistory(
  pool: Pool,
  team: string,
  actor: { organizationId: string; userId: string },
  request: Request,
  _origin: string,
  settings: Record<string, string | undefined> = process.env,
) {
  const headers = { "Cache-Control": "private, no-store", Vary: "Cookie" };
  const missing = () => new Response(null, { status: 404, headers });
  const through = new URL(request.url).searchParams.get("through");
  if (
    request.method !== "GET" ||
    !through ||
    !/^[1-9][0-9]{0,9}$/.test(through) ||
    Number(through) > 2147483647
  )
    return missing();
  // Read access and actor identities under the same statement snapshot.
  // The database role cannot modify historical revisions.
  const { rows } = await pool.query<CapChange>(
    `
    SELECT r.revision, r.actor, r.at, p.monthly AS "before", r.monthly AS "after"
    FROM public.pga_run_limits r
    JOIN public.team t ON t.id=r.team AND t."organizationId"=r.organization
    JOIN public.member m ON m."organizationId"=r.organization AND m."userId"=$3 AND m.role='owner'
    JOIN public."teamMember" tm ON tm."teamId"=t.id AND tm."userId"=$3
    LEFT JOIN public.pga_run_limits p ON p.organization=r.organization AND p.team=r.team AND p.revision=r.revision-1
    WHERE r.organization=$1 AND r.team=$2 AND r.revision <= $4
      AND ($5 OR EXISTS (SELECT FROM public.pga_enabled_teams e WHERE e.team=t.id AND e.organization=r.organization))
    ORDER BY r.revision DESC LIMIT 10
  `,
    [
      actor.organizationId,
      team,
      actor.userId,
      Number(through),
      !!settings.PGARBOR_PROJECT_TEAMS?.split(/\s+/).includes(team),
    ],
  );
  if (!rows.length) return missing();
  return Response.json(rows, { headers });
}
