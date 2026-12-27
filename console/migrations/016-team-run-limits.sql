-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
BEGIN;
-- Keep the history even after directory deletion. The highest revision wins.
CREATE TABLE IF NOT EXISTS public.pga_run_limits (
  organization text NOT NULL,
  team text NOT NULL,
  revision integer NOT NULL CHECK (revision > 0),
  actor text NOT NULL,
  monthly integer CHECK (monthly BETWEEN 0 AND 22320),
  at timestamptz NOT NULL DEFAULT clock_timestamp(),
  PRIMARY KEY (organization,team,revision)
);
CREATE INDEX IF NOT EXISTS pga_team_admissions
  ON public.pga_events(organization_id,team,at) WHERE action='query-started';
REVOKE ALL ON public.pga_run_limits FROM PUBLIC,pgarbor_web,pgarbor_worker;
GRANT SELECT, INSERT(organization,team,revision,actor,monthly)
  ON public.pga_run_limits TO pgarbor_web;
COMMIT;
