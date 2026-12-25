// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { PoolClient } from "pg";

export type Metrics = {
  ready: number;
  failed: number;
  attempts: number;
  errors: number;
  p95: number | null;
  exports: number;
  reviews: number;
};
export type Trends = {
  days: (Metrics & { day: string })[];
  total: Metrics;
};

// Called inside the authorized activity snapshot. Group raw samples twice so
// the window percentile is never calculated from per-day percentiles.
export async function trends(
  db: PoolClient,
  team: string,
  org: string,
  project: string | null,
  days: number,
): Promise<Trends> {
  const { rows } = await db.query<Metrics & { day: string | null }>(
    `
    WITH bounds AS (
      SELECT (transaction_timestamp() AT TIME ZONE 'UTC')::date AS today
    ), calendar AS (
      SELECT today-i AS day FROM bounds,generate_series(0,$4::int-1) i
    ), events AS (
      SELECT (at AT TIME ZONE 'UTC')::date AS day,action,attempt_ms
      FROM public.pga_events,bounds
      WHERE team=$1 AND organization_id=$2 AND ($3::uuid IS NULL OR project=$3)
        AND at >= ((today-($4::int-1))::timestamp AT TIME ZONE 'UTC')
        AND at <= transaction_timestamp()
    )
    SELECT to_char(c.day,'YYYY-MM-DD') AS day,
      count(*) FILTER(WHERE action='ready')::int AS ready,
      count(*) FILTER(WHERE action='failed')::int AS failed,
      count(attempt_ms)::int AS attempts,
      count(*) FILTER(WHERE action='attempt-error')::int AS errors,
      percentile_disc(0.95) WITHIN GROUP (ORDER BY attempt_ms) AS p95,
      count(*) FILTER(WHERE action='export')::int AS exports,
      count(*) FILTER(WHERE action IN ('review-created','review-retired','review-stale','review-expired'))::int AS reviews
    FROM calendar c LEFT JOIN events USING (day)
    GROUP BY GROUPING SETS ((c.day),())
    ORDER BY c.day DESC NULLS LAST`,
    [team, org, project, days],
  );
  const summary = rows.pop();
  if (!summary || summary.day !== null || rows.length !== days)
    throw Error("Unexpected trend window");
  const { ready, failed, attempts, errors, p95, exports, reviews } = summary;
  return {
    days: rows as Trends["days"],
    total: { ready, failed, attempts, errors, p95, exports, reviews },
  };
}
