-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
BEGIN;
CREATE TABLE IF NOT EXISTS public.pga_export_windows (
  organization text PRIMARY KEY REFERENCES public.organization(id) ON DELETE CASCADE,
  since timestamptz NOT NULL DEFAULT clock_timestamp()
);
-- Preserve operator history independently of directory deletion.
CREATE TABLE IF NOT EXISTS public.pga_access_events (
  id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  organization text NOT NULL,
  actor text NOT NULL DEFAULT current_user,
  mode text NOT NULL CHECK (mode IN ('active','export-only')),
  at timestamptz NOT NULL DEFAULT clock_timestamp()
);
REVOKE ALL ON public.pga_export_windows,public.pga_access_events FROM PUBLIC,pgarbor_web,pgarbor_worker;
GRANT SELECT ON public.pga_export_windows TO pgarbor_web;
COMMIT;
