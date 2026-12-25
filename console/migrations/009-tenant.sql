-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- A dedicated control database can serve at most one hosted directory.
BEGIN;
CREATE TABLE IF NOT EXISTS public.pga_tenant (
  singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
  origin text NOT NULL,
  issuer text NOT NULL
);
REVOKE ALL ON public.pga_tenant FROM PUBLIC, pgarbor_worker, pgarbor_web;
GRANT SELECT ON public.pga_tenant TO pgarbor_web;
COMMIT;
