-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Extend the existing append-only event stream in place. No second write for exports.
BEGIN;
ALTER TABLE public.pga_events
  ADD COLUMN IF NOT EXISTS event_id uuid NOT NULL DEFAULT gen_random_uuid(),
  ADD COLUMN IF NOT EXISTS organization_id text,
  ADD COLUMN IF NOT EXISTS payload_bytes integer,
  ADD COLUMN IF NOT EXISTS ready_ms integer,
  ADD COLUMN IF NOT EXISTS attempt_key text,
  ADD COLUMN IF NOT EXISTS attempt_ms integer,
  ADD COLUMN IF NOT EXISTS reconstructed boolean NOT NULL DEFAULT false;

-- Only historical rows lack attribution. Flag their dependence on today's directory.
UPDATE public.pga_events e SET
  organization_id=t."organizationId",
  payload_bytes=CASE WHEN e.action IN ('ready','export') THEN octet_length(p.image) END,
  ready_ms=CASE WHEN e.action='ready' THEN p.build_ms END,
  reconstructed=true
FROM public.team t JOIN public.pga_projects p ON p.team=t.id
WHERE e.organization_id IS NULL AND e.team=t.id AND e.project=p.id;
ALTER TABLE public.pga_events ALTER COLUMN organization_id SET NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS pga_event_identity ON public.pga_events(event_id);
CREATE UNIQUE INDEX IF NOT EXISTS pga_event_attempt ON public.pga_events(project,attempt_key)
  WHERE attempt_key IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS pga_event_terminal ON public.pga_events(project)
  WHERE action IN ('ready','failed');
CREATE INDEX IF NOT EXISTS pga_event_organization ON public.pga_events(organization_id,at);

-- Invoker rights. Both runtime logins can already read these columns.
CREATE OR REPLACE FUNCTION public.pga_attribute_event()
RETURNS trigger LANGUAGE plpgsql SET search_path=pg_catalog,pg_temp AS $$
BEGIN
  SELECT t."organizationId",
    CASE WHEN NEW.action IN ('ready','export') THEN octet_length(p.image) END,
    CASE WHEN NEW.action='ready' THEN p.build_ms END
    INTO STRICT NEW.organization_id, NEW.payload_bytes, NEW.ready_ms
    FROM public.team t JOIN public.pga_projects p ON p.team=t.id
    WHERE t.id=NEW.team AND p.id=NEW.project;
  IF NEW.action IN ('ready','export') AND NEW.payload_bytes IS NULL THEN
    RAISE EXCEPTION 'Missing snapshot for metered event';
  END IF;
  IF NEW.action IN ('attempt-built','attempt-error') THEN
    IF NEW.attempt_key IS NULL OR NEW.attempt_ms IS NULL OR NEW.attempt_ms<0
       OR NEW.attempt_key !~ '^[0-9]+:[0-9]+$' THEN
      RAISE EXCEPTION 'Missing worker attempt measurements';
    END IF;
  ELSIF NEW.attempt_key IS NOT NULL OR NEW.attempt_ms IS NOT NULL THEN
    RAISE EXCEPTION 'Unexpected worker attempt measurements';
  END IF;
  RETURN NEW;
END $$;
REVOKE ALL ON FUNCTION public.pga_attribute_event() FROM PUBLIC;
CREATE OR REPLACE TRIGGER pga_attribute_event BEFORE INSERT ON public.pga_events
FOR EACH ROW EXECUTE FUNCTION public.pga_attribute_event();
GRANT INSERT(attempt_key,attempt_ms) ON public.pga_events TO pgarbor_worker;
COMMIT;
