-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
BEGIN;
-- Keep decisions after membership changes. Operator windows stay independent.
CREATE TABLE IF NOT EXISTS public.pga_owner_pauses (
  organization text NOT NULL,
  revision integer NOT NULL CHECK (revision > 0),
  actor text NOT NULL,
  paused boolean NOT NULL,
  at timestamptz NOT NULL DEFAULT clock_timestamp(),
  PRIMARY KEY (organization, revision)
);
REVOKE ALL ON public.pga_owner_pauses FROM PUBLIC,pgarbor_web,pgarbor_worker;
GRANT SELECT, INSERT(organization,revision,actor,paused)
  ON public.pga_owner_pauses TO pgarbor_web;

CREATE OR REPLACE FUNCTION public.pga_project_paused(text)
RETURNS boolean LANGUAGE sql STABLE SECURITY INVOKER
SET search_path = pg_catalog, pg_temp AS $$
  SELECT EXISTS (SELECT FROM public.pga_export_windows WHERE organization=$1)
      OR coalesce((SELECT paused FROM public.pga_owner_pauses
                   WHERE organization=$1 ORDER BY revision DESC LIMIT 1), false)
$$;
REVOKE ALL ON FUNCTION public.pga_project_paused(text) FROM PUBLIC,pgarbor_worker;
GRANT EXECUTE ON FUNCTION public.pga_project_paused(text) TO pgarbor_web;
COMMIT;
