-- Apply before upgrading the web app or worker. Historical builds stay unmeasured.
ALTER TABLE public.pga_projects
  ADD COLUMN IF NOT EXISTS build_ms integer
  CHECK (build_ms IS NULL OR (status='ready' AND build_ms >= 0));
