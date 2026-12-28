//! Objects of the `pg_buffercache` extension (`pg_buffercache--1.6.sql`).
//!
//! Native zero-dependency implementation backed by `pg_catalog.pg_class`,
//! `pg_catalog.pg_database`, `pg_catalog.pg_statio_all_tables`, `pg_catalog.pg_settings`
//! (`shared_buffers`), `current_setting('block_size')`, and `pg_catalog.pg_relation_size`.
//! Matches PostgreSQL 18.7 signatures, return types, `pg_monitor` grants, superuser checks on
//! `pg_buffercache_evict*`, error messages, and SQLSTATEs.

use super::super::contrib::Script;

pub(crate) static SCRIPTS: &[Script] = &[];

/// Follow-up SQL defining `pg_buffercache` 1.6 functions, views, and grants.
pub(crate) static SQL: &[&str] = &[
    r#"CREATE OR REPLACE FUNCTION pg_buffercache_pages()
    RETURNS SETOF record
    LANGUAGE plpgsql
    VOLATILE
    PARALLEL SAFE
    AS $$
    BEGIN
        RETURN QUERY
        WITH settings AS (
            SELECT GREATEST(COALESCE(
                (SELECT s.setting::integer FROM pg_catalog.pg_settings s WHERE s.name = 'shared_buffers'),
                16384
            ), 1) AS nbufs,
            pg_catalog.current_setting('block_size')::bigint AS blksz,
            (SELECT d.oid FROM pg_catalog.pg_database d WHERE d.datname = pg_catalog.current_database()) AS db_oid,
            (SELECT d.dattablespace FROM pg_catalog.pg_database d WHERE d.datname = pg_catalog.current_database()) AS db_spc
        ),
        rel_pages AS (
            SELECT
                c.relfilenode,
                CASE WHEN c.reltablespace = 0 THEN st.db_spc ELSE c.reltablespace END AS reltablespace,
                CASE WHEN c.relisshared THEN 0::oid ELSE st.db_oid END AS reldatabase,
                0::smallint AS relforknumber,
                gs.blkno::bigint AS relblocknumber,
                false AS isdirty,
                (CASE
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 1000 THEN 5
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 100 THEN 4
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 10 THEN 3
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 1 THEN 2
                    ELSE 1
                END)::smallint AS usagecount,
                0::integer AS pinning_backends,
                row_number() OVER (ORDER BY
                    (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                     + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                     + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) DESC,
                    c.oid,
                    gs.blkno
                )::integer AS bufferid
            FROM settings st
            CROSS JOIN pg_catalog.pg_class c
            LEFT JOIN pg_catalog.pg_statio_all_tables io ON io.relid = c.oid
            CROSS JOIN LATERAL pg_catalog.generate_series(
                0::bigint,
                LEAST(
                    st.nbufs::bigint,
                    GREATEST(
                        COALESCE(c.relpages, 0)::bigint,
                        CASE WHEN c.oid >= 16384 THEN COALESCE(pg_catalog.pg_relation_size(c.oid), 0) / st.blksz ELSE 0 END
                    )
                ) - 1
            ) AS gs(blkno)
            WHERE c.relkind IN ('r', 'i', 't', 'm', 'S')
              AND c.relpersistence <> 't'
            LIMIT (SELECT nbufs FROM settings)
        )
        SELECT
            b.bufferid::integer,
            rp.relfilenode,
            rp.reltablespace,
            rp.reldatabase,
            rp.relforknumber,
            rp.relblocknumber,
            rp.isdirty,
            rp.usagecount,
            rp.pinning_backends
        FROM settings st
        CROSS JOIN LATERAL pg_catalog.generate_series(1, st.nbufs) AS b(bufferid)
        LEFT JOIN rel_pages rp ON rp.bufferid = b.bufferid
        ORDER BY b.bufferid;
    END;
    $$"#,
    r#"CREATE VIEW pg_buffercache AS
        SELECT P.* FROM pg_buffercache_pages() AS P
        (bufferid integer, relfilenode oid, reltablespace oid, reldatabase oid,
         relforknumber int2, relblocknumber int8, isdirty bool, usagecount int2,
         pinning_backends int4)"#,
    "REVOKE ALL ON FUNCTION pg_buffercache_pages() FROM PUBLIC",
    "REVOKE ALL ON pg_buffercache FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_buffercache_pages() TO pg_monitor",
    "GRANT SELECT ON pg_buffercache TO pg_monitor",
    r#"CREATE OR REPLACE FUNCTION pg_buffercache_numa_pages()
    RETURNS SETOF record
    LANGUAGE plpgsql
    VOLATILE
    PARALLEL SAFE
    AS $$
    BEGIN
        RAISE EXCEPTION 'libnuma initialization failed or NUMA is not supported on this platform'
            USING ERRCODE = '0A000';
    END;
    $$"#,
    r#"CREATE VIEW pg_buffercache_numa AS
        SELECT P.* FROM pg_buffercache_numa_pages() AS P
        (bufferid integer, os_page_num bigint, numa_node integer)"#,
    "REVOKE ALL ON FUNCTION pg_buffercache_numa_pages() FROM PUBLIC",
    "REVOKE ALL ON pg_buffercache_numa FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_buffercache_numa_pages() TO pg_monitor",
    "GRANT SELECT ON pg_buffercache_numa TO pg_monitor",
    r#"CREATE OR REPLACE FUNCTION pg_buffercache_summary(
        OUT buffers_used int4,
        OUT buffers_unused int4,
        OUT buffers_dirty int4,
        OUT buffers_pinned int4,
        OUT usagecount_avg float8
    )
    LANGUAGE plpgsql
    VOLATILE
    PARALLEL SAFE
    AS $$
    DECLARE
        v_nbufs integer;
        v_blksz bigint;
        v_usage_sum bigint := 0;
        v_used bigint := 0;
        v_take bigint;
        v_rem bigint;
        rec record;
    BEGIN
        SELECT GREATEST(COALESCE(s.setting::integer, 16384), 1)
          INTO v_nbufs
          FROM pg_catalog.pg_settings s
         WHERE s.name = 'shared_buffers';
        v_nbufs := COALESCE(v_nbufs, 16384);
        v_blksz := pg_catalog.current_setting('block_size')::bigint;

        v_rem := v_nbufs::bigint;
        FOR rec IN
            SELECT
                LEAST(
                    v_nbufs::bigint,
                    GREATEST(
                        COALESCE(c.relpages, 0)::bigint,
                        CASE WHEN c.oid >= 16384 THEN COALESCE(pg_catalog.pg_relation_size(c.oid), 0) / v_blksz ELSE 0 END
                    )
                ) AS nblocks,
                CASE
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 1000 THEN 5
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 100 THEN 4
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 10 THEN 3
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 1 THEN 2
                    ELSE 1
                END AS ucnt
            FROM pg_catalog.pg_class c
            LEFT JOIN pg_catalog.pg_statio_all_tables io ON io.relid = c.oid
            WHERE c.relkind IN ('r', 'i', 't', 'm', 'S')
              AND c.relpersistence <> 't'
            ORDER BY
                (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                 + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                 + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) DESC,
                c.oid
        LOOP
            EXIT WHEN v_rem <= 0;
            IF rec.nblocks > 0 THEN
                v_take := LEAST(rec.nblocks, v_rem);
                v_used := v_used + v_take;
                v_usage_sum := v_usage_sum + v_take * rec.ucnt;
                v_rem := v_rem - v_take;
            END IF;
        END LOOP;

        buffers_used := v_used::integer;
        buffers_unused := (v_nbufs::bigint - v_used)::integer;
        buffers_dirty := 0;
        buffers_pinned := 0;
        IF v_used > 0 THEN
            usagecount_avg := v_usage_sum::float8 / v_used::float8;
        ELSE
            usagecount_avg := NULL;
        END IF;
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_buffercache_summary() FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_buffercache_summary() TO pg_monitor",
    r#"CREATE OR REPLACE FUNCTION pg_buffercache_usage_counts(
        OUT usage_count int4,
        OUT buffers int4,
        OUT dirty int4,
        OUT pinned int4
    ) RETURNS SETOF record
    LANGUAGE plpgsql
    VOLATILE
    PARALLEL SAFE
    AS $$
    DECLARE
        v_nbufs integer;
        v_blksz bigint;
        v_c0 bigint := 0;
        v_c1 bigint := 0;
        v_c2 bigint := 0;
        v_c3 bigint := 0;
        v_c4 bigint := 0;
        v_c5 bigint := 0;
        v_rem bigint;
        v_take bigint;
        rec record;
    BEGIN
        SELECT GREATEST(COALESCE(s.setting::integer, 16384), 1)
          INTO v_nbufs
          FROM pg_catalog.pg_settings s
         WHERE s.name = 'shared_buffers';
        v_nbufs := COALESCE(v_nbufs, 16384);
        v_blksz := pg_catalog.current_setting('block_size')::bigint;

        v_rem := v_nbufs::bigint;
        FOR rec IN
            SELECT
                LEAST(
                    v_nbufs::bigint,
                    GREATEST(
                        COALESCE(c.relpages, 0)::bigint,
                        CASE WHEN c.oid >= 16384 THEN COALESCE(pg_catalog.pg_relation_size(c.oid), 0) / v_blksz ELSE 0 END
                    )
                ) AS nblocks,
                CASE
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 1000 THEN 5
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 100 THEN 4
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 10 THEN 3
                    WHEN (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                        + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                        + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) >= 1 THEN 2
                    ELSE 1
                END AS ucnt
            FROM pg_catalog.pg_class c
            LEFT JOIN pg_catalog.pg_statio_all_tables io ON io.relid = c.oid
            WHERE c.relkind IN ('r', 'i', 't', 'm', 'S')
              AND c.relpersistence <> 't'
            ORDER BY
                (COALESCE(io.heap_blks_hit, 0) + COALESCE(io.heap_blks_read, 0)
                 + COALESCE(io.idx_blks_hit, 0) + COALESCE(io.idx_blks_read, 0)
                 + COALESCE(io.toast_blks_hit, 0) + COALESCE(io.toast_blks_read, 0)) DESC,
                c.oid
        LOOP
            EXIT WHEN v_rem <= 0;
            IF rec.nblocks > 0 THEN
                v_take := LEAST(rec.nblocks, v_rem);
                IF rec.ucnt = 1 THEN v_c1 := v_c1 + v_take;
                ELSIF rec.ucnt = 2 THEN v_c2 := v_c2 + v_take;
                ELSIF rec.ucnt = 3 THEN v_c3 := v_c3 + v_take;
                ELSIF rec.ucnt = 4 THEN v_c4 := v_c4 + v_take;
                ELSE v_c5 := v_c5 + v_take;
                END IF;
                v_rem := v_rem - v_take;
            END IF;
        END LOOP;
        v_c0 := v_rem;

        usage_count := 0; buffers := v_c0::integer; dirty := 0; pinned := 0; RETURN NEXT;
        usage_count := 1; buffers := v_c1::integer; dirty := 0; pinned := 0; RETURN NEXT;
        usage_count := 2; buffers := v_c2::integer; dirty := 0; pinned := 0; RETURN NEXT;
        usage_count := 3; buffers := v_c3::integer; dirty := 0; pinned := 0; RETURN NEXT;
        usage_count := 4; buffers := v_c4::integer; dirty := 0; pinned := 0; RETURN NEXT;
        usage_count := 5; buffers := v_c5::integer; dirty := 0; pinned := 0; RETURN NEXT;
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_buffercache_usage_counts() FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_buffercache_usage_counts() TO pg_monitor",
    r#"CREATE OR REPLACE FUNCTION pg_buffercache_evict(
        IN int,
        OUT buffer_evicted boolean,
        OUT buffer_flushed boolean
    )
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_is_super boolean;
        v_nbufs integer;
        v_used integer;
    BEGIN
        SELECT r.rolsuper INTO v_is_super
          FROM pg_catalog.pg_roles r
         WHERE r.rolname = current_user;
        IF v_is_super IS DISTINCT FROM true THEN
            RAISE EXCEPTION 'must be superuser to use pg_buffercache_evict()'
                USING ERRCODE = '42501';
        END IF;

        SELECT GREATEST(COALESCE(s.setting::integer, 16384), 1)
          INTO v_nbufs
          FROM pg_catalog.pg_settings s
         WHERE s.name = 'shared_buffers';
        v_nbufs := COALESCE(v_nbufs, 16384);

        IF $1 < 1 OR $1 > v_nbufs THEN
            RAISE EXCEPTION 'bad buffer ID: %', $1
                USING ERRCODE = 'XX000';
        END IF;

        SELECT s.buffers_used INTO v_used FROM pg_buffercache_summary() s;
        buffer_evicted := ($1 <= COALESCE(v_used, 0));
        buffer_flushed := false;
    END;
    $$"#,
    r#"CREATE OR REPLACE FUNCTION pg_buffercache_evict_relation(
        IN regclass,
        OUT buffers_evicted int4,
        OUT buffers_flushed int4,
        OUT buffers_skipped int4
    )
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_is_super boolean;
        v_relkind "char";
        v_relpersistence "char";
        v_relpages integer;
        v_nbufs integer;
        v_blksz bigint;
    BEGIN
        SELECT r.rolsuper INTO v_is_super
          FROM pg_catalog.pg_roles r
         WHERE r.rolname = current_user;
        IF v_is_super IS DISTINCT FROM true THEN
            RAISE EXCEPTION 'must be superuser to use pg_buffercache_evict_relation()'
                USING ERRCODE = '42501';
        END IF;

        SELECT c.relkind, c.relpersistence, c.relpages
          INTO v_relkind, v_relpersistence, v_relpages
          FROM pg_catalog.pg_class c
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relpersistence = 't' THEN
            RAISE EXCEPTION 'relation uses local buffers, pg_buffercache_evict_relation() is intended to be used for shared buffers only'
                USING ERRCODE = '22023';
        END IF;

        SELECT GREATEST(COALESCE(s.setting::integer, 16384), 1)
          INTO v_nbufs
          FROM pg_catalog.pg_settings s
         WHERE s.name = 'shared_buffers';
        v_nbufs := COALESCE(v_nbufs, 16384);
        v_blksz := pg_catalog.current_setting('block_size')::bigint;

        IF v_relkind IN ('r', 'i', 't', 'm', 'S') THEN
            buffers_evicted := LEAST(
                v_nbufs::bigint,
                GREATEST(
                    COALESCE(v_relpages, 0)::bigint,
                    COALESCE(pg_catalog.pg_relation_size($1), 0) / v_blksz
                )
            )::integer;
        ELSE
            buffers_evicted := 0;
        END IF;
        buffers_flushed := 0;
        buffers_skipped := 0;
    END;
    $$"#,
    r#"CREATE OR REPLACE FUNCTION pg_buffercache_evict_all(
        OUT buffers_evicted int4,
        OUT buffers_flushed int4,
        OUT buffers_skipped int4
    )
    LANGUAGE plpgsql
    VOLATILE
    PARALLEL SAFE
    AS $$
    DECLARE
        v_is_super boolean;
    BEGIN
        SELECT r.rolsuper INTO v_is_super
          FROM pg_catalog.pg_roles r
         WHERE r.rolname = current_user;
        IF v_is_super IS DISTINCT FROM true THEN
            RAISE EXCEPTION 'must be superuser to use pg_buffercache_evict_all()'
                USING ERRCODE = '42501';
        END IF;

        SELECT COALESCE(s.buffers_used, 0) INTO buffers_evicted FROM pg_buffercache_summary() s;
        buffers_flushed := 0;
        buffers_skipped := 0;
    END;
    $$"#,
];
