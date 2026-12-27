-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- The latest transition is the project policy. Changes and history commit together.
BEGIN;
ALTER TABLE public.pga_events ADD COLUMN IF NOT EXISTS fixture_revision integer;
CREATE UNIQUE INDEX IF NOT EXISTS pga_fixture_revision
  ON public.pga_events(team, project, fixture_revision) WHERE fixture_revision IS NOT NULL;
CREATE OR REPLACE FUNCTION public.pga_fixture_transition()
RETURNS trigger LANGUAGE plpgsql SET search_path=pg_catalog,pg_temp AS $$
BEGIN
  IF NEW.fixture_revision IS NULL OR NEW.fixture_revision < 1
     OR NEW.action NOT IN ('fixture-paused','fixture-resumed') THEN
    RAISE EXCEPTION 'Invalid fixture access change';
  END IF;
  -- now() can predate a wait for the team lock.
  NEW.at := clock_timestamp();
  RETURN NEW;
END $$;
REVOKE ALL ON FUNCTION public.pga_fixture_transition() FROM PUBLIC;
CREATE OR REPLACE TRIGGER pga_fixture_transition BEFORE INSERT ON public.pga_events
FOR EACH ROW WHEN (NEW.fixture_revision IS NOT NULL OR NEW.action IN ('fixture-paused','fixture-resumed'))
EXECUTE FUNCTION public.pga_fixture_transition();
GRANT INSERT(fixture_revision) ON public.pga_events TO pgarbor_web;
COMMIT;
