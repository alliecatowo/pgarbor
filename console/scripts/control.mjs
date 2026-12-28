// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { Pool } from "pg";
import { getMigrations } from "better-auth/db/migration";
import { validIssuer } from "../lib/identity.ts";
import { directory } from "../lib/directory.mjs";

class SetupError extends Error {}
const files = [
  "001-projects",
  "003-usage",
  "004-reviews",
  "005-review-deliveries",
  "006-runtime-roles",
  "007-review-migration",
  "008-ledger",
  "009-tenant",
  "010-team-capacity",
  "011-retry",
  "012-organization-access",
  "013-query-ledger",
  "014-fixture-access",
  "015-query-disconnects",
  "016-team-run-limits",
  "017-sql-failure-reasons",
  "018-sandbox-events",
  "019-owner-pauses",
];
async function control(mode) {
  if (
    !["plan", "apply", "verify", "bind", "capacity", "organization"].includes(
      mode,
    )
  )
    throw new SetupError(
      "Use plan, apply, verify, bind, capacity or organization",
    );
  const connectionString = process.env.PGARBOR_MIGRATION_URL;
  if (!connectionString) throw new SetupError("Set PGARBOR_MIGRATION_URL");
  const url = new URL(connectionString);
  if (
    !["postgres:", "postgresql:"].includes(url.protocol) ||
    !url.hostname ||
    (!["127.0.0.1", "[::1]", "localhost"].includes(url.hostname) &&
      url.searchParams.get("sslmode") !== "verify-full")
  )
    throw new SetupError(
      "Use a direct PostgreSQL URL with sslmode=verify-full outside loopback",
    );
  const db = new Pool({
    connectionString,
    connectionTimeoutMillis: 5000,
    max: 3,
  });
  try {
    const client = await db.connect();
    try {
      const {
        rows: [status],
      } = await client.query(`SELECT current_schema()='public' AS public_schema,
 NOT rolsuper AND NOT rolbypassrls AND current_user NOT IN ('pgarbor_web','pgarbor_worker') AS owner,
 (SELECT count(*)=2 FROM pg_roles r WHERE r.rolname IN ('pgarbor_web','pgarbor_worker')
 AND r.rolcanlogin AND NOT (r.rolsuper OR r.rolcreaterole OR r.rolcreatedb OR r.rolreplication OR r.rolbypassrls)
 AND NOT EXISTS (SELECT FROM pg_auth_members m WHERE m.member=r.oid)
 AND NOT has_database_privilege(r.oid,current_database(),'CREATE')
 AND NOT has_schema_privilege(r.oid,'public','CREATE')) AS runtime
 FROM pg_roles WHERE rolname=current_user`);
      if (!status.owner || !status.runtime || !status.public_schema)
        throw new SetupError(
          "Use a dedicated migration owner and two unprivileged runtime logins in a dedicated database with public as current schema",
        );
      if (
        !(
          await client.query(
            "SELECT pg_try_advisory_lock(51219488) AS acquired",
          )
        ).rows[0].acquired
      )
        throw new SetupError("Database migration already running");
      const plan = await getMigrations({
        database: db,
        plugins: [directory()],
        rateLimit: { enabled: true, storage: "database" },
      });
      if (plan.schemaProblems.length || plan.unsafeChanges.length)
        throw new SetupError(
          "Review Better Auth schema conflicts before applying",
        );
      const identity = await plan.compileMigrations();
      if (mode === "plan")
        console.log(
          identity,
          "\n-- Graphile Worker migrations via worker/start.mjs migrate",
        );
      if (mode === "apply") {
        await plan.runMigrations();
        execFileSync(process.execPath, ["worker/start.mjs", "migrate"], {
          env: { PATH: process.env.PATH, DATABASE_URL: connectionString },
          stdio: "pipe",
          timeout: 60000,
        });
      }
      if (
        ["verify", "bind", "capacity", "organization"].includes(mode) &&
        identity.trim() !== ";"
      )
        throw new SetupError("Better Auth migrations pending");
      if (mode === "plan" || mode === "apply")
        for (const name of files) {
          const sql = await readFile("migrations/" + name + ".sql", "utf8");
          if (mode === "plan") console.log(sql);
          else await client.query(sql);
        }
      if (mode === "plan") return;
      const {
        rows: [checks],
      } = await client.query(`SELECT
 has_table_privilege('pgarbor_web','public.pga_sandbox_events','SELECT')
 AND has_column_privilege('pgarbor_web','public.pga_sandbox_events','event_id','INSERT')
 AND NOT has_column_privilege('pgarbor_web','public.pga_sandbox_events','received_at','INSERT')
 AND NOT has_any_column_privilege('pgarbor_worker','public.pga_sandbox_events','SELECT,INSERT')
 AND NOT EXISTS (SELECT FROM unnest(ARRAY['pgarbor_web','pgarbor_worker']) r(name)
   WHERE has_any_column_privilege(r.name,'public.pga_sandbox_events','UPDATE')
   OR has_table_privilege(r.name,'public.pga_sandbox_events','DELETE,TRUNCATE')) AS sandbox,
 has_table_privilege('pgarbor_web','public.pga_run_limits','SELECT')
 AND has_column_privilege('pgarbor_web','public.pga_run_limits','monthly','INSERT')
 AND NOT has_column_privilege('pgarbor_web','public.pga_run_limits','at','INSERT')
 AND NOT has_any_column_privilege('pgarbor_worker','public.pga_run_limits','SELECT,INSERT')
 AND NOT EXISTS (SELECT FROM unnest(ARRAY['pgarbor_web','pgarbor_worker']) r(name)
   WHERE has_any_column_privilege(r.name,'public.pga_run_limits','UPDATE')
      OR has_table_privilege(r.name,'public.pga_run_limits','DELETE,TRUNCATE')) AS run_limits,
 has_column_privilege('pgarbor_web','public.pga_events','fixture_revision','INSERT')
 AND NOT has_column_privilege('pgarbor_worker','public.pga_events','fixture_revision','INSERT')
 AND EXISTS (SELECT FROM pg_index WHERE indexrelid='public.pga_fixture_revision'::regclass AND indisunique AND indisvalid)
 AND EXISTS (SELECT FROM pg_trigger WHERE tgrelid='public.pga_events'::regclass
   AND tgname='pga_fixture_transition' AND tgenabled IN ('O','A')) AS fixture_access,
 has_function_privilege('pgarbor_web','public.pga_project_paused(text)','EXECUTE')
 AND NOT has_function_privilege('pgarbor_worker','public.pga_project_paused(text)','EXECUTE')
 AND has_table_privilege('pgarbor_web','public.pga_owner_pauses','SELECT')
 AND has_column_privilege('pgarbor_web','public.pga_owner_pauses','paused','INSERT')
 AND NOT has_column_privilege('pgarbor_web','public.pga_owner_pauses','at','INSERT')
 AND NOT has_any_column_privilege('pgarbor_worker','public.pga_owner_pauses','SELECT,INSERT')
 AND NOT EXISTS (SELECT FROM unnest(ARRAY['pgarbor_web','pgarbor_worker']) r(name)
   WHERE has_any_column_privilege(r.name,'public.pga_owner_pauses','UPDATE')
      OR has_table_privilege(r.name,'public.pga_owner_pauses','DELETE,TRUNCATE')) AS owner_pauses,
 has_table_privilege('pgarbor_web','public.pga_export_windows','SELECT')
 AND NOT EXISTS (SELECT FROM unnest(ARRAY['pgarbor_web','pgarbor_worker']) r(name)
   WHERE has_any_column_privilege(r.name,'public.pga_access_events','SELECT,INSERT,UPDATE')
      OR has_any_column_privilege(r.name,'public.pga_export_windows','INSERT,UPDATE')
      OR has_table_privilege(r.name,'public.pga_export_windows','DELETE,TRUNCATE')
      OR has_table_privilege(r.name,'public.pga_access_events','DELETE,TRUNCATE')) AS windows,
 (SELECT max(id)=20 FROM graphile_worker.migrations)
 AND has_table_privilege('pgarbor_worker','graphile_worker._private_jobs','UPDATE')
 AND has_table_privilege('pgarbor_worker','graphile_worker._private_known_crontabs','INSERT') AS queue,
 has_function_privilege('pgarbor_web','public.pga_enqueue_project(uuid)','EXECUTE')
 AND has_table_privilege('pgarbor_web','public.session','SELECT')
 AND NOT has_schema_privilege('pgarbor_web','graphile_worker','USAGE')
 AND NOT has_column_privilege('pgarbor_web','public.pga_projects','image','UPDATE')
 AND NOT has_column_privilege('pgarbor_web','public.pga_projects','image','INSERT') AS web,
 has_schema_privilege('pgarbor_worker','graphile_worker','USAGE')
 AND has_column_privilege('pgarbor_worker','public.pga_projects','build_ms','UPDATE')
 AND has_function_privilege('pgarbor_worker','public.pga_locked_grant(text,text,text)','EXECUTE')
 AND NOT has_any_column_privilege('pgarbor_worker','public.session','SELECT')
 AND NOT has_any_column_privilege('pgarbor_worker','public.account','SELECT')
 AND NOT has_any_column_privilege('pgarbor_worker','public.verification','SELECT')
 AND NOT has_any_column_privilege('pgarbor_worker','public.member','INSERT')
 AND NOT has_any_column_privilege('pgarbor_worker','public.member','UPDATE')
 AND NOT has_table_privilege('pgarbor_worker','public.member','DELETE') AS worker,
 has_column_privilege('pgarbor_worker','public.pga_review_deliveries','received_at','SELECT')
 AND has_table_privilege('pgarbor_web','public.pga_reviews','INSERT')
 AND has_column_privilege('pgarbor_web','public.pga_reviews','migration_sql','SELECT')
 AND NOT has_column_privilege('pgarbor_worker','public.pga_reviews','migration_sql','SELECT')
 AND NOT has_table_privilege('pgarbor_web','public.pga_events','DELETE')
 AND NOT has_table_privilege('pgarbor_worker','public.pga_events','DELETE') AS lifecycle,
 EXISTS (SELECT FROM pg_trigger WHERE tgrelid='public.pga_events'::regclass
         AND tgname='pga_attribute_event' AND tgenabled IN ('O','A')
         AND tgfoid='public.pga_attribute_event()'::regprocedure)
 AND EXISTS (SELECT FROM pg_trigger WHERE tgrelid='public.pga_events'::regclass
   AND tgname='pga_check_query' AND tgfoid='public.pga_check_query_v2()'::regprocedure AND tgenabled IN ('O','A'))
 AND to_regclass('public.pga_query_outcome') IS NOT NULL
 AND EXISTS (SELECT FROM pg_constraint WHERE conrelid='public.pga_events'::regclass AND conname='pga_failure_kind' AND convalidated)
 AND has_column_privilege('pgarbor_web','public.pga_events','query_failure','INSERT')
 AND NOT has_column_privilege('pgarbor_worker','public.pga_events','query_failure','INSERT')
 AND has_column_privilege('pgarbor_web','public.pga_events','query_start','INSERT')
 AND has_column_privilege('pgarbor_web','public.pga_events','query_ms','INSERT')
 AND NOT has_column_privilege('pgarbor_worker','public.pga_events','query_ms','INSERT')
 AND has_column_privilege('pgarbor_worker','public.pga_events','attempt_ms','INSERT')
 AND NOT has_column_privilege('pgarbor_web','public.pga_events','attempt_ms','INSERT')
 AND NOT EXISTS (SELECT FROM unnest(ARRAY['pgarbor_web','pgarbor_worker']) AS r(name)
   WHERE has_any_column_privilege(r.name,'public.pga_events','UPDATE')
      OR has_table_privilege(r.name,'public.pga_events','TRUNCATE')
      OR has_table_privilege(r.name,'public.pga_events','TRIGGER')
      OR has_column_privilege(r.name,'public.pga_events','organization_id','INSERT')
      OR has_column_privilege(r.name,'public.pga_events','payload_bytes','INSERT')) AS ledger,
 has_table_privilege('pgarbor_web','public.pga_tenant','SELECT')
 AND NOT has_any_column_privilege('pgarbor_worker','public.pga_tenant','SELECT')
 AND NOT EXISTS (SELECT FROM unnest(ARRAY['pgarbor_web','pgarbor_worker']) AS r(name)
   WHERE has_any_column_privilege(r.name,'public.pga_tenant','UPDATE')
      OR has_any_column_privilege(r.name,'public.pga_tenant','INSERT')
      OR has_table_privilege(r.name,'public.pga_tenant','DELETE,TRUNCATE')) AS tenant,
 has_function_privilege('pgarbor_web','public.pga_activate(text,text,text,boolean)','EXECUTE')
 AND NOT has_function_privilege('pgarbor_worker','public.pga_activate(text,text,text,boolean)','EXECUTE')
 AND has_table_privilege('pgarbor_worker','public.pga_enabled_teams','SELECT')
 AND has_table_privilege('pgarbor_web','public.pga_enabled_teams','SELECT')
 AND NOT EXISTS (SELECT FROM unnest(ARRAY['pgarbor_web','pgarbor_worker']) r(name)
   CROSS JOIN unnest(ARRAY['public.pga_activations','public.pga_capacity','public.pga_enabled_teams','public.pga_capacity_events']) t(rel)
   WHERE has_any_column_privilege(r.name,t.rel,'UPDATE,INSERT')
      OR has_table_privilege(r.name,t.rel,'DELETE,TRUNCATE')) AS capacity,
 has_function_privilege('pgarbor_web','public.pga_retry(uuid,text,text,text,integer)','EXECUTE')
 AND NOT has_function_privilege('pgarbor_worker','public.pga_retry(uuid,text,text,text,integer)','EXECUTE')
 AND NOT has_column_privilege('pgarbor_web','public.pga_projects','status','UPDATE')
 AND has_column_privilege('pgarbor_worker','public.pga_events','generation','INSERT')
 AND NOT has_column_privilege('pgarbor_web','public.pga_events','generation','INSERT')
 AND NOT EXISTS (SELECT FROM unnest(ARRAY['pgarbor_web','pgarbor_worker']) r(name)
   WHERE has_column_privilege(r.name,'public.pga_projects','generation','UPDATE,INSERT')
      OR has_column_privilege(r.name,'public.pga_projects','retried_by','UPDATE,INSERT'))
 AND EXISTS (SELECT FROM pg_index WHERE indexrelid='public.pga_event_terminal'::regclass
   AND indisunique AND indisvalid AND indnkeyatts=2) AS retry`);
      const failures = Object.keys(checks).filter((key) => !checks[key]);
      if (failures.length)
        throw new SetupError(
          "Unexpected runtime permissions or schema in " + failures.join(", "),
        );
      if (mode === "organization" || mode === "capacity") {
        const [org, action] = process.argv.slice(3);
        if (
          mode === "organization" &&
          (process.argv.length !== 5 ||
            !org ||
            !["active", "export-only", "status"].includes(action))
        )
          throw new SetupError(
            "Use organization <organization ID> <active|export-only|status>",
          );
        await client.query("BEGIN ISOLATION LEVEL READ COMMITTED");
        await client.query("SET LOCAL lock_timeout = '10s'");
        // Wait for in-flight admission transactions, then read a fresh snapshot.
        if (
          !(
            await client.query(
              "SELECT FROM public.organization WHERE id=$1 FOR UPDATE",
              [org],
            )
          ).rowCount
        )
          throw new SetupError("Unknown organization");
        const paused = !!(
          await client.query(
            "SELECT FROM public.pga_export_windows WHERE organization=$1",
            [org],
          )
        ).rowCount;
        if (mode === "capacity" && paused)
          throw new SetupError("Organization is in export-only mode");
        if (mode === "organization") {
          const requested =
            action === "status" ? paused : action === "export-only";
          if (requested !== paused) {
            await client.query(
              requested
                ? "INSERT INTO public.pga_export_windows(organization) VALUES ($1)"
                : "DELETE FROM public.pga_export_windows WHERE organization=$1",
              [org],
            );
            await client.query(
              "INSERT INTO public.pga_access_events(organization,mode) VALUES ($1,$2)",
              [org, action],
            );
          }
          const {
            rows: [owner],
          } = await client.query(
            "SELECT paused FROM public.pga_owner_pauses WHERE organization=$1 ORDER BY revision DESC LIMIT 1",
            [org],
          );
          const sources = [
            owner?.paused && "owner",
            requested && "operator",
          ].filter(Boolean);
          await client.query("COMMIT");
          console.log(
            "Organization project access " +
              (sources.length
                ? "export-only (" + sources.join(" and ") + ")"
                : "active"),
          );
        }
      }
      if (mode === "capacity") {
        const [organization, slots] = process.argv.slice(3);
        if (
          process.argv.length !== 5 ||
          !organization ||
          !/^[0-5]$/.test(slots)
        )
          throw new SetupError(
            "Use capacity <organization ID> <0-5 team slots>",
          );
        await client.query(
          "INSERT INTO public.pga_capacity(organization,slots) VALUES ($1,0) ON CONFLICT DO NOTHING",
          [organization],
        );
        await client.query(
          "SELECT FROM public.pga_capacity WHERE organization=$1 FOR UPDATE",
          [organization],
        );
        const {
          rows: [{ used }],
        } = await client.query(
          "SELECT count(*)::int AS used FROM public.pga_activations WHERE organization=$1",
          [organization],
        );
        if (used > Number(slots))
          throw new SetupError(
            "Release empty team slots before reducing capacity",
          );
        await client.query(
          `WITH changed AS (
           UPDATE public.pga_capacity SET slots=$2 WHERE organization=$1 AND slots<>$2 RETURNING organization,slots
          ) INSERT INTO public.pga_capacity_events(organization,actor,action,slots)
            SELECT organization,current_user,'capacity',slots FROM changed`,
          [organization, slots],
        );
        await client.query("COMMIT");
        console.log("Team slots in use " + used + " / " + slots);
      }
      if (mode === "bind") {
        const [origin, issuer] = process.argv.slice(3);
        if (
          process.argv.length !== 5 ||
          !origin?.startsWith("https://") ||
          !URL.canParse(origin) ||
          new URL(origin).origin !== origin ||
          !validIssuer(issuer)
        )
          throw new SetupError(
            "Use bind <canonical HTTPS origin> <HTTPS issuer>",
          );
        await client.query(
          "INSERT INTO public.pga_tenant(origin,issuer) VALUES($1,$2) ON CONFLICT(singleton) DO NOTHING",
          [origin, issuer],
        );
        if (
          !(
            await client.query(
              "SELECT FROM public.pga_tenant WHERE origin=$1 AND issuer=$2",
              [origin, issuer],
            )
          ).rowCount
        )
          throw new SetupError(
            "Control database is already bound to a different tenant",
          );
        console.log("Tenant binding verified");
      }
      console.log("Control database runtime grants verified");
    } finally {
      client.release(true);
    }
  } finally {
    await db.end();
  }
}
control(process.argv[2]).catch((e) => {
  // Do not print connection details or external command output.
  console.error(
    "Control database:",
    e instanceof SetupError ? e.message : e.code || "migration failed",
  );
  process.exitCode = 1;
});
