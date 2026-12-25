-- Dedicated control database. Provision both runtime logins separately.
-- Run as the non-superuser migration owner of public and graphile_worker.
BEGIN;
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
GRANT USAGE ON SCHEMA public TO pgarbor_web, pgarbor_worker;
GRANT SELECT,INSERT,UPDATE,DELETE ON public."user",public.session,public.account,
  public.verification,public."rateLimit",public.organization,public.member,
  public.team,public."teamMember",public.invitation TO pgarbor_web;

GRANT SELECT ON public.pga_projects TO pgarbor_web, pgarbor_worker;
GRANT INSERT(id,team,name,creator,template,source) ON public.pga_projects TO pgarbor_web;
-- PostgreSQL requires an updatable column for SELECT FOR SHARE.
GRANT UPDATE(name) ON public.pga_projects TO pgarbor_web;
GRANT UPDATE(status,image,build_ms,finished_at) ON public.pga_projects TO pgarbor_worker;
GRANT SELECT ON public.pga_events TO pgarbor_web;
GRANT INSERT(team,project,actor,action) ON public.pga_events TO pgarbor_web, pgarbor_worker;
GRANT SELECT,INSERT,DELETE,UPDATE(expires) ON public.pga_reviews TO pgarbor_web;
GRANT SELECT(team,project,expires),DELETE ON public.pga_reviews TO pgarbor_worker;
GRANT SELECT,INSERT ON public.pga_review_deliveries TO pgarbor_web;
GRANT SELECT(received_at),DELETE ON public.pga_review_deliveries TO pgarbor_worker;
GRANT SELECT(id,"organizationId") ON public.team TO pgarbor_worker;
GRANT SELECT("userId","teamId") ON public."teamMember" TO pgarbor_worker;
GRANT SELECT("userId","organizationId",role) ON public.member TO pgarbor_worker;

-- Lock current grants during completion without granting directory writes.
CREATE OR REPLACE FUNCTION public.pga_locked_grant(text,text,text)
RETURNS TABLE(role text) LANGUAGE sql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, pg_temp AS $$
  SELECT m.role::text FROM public.team t
  JOIN public."teamMember" tm ON tm."teamId"=t.id
  JOIN public.member m ON m."userId"=tm."userId" AND m."organizationId"=t."organizationId"
  WHERE t.id=$1 AND t."organizationId"=$2 AND tm."userId"=$3
  FOR UPDATE OF t FOR SHARE OF tm,m
$$;
REVOKE ALL ON FUNCTION public.pga_locked_grant(text,text,text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.pga_locked_grant(text,text,text) TO pgarbor_worker,pgarbor_web;

-- The web process may submit one fixed task for a queued project.
CREATE OR REPLACE FUNCTION public.pga_enqueue_project(uuid)
RETURNS void LANGUAGE sql VOLATILE SECURITY DEFINER
SET search_path = pg_catalog, pg_temp AS $$
  SELECT graphile_worker.add_job('provision',json_build_object('id',id::text),max_attempts:=3)
  FROM public.pga_projects WHERE id=$1 AND status='queued'
$$;
REVOKE ALL ON FUNCTION public.pga_enqueue_project(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.pga_enqueue_project(uuid) TO pgarbor_web;

-- Graphile Worker 0.18.1 enables row security on its queue tables.
REVOKE ALL ON SCHEMA graphile_worker FROM PUBLIC;
GRANT USAGE ON SCHEMA graphile_worker TO pgarbor_worker;
GRANT SELECT ON graphile_worker.migrations TO pgarbor_worker;
GRANT USAGE,SELECT ON ALL SEQUENCES IN SCHEMA graphile_worker TO pgarbor_worker;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA graphile_worker TO pgarbor_worker;
DO $$
DECLARE relation text;
BEGIN
  FOREACH relation IN ARRAY ARRAY['_private_jobs','_private_job_queues','_private_tasks','_private_known_crontabs']
  LOOP
    EXECUTE format('GRANT SELECT,INSERT,UPDATE,DELETE ON graphile_worker.%I TO pgarbor_worker',relation);
    EXECUTE format('DROP POLICY IF EXISTS pga_consumer ON graphile_worker.%I',relation);
    EXECUTE format('CREATE POLICY pga_consumer ON graphile_worker.%I TO pgarbor_worker USING (true) WITH CHECK (true)',relation);
  END LOOP;
END $$;
COMMIT;
