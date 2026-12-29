//! Objects of the `pg_net` extension (`pg_net--0.14.0.sql`).
//!
//! Queue-backed async HTTP API matching Supabase's `net` schema with zero network calls
//! inside SQL transactions.

use super::super::contrib::{f, Script};

/// Version index 0 = `"0.14.0"`.
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f(
            "pg_net_build_url",
            &[("text", "url", b'i'), ("text", "params_json", b'i')],
            "text",
            false,
            "pg_net_build_url",
            false,
            b'i',
            true,
            b's',
        ),
        f(
            "pg_net_validate_timeout",
            &[("int4", "timeout_ms", b'i')],
            "int4",
            false,
            "pg_net_validate_timeout",
            false,
            b'i',
            true,
            b's',
        ),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];

/// Follow-up SQL installing schema `net`, queue/response tables, and HTTP helper functions.
pub(crate) static SQL: &[&str] = &[
    "CREATE SCHEMA IF NOT EXISTS net",
    "CREATE SEQUENCE IF NOT EXISTS net.http_request_queue_id_seq",
    "CREATE TABLE IF NOT EXISTS net.http_request_queue (
        id bigint PRIMARY KEY DEFAULT nextval('net.http_request_queue_id_seq'),
        method text NOT NULL,
        url text NOT NULL,
        headers jsonb NOT NULL DEFAULT '{}'::jsonb,
        body bytea,
        timeout_milliseconds integer NOT NULL DEFAULT 5000
    )",
    "CREATE TABLE IF NOT EXISTS net._http_response (
        id bigint PRIMARY KEY,
        status_code integer,
        content_type text,
        headers jsonb,
        content text,
        timed_out boolean,
        error_msg text,
        created timestamptz NOT NULL DEFAULT now()
    )",
    "CREATE OR REPLACE FUNCTION net.http_get(
        url text,
        params jsonb DEFAULT '{}'::jsonb,
        headers jsonb DEFAULT '{}'::jsonb,
        timeout_milliseconds integer DEFAULT 5000
    ) RETURNS bigint
    LANGUAGE sql
    AS $$
        INSERT INTO net.http_request_queue (method, url, headers, body, timeout_milliseconds)
        VALUES (
            'GET',
            @extschema@.pg_net_build_url(http_get.url, COALESCE(http_get.params, '{}'::jsonb)::text),
            COALESCE(http_get.headers, '{}'::jsonb),
            NULL,
            @extschema@.pg_net_validate_timeout(COALESCE(http_get.timeout_milliseconds, 5000))
        )
        RETURNING id
    $$",
    "CREATE OR REPLACE FUNCTION net.http_post(
        url text,
        body jsonb DEFAULT '{}'::jsonb,
        params jsonb DEFAULT '{}'::jsonb,
        headers jsonb DEFAULT '{}'::jsonb,
        timeout_milliseconds integer DEFAULT 5000
    ) RETURNS bigint
    LANGUAGE sql
    AS $$
        INSERT INTO net.http_request_queue (method, url, headers, body, timeout_milliseconds)
        VALUES (
            'POST',
            @extschema@.pg_net_build_url(http_post.url, COALESCE(http_post.params, '{}'::jsonb)::text),
            COALESCE(http_post.headers, '{}'::jsonb),
            convert_to(COALESCE(http_post.body, '{}'::jsonb)::text, 'UTF8'),
            @extschema@.pg_net_validate_timeout(COALESCE(http_post.timeout_milliseconds, 5000))
        )
        RETURNING id
    $$",
    "CREATE OR REPLACE FUNCTION net.http_delete(
        url text,
        params jsonb DEFAULT '{}'::jsonb,
        headers jsonb DEFAULT '{}'::jsonb,
        timeout_milliseconds integer DEFAULT 5000
    ) RETURNS bigint
    LANGUAGE sql
    AS $$
        INSERT INTO net.http_request_queue (method, url, headers, body, timeout_milliseconds)
        VALUES (
            'DELETE',
            @extschema@.pg_net_build_url(http_delete.url, COALESCE(http_delete.params, '{}'::jsonb)::text),
            COALESCE(http_delete.headers, '{}'::jsonb),
            NULL,
            @extschema@.pg_net_validate_timeout(COALESCE(http_delete.timeout_milliseconds, 5000))
        )
        RETURNING id
    $$",
    "CREATE OR REPLACE FUNCTION net.http_collect_response(
        request_id bigint,
        async boolean DEFAULT true
    ) RETURNS TABLE (
        status text,
        message text,
        status_code integer,
        content_type text,
        headers jsonb,
        content text,
        timed_out boolean,
        error_msg text
    )
    LANGUAGE sql
    STABLE
    AS $$
        SELECT
            CASE
                WHEN r.id IS NOT NULL AND (COALESCE(r.timed_out, false) OR r.error_msg IS NOT NULL) THEN 'ERROR'
                WHEN r.id IS NOT NULL THEN 'SUCCESS'
                WHEN q.id IS NOT NULL THEN 'PENDING'
                ELSE 'ERROR'
            END AS status,
            CASE
                WHEN r.id IS NOT NULL AND (COALESCE(r.timed_out, false) OR r.error_msg IS NOT NULL) THEN COALESCE(r.error_msg, 'request timed out')
                WHEN r.id IS NOT NULL THEN 'ok'
                WHEN q.id IS NOT NULL THEN 'request is queued and awaiting worker execution'
                ELSE 'request not found'
            END AS message,
            r.status_code,
            r.content_type,
            r.headers,
            r.content,
            r.timed_out,
            CASE
                WHEN r.id IS NOT NULL THEN r.error_msg
                WHEN q.id IS NOT NULL THEN NULL
                ELSE 'request not found'
            END AS error_msg
        FROM (SELECT http_collect_response.request_id AS id) req
        LEFT JOIN net._http_response r ON r.id = req.id
        LEFT JOIN net.http_request_queue q ON q.id = req.id
    $$",
];
