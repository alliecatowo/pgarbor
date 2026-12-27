-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
BEGIN;
ALTER TABLE public.pga_events
  ADD COLUMN IF NOT EXISTS query_start uuid,
  ADD COLUMN IF NOT EXISTS query_ms bigint CHECK (query_ms >= 0);
CREATE UNIQUE INDEX IF NOT EXISTS pga_query_outcome ON public.pga_events(query_start)
  WHERE query_start IS NOT NULL;

-- AFTER attribution. Older writers can still append unpaired events during rollout.
CREATE OR REPLACE FUNCTION public.pga_check_query()
RETURNS trigger LANGUAGE plpgsql SET search_path=pg_catalog,pg_temp AS $$
BEGIN
  IF NEW.action NOT IN ('query-finished','query-failed') OR NEW.query_ms IS NULL
     OR NOT EXISTS (
       SELECT FROM public.pga_events s WHERE s.event_id=NEW.query_start
         AND s.action='query-started' AND s.organization_id=NEW.organization_id
         AND s.team=NEW.team AND s.project=NEW.project AND s.actor=NEW.actor
     ) THEN
    RAISE EXCEPTION 'Invalid SQL run measurement';
  END IF;
  RETURN NULL;
END $$;
REVOKE ALL ON FUNCTION public.pga_check_query() FROM PUBLIC;
CREATE OR REPLACE TRIGGER pga_check_query AFTER INSERT ON public.pga_events
FOR EACH ROW WHEN (NEW.query_start IS NOT NULL OR NEW.query_ms IS NOT NULL)
EXECUTE FUNCTION public.pga_check_query();
GRANT INSERT(query_start,query_ms) ON public.pga_events TO pgarbor_web;
COMMIT;
