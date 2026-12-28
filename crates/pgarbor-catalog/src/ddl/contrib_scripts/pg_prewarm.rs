//! Objects of the `pg_prewarm` extension (`pg_prewarm--1.2.sql`).
//!
//! Native zero-dependency implementation validating mode, fork, relation kind, privileges, and
//! block bounds with PostgreSQL 18.7 error messages and SQLSTATEs. Computes the real block count
//! from `pg_catalog.pg_relation_size(rel, fork) / current_setting('block_size')::bigint` clamped
//! to `[first_block, last_block]`, and touches table/materialized-view pages on `mode = 'buffer'`.

use super::super::contrib::Script;

pub(crate) static SCRIPTS: &[Script] = &[];

/// Follow-up SQL defining `pg_prewarm` 1.2 functions.
pub(crate) static SQL: &[&str] = &[
    r#"CREATE OR REPLACE FUNCTION pg_prewarm(
        regclass,
        mode text DEFAULT 'buffer'::text,
        fork text DEFAULT 'main'::text,
        first_block bigint DEFAULT NULL::bigint,
        last_block bigint DEFAULT NULL::bigint
    ) RETURNS bigint
    LANGUAGE plpgsql
    VOLATILE
    PARALLEL SAFE
    AS $$
    DECLARE
        v_reloid regclass := $1;
        v_mode text := $2;
        v_fork text := $3;
        v_first_arg bigint := $4;
        v_last_arg bigint := $5;
        v_nspname text;
        v_relname text;
        v_relkind "char";
        v_privoid oid;
        v_blksz bigint;
        v_nblocks bigint;
        v_first bigint;
        v_last bigint;
        v_kind_desc text;
        v_touched bigint;
    BEGIN
        IF v_reloid IS NULL THEN
            RAISE EXCEPTION 'relation cannot be null'
                USING ERRCODE = '22023';
        END IF;

        IF v_mode IS NULL THEN
            RAISE EXCEPTION 'prewarm type cannot be null'
                USING ERRCODE = '22023';
        END IF;

        IF v_mode NOT IN ('prefetch', 'read', 'buffer') THEN
            RAISE EXCEPTION 'invalid prewarm type'
                USING ERRCODE = '22023',
                      HINT = 'Valid prewarm types are "prefetch", "read", and "buffer".';
        END IF;

        IF v_fork IS NULL THEN
            RAISE EXCEPTION 'relation fork cannot be null'
                USING ERRCODE = '22023';
        END IF;

        IF v_fork NOT IN ('main', 'fsm', 'vm', 'init') THEN
            RAISE EXCEPTION 'invalid fork name'
                USING ERRCODE = '22023',
                      HINT = 'Valid fork names are "main", "fsm", "vm", and "init".';
        END IF;

        SELECT n.nspname, c.relname, c.relkind
          INTO v_nspname, v_relname, v_relkind
          FROM pg_catalog.pg_class c
          JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE c.oid = v_reloid::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', v_reloid::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind IN ('i', 'I') THEN
            SELECT i.indrelid
              INTO v_privoid
              FROM pg_catalog.pg_index i
             WHERE i.indexrelid = v_reloid::oid;
            IF NOT FOUND OR v_privoid IS NULL THEN
                RAISE EXCEPTION 'could not find parent table of index "%"', v_relname
                    USING ERRCODE = '42P01';
            END IF;
        ELSE
            v_privoid := v_reloid::oid;
        END IF;

        IF NOT pg_catalog.has_table_privilege(v_privoid, 'SELECT') THEN
            RAISE EXCEPTION 'permission denied for % %',
                CASE WHEN v_relkind IN ('i', 'I') THEN 'index'
                     WHEN v_relkind = 'S' THEN 'sequence'
                     WHEN v_relkind = 'v' THEN 'view'
                     WHEN v_relkind = 'm' THEN 'materialized view'
                     ELSE 'table'
                END,
                v_relname
                USING ERRCODE = '42501';
        END IF;

        IF v_relkind NOT IN ('r', 'i', 'S', 't', 'm') THEN
            v_kind_desc := CASE v_relkind
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'relation "%" does not have storage', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        v_nblocks := COALESCE(pg_catalog.pg_relation_size(v_reloid, v_fork), 0) / v_blksz;

        IF v_first_arg IS NOT NULL AND (v_first_arg < 0 OR v_first_arg >= v_nblocks) THEN
            RAISE EXCEPTION 'starting block number must be between 0 and %', v_nblocks - 1
                USING ERRCODE = '22023';
        END IF;

        IF v_last_arg IS NOT NULL AND (v_last_arg < 0 OR v_last_arg >= v_nblocks) THEN
            RAISE EXCEPTION 'ending block number must be between 0 and %', v_nblocks - 1
                USING ERRCODE = '22023';
        END IF;

        v_first := COALESCE(v_first_arg, 0);
        v_last := COALESCE(v_last_arg, v_nblocks - 1);

        IF v_first > v_last THEN
            RETURN 0;
        END IF;

        IF v_mode = 'buffer' AND v_fork = 'main' AND v_relkind IN ('r', 'm') THEN
            EXECUTE format('SELECT count(*) FROM %I.%I', v_nspname, v_relname) INTO v_touched;
        END IF;

        RETURN v_last - v_first + 1;
    END;
    $$"#,
    r#"CREATE OR REPLACE FUNCTION autoprewarm_start_worker()
    RETURNS void
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL UNSAFE
    AS $$
    BEGIN
        RAISE EXCEPTION 'autoprewarm is disabled'
            USING ERRCODE = '55000';
    END;
    $$"#,
    r#"CREATE OR REPLACE FUNCTION autoprewarm_dump_now()
    RETURNS bigint
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL UNSAFE
    AS $$
    BEGIN
        RAISE EXCEPTION 'autoprewarm_dump_now is not supported'
            USING ERRCODE = '0A000';
    END;
    $$"#,
];
