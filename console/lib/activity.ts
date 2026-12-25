// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { trends } from "./trends.ts";
import type { Pool } from "pg";
import { access, projectEnabled } from "./projects.ts";

const categories = {
  all: null,
  builds: [
    "queued",
    "attempt-built",
    "attempt-error",
    "failed",
    "retry",
    "ready",
  ],
  queries: [
    "query-started",
    "query-finished",
    "query-failed",
    "query-disconnected",
  ],
  outcomes: ["query-finished", "query-failed", "query-disconnected"],
  successes: ["query-finished"],
  timed: ["query-finished"],
  sqlFailures: ["query-failed"],
  statement: ["query-failed"],
  busy: ["query-failed"],
  stopped: ["query-failed"],
  unavailable: ["query-failed"],
  unknown: ["query-failed"],
  disconnects: ["query-disconnected"],
  failures: ["attempt-error", "failed", "query-failed"],
  exports: ["export"],
  access: ["fixture-paused", "fixture-resumed"],
  reviews: [
    "review-created",
    "review-stale",
    "review-retired",
    "review-expired",
  ],
};
const uuid = /^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i;
const headers = { "Cache-Control": "private, no-store", Vary: "Cookie" };
const unavailable = (status: number) => new Response(null, { status, headers });
export type ActivityEvent = {
  failure: "statement" | "busy" | "stopped" | "unavailable" | null;
  id: string;
  project: string;
  name: string;
  action: string;
  at: string;
  ms: number | null;
  bytes: number | null;
  generation: number;
  run: string | null;
  reconstructed: boolean;
};
export type HistoryPage = { events: ActivityEvent[]; next: string | null };

export async function activity(
  pool: Pool,
  team: string,
  actor: { userId: string; organizationId: string },
  request: Request,
  _origin: string,
  settings: Record<string, string | undefined> = process.env,
) {
  const params = new URL(request.url).searchParams;
  const category = params.get("category") ?? "all",
    project = params.get("project"),
    before = params.get("before"),
    day = params.get("day"),
    run = params.get("run"),
    days = params.get("days");
  for (const key of params.keys())
    if (
      !(
        days !== null
          ? ["project", "days"]
          : ["project", "category", "before", "day", "run"]
      ).includes(key) ||
      params.getAll(key).length !== 1
    )
      return unavailable(400);
  if (
    (days !== null && !["7", "14", "30"].includes(days)) ||
    !Object.hasOwn(categories, category) ||
    (project !== null && !uuid.test(project)) ||
    (before !== null && !uuid.test(before)) ||
    (run !== null && !/^[0-9]{1,20}$/.test(run)) ||
    (day !== null &&
      (!/^[1-9]\d{3}-\d{2}-\d{2}$/.test(day) ||
        !Number.isFinite(Date.parse(day)) ||
        new Date(day).toISOString().slice(0, 10) !== day))
  )
    return unavailable(400);
  const db = await pool.connect();
  try {
    await db.query("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY");
    if (
      !(await access(db, team, actor)) ||
      !(await projectEnabled(db, team, actor.organizationId, settings))
    )
      return unavailable(404);
    if (days !== null)
      return Response.json(
        await trends(db, team, actor.organizationId, project, Number(days)),
        { headers },
      );
    const { rows } = await db.query<ActivityEvent>(
      `
      SELECT e.event_id AS id,e.project,p.name,e.action,e.at,e.query_failure AS failure,
        coalesce(CASE WHEN e.query_ms<=2147483647 THEN e.query_ms::int END,e.attempt_ms,e.ready_ms) AS ms, e.payload_bytes AS bytes,
        e.generation,e.reconstructed,
        CASE WHEN e.actor ~ '^github:[0-9]+:[0-9]+:[0-9]+$' THEN split_part(e.actor,':',3) END AS run
      FROM public.pga_events e JOIN public.pga_projects p ON p.team=e.team AND p.id=e.project
      WHERE e.team=$1 AND e.organization_id=$2
        AND ($3::uuid IS NULL OR e.project=$3)
        AND ($4::text[] IS NULL OR e.action=ANY($4))
        AND CASE WHEN $8::text='timed' THEN e.query_ms IS NOT NULL
                 WHEN $8='unknown' THEN e.query_failure IS NULL
                 WHEN $8 IN ('statement','busy','stopped','unavailable') THEN e.query_failure=$8
                 ELSE true END
        AND ($5::date IS NULL OR (e.at >= ($5::date::timestamp AT TIME ZONE 'UTC')
          AND e.at < (($5::date+1)::timestamp AT TIME ZONE 'UTC')))
        AND ($6::text IS NULL OR (e.actor ~ '^github:[0-9]+:[0-9]+:[0-9]+$' AND split_part(e.actor,':',3)=$6))
        AND ($7::uuid IS NULL OR (e.at,e.event_id)<(
          SELECT at,event_id FROM public.pga_events WHERE team=$1 AND organization_id=$2 AND event_id=$7
        ))
      ORDER BY e.at DESC,e.event_id DESC LIMIT 21`,
      [
        team,
        actor.organizationId,
        project,
        categories[category as keyof typeof categories],
        day,
        run,
        before,
        category,
      ],
    );
    const result: HistoryPage = {
      events: rows.slice(0, 20),
      next: rows.length > 20 ? rows[19].id : null,
    };
    return Response.json(result, { headers });
  } finally {
    try {
      await db.query("ROLLBACK");
    } finally {
      db.release();
    }
  }
}
