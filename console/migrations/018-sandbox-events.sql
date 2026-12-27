-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
BEGIN;
CREATE TABLE IF NOT EXISTS public.pga_sandbox_events (
  event_id text PRIMARY KEY,
  organization text NOT NULL REFERENCES public.organization(id) ON DELETE CASCADE,
  binding text NOT NULL CHECK (length(binding)=64),
  created_at timestamptz NOT NULL,
  received_at timestamptz NOT NULL DEFAULT statement_timestamp(),
  action text NOT NULL CHECK (action IN ('created','updated','deleted')),
  plan text NOT NULL CHECK (plan IN ('builder','team')),
  term text NOT NULL CHECK (term IN ('month','year')),
  status text NOT NULL CHECK (status IN ('incomplete','incomplete_expired','trialing','active','past_due','canceled','unpaid','paused')),
  cancel_at_period_end boolean NOT NULL
);
CREATE INDEX IF NOT EXISTS pga_sandbox_history
  ON public.pga_sandbox_events(organization,binding,created_at DESC,received_at DESC,event_id);
REVOKE ALL ON public.pga_sandbox_events FROM PUBLIC, pgarbor_web, pgarbor_worker;
GRANT SELECT, INSERT(event_id,organization,binding,created_at,action,plan,term,status,cancel_at_period_end)
  ON public.pga_sandbox_events TO pgarbor_web;
COMMIT;
