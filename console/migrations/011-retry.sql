-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
BEGIN;
ALTER TABLE public.pga_projects
  ADD COLUMN IF NOT EXISTS generation integer NOT NULL DEFAULT 0 CHECK (generation BETWEEN 0 AND 2),
  ADD COLUMN IF NOT EXISTS retried_at timestamptz,
  ADD COLUMN IF NOT EXISTS retried_by text;
ALTER TABLE public.pga_events
  ADD COLUMN IF NOT EXISTS generation integer NOT NULL DEFAULT 0 CHECK (generation BETWEEN 0 AND 2);
GRANT INSERT(generation) ON public.pga_events TO pgarbor_worker;

-- Keep the 008 index name across reapplication. Historical outcomes are generation zero.
CREATE UNIQUE INDEX IF NOT EXISTS pga_single_publication ON public.pga_events(project) WHERE action='ready';
DO $$
BEGIN
  IF NOT EXISTS (SELECT FROM pg_catalog.pg_index
      WHERE indexrelid='public.pga_event_terminal'::regclass AND indnkeyatts=2) THEN
    DROP INDEX public.pga_event_terminal;
    CREATE UNIQUE INDEX pga_event_terminal ON public.pga_events(project,generation)
      WHERE action IN ('ready','failed');
  END IF;
END $$;

-- One fixed task per successful transition. The web login cannot update project state.
CREATE OR REPLACE FUNCTION public.pga_retry(uuid,text,text,text,integer)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER
SET search_path=pg_catalog,pg_temp AS $$
DECLARE next_generation integer;
BEGIN
  IF NOT EXISTS (SELECT FROM public.pga_locked_grant($2,$3,$4) WHERE role IN ('admin','owner'))
    THEN RETURN false; END IF;
  UPDATE public.pga_projects SET status='queued',generation=generation+1,
    retried_by=$4,retried_at=now(),finished_at=NULL
    WHERE id=$1 AND team=$2 AND status='failed' AND generation=$5 AND generation<2
    RETURNING generation INTO next_generation;
  IF NOT FOUND THEN RETURN false; END IF;
  INSERT INTO public.pga_events(team,project,actor,action,generation)
    VALUES($2,$1,$4,'retry',next_generation);
  PERFORM graphile_worker.add_job('provision',json_build_object('id',$1::text,'generation',next_generation),max_attempts:=3);
  RETURN true;
END $$;
REVOKE ALL ON FUNCTION public.pga_retry(uuid,text,text,text,integer) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.pga_retry(uuid,text,text,text,integer) TO pgarbor_web;
COMMIT;
