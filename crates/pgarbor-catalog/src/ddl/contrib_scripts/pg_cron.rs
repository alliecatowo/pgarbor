//! Objects of the `pg_cron` extension (`pg_cron--1.6.sql`).

use super::super::contrib::{f, Script, FnAttrs};

/// Version index 0 = `"1.6"`.
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[f(
        "pg_cron_validate_schedule",
        &[("text", "schedule", b'i')],
        "text",
        "pg_cron_validate_schedule", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' })],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];

/// Follow-up SQL installing schema `cron`, tables `cron.job` & `cron.job_run_details`,
/// and `cron.schedule`, `cron.unschedule`, `cron.alter_job`.
pub(crate) static SQL: &[&str] = &[
    "CREATE SCHEMA IF NOT EXISTS cron",
    "CREATE SEQUENCE IF NOT EXISTS cron.jobid_seq",
    "CREATE SEQUENCE IF NOT EXISTS cron.runid_seq",
    "CREATE TABLE IF NOT EXISTS cron.job (
        jobid bigint PRIMARY KEY DEFAULT nextval('cron.jobid_seq'),
        schedule text NOT NULL,
        command text NOT NULL,
        nodename text NOT NULL DEFAULT 'localhost',
        nodeport integer NOT NULL DEFAULT 5432,
        database text NOT NULL DEFAULT current_database(),
        username text NOT NULL DEFAULT current_user,
        active boolean NOT NULL DEFAULT true,
        jobname text UNIQUE
    )",
    "CREATE TABLE IF NOT EXISTS cron.job_run_details (
        jobid bigint,
        runid bigint PRIMARY KEY DEFAULT nextval('cron.runid_seq'),
        job_pid integer,
        database text,
        username text,
        command text,
        status text,
        return_message text,
        start_time timestamptz,
        end_time timestamptz
    )",
    "CREATE OR REPLACE FUNCTION cron.schedule(
        schedule text,
        command text
    ) RETURNS bigint
    LANGUAGE sql
    AS $$
        INSERT INTO cron.job (schedule, command)
        VALUES (@extschema@.pg_cron_validate_schedule(schedule), command)
        RETURNING jobid
    $$",
    "CREATE OR REPLACE FUNCTION cron.schedule(
        job_name text,
        schedule text,
        command text
    ) RETURNS bigint
    LANGUAGE sql
    AS $$
        INSERT INTO cron.job (jobname, schedule, command)
        VALUES (job_name, @extschema@.pg_cron_validate_schedule(schedule), command)
        ON CONFLICT (jobname) DO UPDATE
        SET schedule = EXCLUDED.schedule,
            command = EXCLUDED.command,
            active = true
        RETURNING jobid
    $$",
    "CREATE OR REPLACE FUNCTION cron.unschedule(
        job_id bigint
    ) RETURNS boolean
    LANGUAGE sql
    AS $$
        WITH deleted AS (
            DELETE FROM cron.job WHERE jobid = job_id RETURNING jobid
        )
        SELECT EXISTS (SELECT 1 FROM deleted)
    $$",
    "CREATE OR REPLACE FUNCTION cron.unschedule(
        job_name text
    ) RETURNS boolean
    LANGUAGE sql
    AS $$
        WITH deleted AS (
            DELETE FROM cron.job WHERE jobname = job_name RETURNING jobid
        )
        SELECT EXISTS (SELECT 1 FROM deleted)
    $$",
    "CREATE OR REPLACE FUNCTION cron.alter_job(
        job_id bigint,
        schedule text DEFAULT NULL,
        command text DEFAULT NULL,
        database text DEFAULT NULL,
        username text DEFAULT NULL,
        active boolean DEFAULT NULL
    ) RETURNS void
    LANGUAGE sql
    AS $$
        UPDATE cron.job j
        SET schedule = CASE WHEN alter_job.schedule IS NULL THEN j.schedule ELSE @extschema@.pg_cron_validate_schedule(alter_job.schedule) END,
            command = COALESCE(alter_job.command, j.command),
            database = COALESCE(alter_job.database, j.database),
            username = COALESCE(alter_job.username, j.username),
            active = COALESCE(alter_job.active, j.active)
        WHERE j.jobid = alter_job.job_id
    $$",
];
