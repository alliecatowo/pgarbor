-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
BEGIN;
-- Preserve paired timing and attribution for interrupted client connections.
CREATE OR REPLACE FUNCTION public.pga_check_query_v2()
RETURNS trigger LANGUAGE plpgsql SET search_path=pg_catalog,pg_temp AS $$
BEGIN
  IF NEW.action NOT IN ('query-finished','query-failed','query-disconnected') OR NEW.query_ms IS NULL
     OR NOT EXISTS (
       SELECT FROM public.pga_events s WHERE s.event_id=NEW.query_start
         AND s.action='query-started' AND s.organization_id=NEW.organization_id
         AND s.team=NEW.team AND s.project=NEW.project AND s.actor=NEW.actor
     ) THEN
    RAISE EXCEPTION 'Invalid SQL run measurement';
  END IF;
  RETURN NULL;
END $$;
REVOKE ALL ON FUNCTION public.pga_check_query_v2() FROM PUBLIC;
CREATE OR REPLACE TRIGGER pga_check_query AFTER INSERT ON public.pga_events
FOR EACH ROW WHEN (NEW.query_start IS NOT NULL OR NEW.query_ms IS NOT NULL OR NEW.action='query-disconnected')
EXECUTE FUNCTION public.pga_check_query_v2();
COMMIT;
