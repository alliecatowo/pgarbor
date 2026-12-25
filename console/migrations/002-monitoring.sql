-- Optional private fleet totals. Grant the collector SELECT on this view only.
BEGIN;
CREATE OR REPLACE VIEW public.pga_health AS
SELECT
  count(*) FILTER (WHERE status='queued') AS queued,
  count(*) FILTER (WHERE status='ready') AS ready,
  count(*) FILTER (WHERE status='failed' AND finished_at >= now()-interval '15 minutes') AS recent_failures,
  coalesce(sum(octet_length(image)),0) AS retained_bytes,
  coalesce(floor(extract(epoch FROM now()-min(coalesce(retried_at,created_at)) FILTER (WHERE status='queued'))),0)::bigint AS oldest_seconds,
  floor(extract(epoch FROM now()))::bigint AS observed_seconds
FROM public.pga_projects;
REVOKE ALL ON public.pga_health FROM PUBLIC;
COMMIT;
