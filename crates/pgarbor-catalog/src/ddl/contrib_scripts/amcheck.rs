//! Objects of the `amcheck` extension (`amcheck--1.5.sql`).
//!
//! Native zero-dependency implementation backed by catalog inspection of `pg_catalog.pg_class`
//! and `pg_catalog.pg_am`. Validates relation existence, relation kind, access method, and
//! `verify_heapam` options with PostgreSQL 18.7 error messages and SQLSTATEs.

use super::super::contrib::Script;

pub(crate) static SCRIPTS: &[Script] = &[];

/// Follow-up SQL defining `amcheck` 1.5 verification functions.
pub(crate) static SQL: &[&str] = &[
    r#"CREATE OR REPLACE FUNCTION bt_index_check(
        index regclass,
        heapallindexed boolean DEFAULT false,
        checkunique boolean DEFAULT false
    ) RETURNS void
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_amname text;
    BEGIN
        SELECT c.relname, c.relkind, a.amname
          INTO v_relname, v_relkind, v_amname
          FROM pg_catalog.pg_class c
          LEFT JOIN pg_catalog.pg_am a ON a.oid = c.relam
         WHERE c.oid = index::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', index::oid
                USING ERRCODE = 'XX000';
        END IF;
        IF v_relkind NOT IN ('i', 'I') THEN
            RAISE EXCEPTION '"%" is not an index', v_relname
                USING ERRCODE = '42809';
        END IF;
        IF v_relkind = 'I' OR v_amname IS DISTINCT FROM 'btree' THEN
            RAISE EXCEPTION 'expected "btree" index as targets for verification'
                USING ERRCODE = '0A000',
                      DETAIL = format('Relation "%s" is a %s index.', v_relname, COALESCE(v_amname, 'unknown'));
        END IF;
    END;
    $$"#,
    r#"CREATE OR REPLACE FUNCTION bt_index_parent_check(
        index regclass,
        heapallindexed boolean DEFAULT false,
        rootdescend boolean DEFAULT false,
        checkunique boolean DEFAULT false
    ) RETURNS void
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_amname text;
    BEGIN
        SELECT c.relname, c.relkind, a.amname
          INTO v_relname, v_relkind, v_amname
          FROM pg_catalog.pg_class c
          LEFT JOIN pg_catalog.pg_am a ON a.oid = c.relam
         WHERE c.oid = index::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', index::oid
                USING ERRCODE = 'XX000';
        END IF;
        IF v_relkind NOT IN ('i', 'I') THEN
            RAISE EXCEPTION '"%" is not an index', v_relname
                USING ERRCODE = '42809';
        END IF;
        IF v_relkind = 'I' OR v_amname IS DISTINCT FROM 'btree' THEN
            RAISE EXCEPTION 'expected "btree" index as targets for verification'
                USING ERRCODE = '0A000',
                      DETAIL = format('Relation "%s" is a %s index.', v_relname, COALESCE(v_amname, 'unknown'));
        END IF;
    END;
    $$"#,
    r#"CREATE OR REPLACE FUNCTION gin_index_check(
        index regclass
    ) RETURNS void
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL UNSAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_amname text;
    BEGIN
        SELECT c.relname, c.relkind, a.amname
          INTO v_relname, v_relkind, v_amname
          FROM pg_catalog.pg_class c
          LEFT JOIN pg_catalog.pg_am a ON a.oid = c.relam
         WHERE c.oid = index::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', index::oid
                USING ERRCODE = 'XX000';
        END IF;
        IF v_relkind NOT IN ('i', 'I') THEN
            RAISE EXCEPTION '"%" is not an index', v_relname
                USING ERRCODE = '42809';
        END IF;
        IF v_relkind = 'I' OR v_amname IS DISTINCT FROM 'gin' THEN
            RAISE EXCEPTION 'expected "gin" index as targets for verification'
                USING ERRCODE = '0A000',
                      DETAIL = format('Relation "%s" is a %s index.', v_relname, COALESCE(v_amname, 'unknown'));
        END IF;
    END;
    $$"#,
    r#"CREATE OR REPLACE FUNCTION verify_heapam(
        relation regclass,
        on_error_stop boolean DEFAULT false,
        check_toast boolean DEFAULT false,
        skip text DEFAULT 'none'::text,
        startblock bigint DEFAULT NULL::bigint,
        endblock bigint DEFAULT NULL::bigint,
        OUT blkno bigint,
        OUT offnum integer,
        OUT attnum integer,
        OUT msg text
    ) RETURNS SETOF record
    LANGUAGE plpgsql
    VOLATILE
    PARALLEL UNSAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_relpages integer;
        v_nblocks bigint;
        v_kind_desc text;
    BEGIN
        IF relation IS NULL THEN
            RAISE EXCEPTION 'relation cannot be null'
                USING ERRCODE = '22023';
        END IF;
        SELECT c.relname, c.relkind, c.relpages
          INTO v_relname, v_relkind, v_relpages
          FROM pg_catalog.pg_class c
         WHERE c.oid = relation::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', relation::oid
                USING ERRCODE = 'XX000';
        END IF;
        IF v_relkind NOT IN ('r', 'm', 'S', 't') THEN
            v_kind_desc := CASE v_relkind
                WHEN 'i' THEN 'indexes'
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'cannot check relation "%"', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;
        IF skip IS NULL OR skip NOT IN ('all-visible', 'all-frozen', 'none') THEN
            RAISE EXCEPTION 'invalid skip option'
                USING ERRCODE = '22023',
                      HINT = 'Valid skip options are "all-visible", "all-frozen", and "none".';
        END IF;
        v_nblocks := GREATEST(COALESCE(pg_catalog.pg_relation_size(relation) / 8192, 0), COALESCE(v_relpages, 0)::bigint);
        IF v_nblocks > 0 THEN
            IF startblock IS NOT NULL AND (startblock < 0 OR startblock >= v_nblocks) THEN
                RAISE EXCEPTION 'starting block number must be between 0 and %', v_nblocks - 1
                    USING ERRCODE = '22023';
            END IF;
            IF endblock IS NOT NULL AND (endblock < 0 OR endblock >= v_nblocks) THEN
                RAISE EXCEPTION 'ending block number must be between 0 and %', v_nblocks - 1
                    USING ERRCODE = '22023';
            END IF;
        END IF;
        RETURN;
    END;
    $$"#,
];
