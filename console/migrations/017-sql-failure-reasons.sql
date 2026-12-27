-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
BEGIN;
-- Older writers and historical failures have no reliable cause.
ALTER TABLE public.pga_events ADD COLUMN IF NOT EXISTS query_failure text
  CONSTRAINT pga_failure_kind CHECK (
    query_failure IS NULL OR
    (action='query-failed' AND query_start IS NOT NULL AND query_ms IS NOT NULL
     AND query_failure IN ('statement','busy','stopped','unavailable'))
  );
GRANT INSERT(query_failure) ON public.pga_events TO pgarbor_web;
COMMIT;
