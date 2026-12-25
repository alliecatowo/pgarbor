-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
BEGIN;
CREATE TABLE IF NOT EXISTS public.pga_capacity (
  organization text PRIMARY KEY REFERENCES public.organization(id) ON DELETE CASCADE,
  slots integer NOT NULL CHECK (slots BETWEEN 0 AND 5)
);
-- Operator-only history, independent of account and team deletion.
CREATE TABLE IF NOT EXISTS public.pga_capacity_events (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  organization text NOT NULL,
  team text,
  actor text NOT NULL,
  action text NOT NULL CHECK (action IN ('capacity','enabled','released')),
  slots integer NOT NULL CHECK (slots BETWEEN 0 AND 5),
  at timestamptz NOT NULL DEFAULT clock_timestamp(),
  CHECK ((action='capacity')=(team IS NULL))
);
REVOKE ALL ON public.pga_capacity_events FROM PUBLIC,pgarbor_web,pgarbor_worker;
CREATE TABLE IF NOT EXISTS public.pga_activations (
  team text PRIMARY KEY REFERENCES public.team(id) ON DELETE RESTRICT,
  organization text NOT NULL REFERENCES public.pga_capacity(organization) ON DELETE RESTRICT,
  actor text NOT NULL,
  activated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS pga_activations_org ON public.pga_activations(organization);
CREATE OR REPLACE VIEW public.pga_enabled_teams AS
  SELECT a.team,a.organization FROM public.pga_activations a
  JOIN public.team t ON t.id=a.team AND t."organizationId"=a.organization;
REVOKE ALL ON public.pga_capacity,public.pga_activations,public.pga_enabled_teams
  FROM PUBLIC,pgarbor_web,pgarbor_worker;
GRANT SELECT ON public.pga_capacity TO pgarbor_web;
GRANT SELECT ON public.pga_enabled_teams TO pgarbor_web,pgarbor_worker;

-- The team lock also serializes project creation. The capacity row serializes
-- allocations to different teams and any operator adjustment of this grant.
CREATE OR REPLACE FUNCTION public.pga_activate(text,text,text,boolean)
RETURNS text LANGUAGE plpgsql SECURITY DEFINER
SET search_path=pg_catalog,pg_temp AS $$
DECLARE available integer;
BEGIN
  IF NOT EXISTS (SELECT FROM public.pga_locked_grant($1,$2,$3) WHERE role='owner')
    THEN RETURN 'missing'; END IF;
  SELECT slots INTO available FROM public.pga_capacity WHERE organization=$2 FOR UPDATE;
  IF NOT FOUND THEN RETURN 'missing'; END IF;
  IF $4 THEN
    IF EXISTS (SELECT FROM public.pga_enabled_teams WHERE team=$1 AND organization=$2)
      THEN RETURN 'enabled'; END IF;
    IF (SELECT count(*) FROM public.pga_activations WHERE organization=$2) >= available
      THEN RETURN 'full'; END IF;
    INSERT INTO public.pga_activations(team,organization,actor) VALUES ($1,$2,$3);
    INSERT INTO public.pga_capacity_events(organization,team,actor,action,slots)
      VALUES ($2,$1,$3,'enabled',available);
    RETURN 'enabled';
  END IF;
  IF EXISTS (SELECT FROM public.pga_projects WHERE team=$1)
    THEN RETURN 'occupied'; END IF;
  DELETE FROM public.pga_activations WHERE team=$1 AND organization=$2;
  IF FOUND THEN
    INSERT INTO public.pga_capacity_events(organization,team,actor,action,slots)
      VALUES ($2,$1,$3,'released',available);
  END IF;
  RETURN 'released';
END $$;
REVOKE ALL ON FUNCTION public.pga_activate(text,text,text,boolean) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.pga_activate(text,text,text,boolean) TO pgarbor_web;
COMMIT;
