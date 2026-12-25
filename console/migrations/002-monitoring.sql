-- Optional private fleet totals. Grant the collector SELECT on this view only.
BEGIN;
CREATE INDEX IF NOT EXISTS pga_sql_admission_time ON public.pga_events(at) INCLUDE (event_id)
  WHERE action='query-started';
CREATE OR REPLACE VIEW public.pga_health AS
WITH recent_sql AS (
  SELECT count(*) AS sql_runs,
    count(*) FILTER (WHERE r.action='query-disconnected') AS sql_disconnects,
    count(*) FILTER (WHERE r.action='query-failed') AS sql_failures,
    count(*) FILTER (WHERE r.query_ms IS NULL AND a.at<now()-interval '2 minutes') AS sql_unpaired,
    coalesce(percentile_disc(0.95) WITHIN GROUP (ORDER BY r.query_ms),0) AS sql_p95_ms
  FROM public.pga_events a
  LEFT JOIN public.pga_events r ON r.query_start=a.event_id
  WHERE a.action='query-started' AND a.at>=now()-interval '15 minutes' AND a.at<now()
)
SELECT
  count(*) FILTER (WHERE status='queued') AS queued,
  count(*) FILTER (WHERE status='ready') AS ready,
  count(*) FILTER (WHERE status='failed' AND finished_at >= now()-interval '15 minutes') AS recent_failures,
  coalesce(sum(octet_length(image)),0) AS retained_bytes,
  coalesce(floor(extract(epoch FROM now()-min(coalesce(retried_at,created_at)) FILTER (WHERE status='queued'))),0)::bigint AS oldest_seconds,
  floor(extract(epoch FROM now()))::bigint AS observed_seconds,
  (SELECT sql_runs FROM recent_sql) AS sql_runs,
  (SELECT sql_failures FROM recent_sql) AS sql_failures,
  (SELECT sql_unpaired FROM recent_sql) AS sql_unpaired,
  (SELECT sql_p95_ms FROM recent_sql) AS sql_p95_ms,
  (SELECT sql_disconnects FROM recent_sql) AS sql_disconnects
FROM public.pga_projects;
REVOKE ALL ON public.pga_health FROM PUBLIC;
COMMIT;
