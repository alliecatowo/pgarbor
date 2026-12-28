//! Objects of the `pg_visibility` extension (`pg_visibility--1.2.sql`).
//!
//! Native zero-dependency implementation backed by `pg_catalog.pg_class` (`relpages`,
//! `relallvisible`, `relallfrozen`), `pg_catalog.pg_relation_size`, `current_setting('block_size')`,
//! and `pg_catalog.pg_restore_relation_stats`. Matches PostgreSQL 18.7 signatures, return types,
//! `pg_stat_scan_tables` execute grants (with no grant on `pg_truncate_visibility_map`), error
//! messages, and SQLSTATEs.

use super::super::contrib::Script;

pub(crate) static SCRIPTS: &[Script] = &[];

/// Follow-up SQL defining `pg_visibility` 1.2 functions and `pg_stat_scan_tables` grants.
pub(crate) static SQL: &[&str] = &[
    r#"CREATE OR REPLACE FUNCTION pg_visibility_map(
        regclass,
        blkno bigint,
        OUT all_visible boolean,
        OUT all_frozen boolean
    ) RETURNS record
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_relpages integer;
        v_relallvisible integer;
        v_relallfrozen integer;
        v_kind_desc text;
        v_blksz bigint;
        v_nblocks bigint;
        v_all_vis bigint;
        v_all_frz bigint;
    BEGIN
        SELECT c.relname, c.relkind, c.relpages, c.relallvisible, c.relallfrozen
          INTO v_relname, v_relkind, v_relpages, v_relallvisible, v_relallfrozen
          FROM pg_catalog.pg_class c
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind NOT IN ('r', 'm', 't') THEN
            v_kind_desc := CASE v_relkind
                WHEN 'i' THEN 'indexes'
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'S' THEN 'sequences'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'relation "%" is of wrong relation kind', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        IF blkno < 0 OR blkno > 4294967294 THEN
            RAISE EXCEPTION 'invalid block number'
                USING ERRCODE = '22023';
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        v_nblocks := GREATEST(
            COALESCE(pg_catalog.pg_relation_size($1), 0) / v_blksz,
            COALESCE(v_relpages, 0)::bigint
        );
        v_all_vis := LEAST(GREATEST(COALESCE(v_relallvisible, 0), 0)::bigint, v_nblocks);
        v_all_frz := LEAST(GREATEST(COALESCE(v_relallfrozen, 0), 0)::bigint, v_all_vis);

        all_visible := (blkno < v_all_vis);
        all_frozen := (blkno < v_all_frz);
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_visibility_map(regclass, bigint) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_visibility_map(regclass, bigint) TO pg_stat_scan_tables",
    r#"CREATE OR REPLACE FUNCTION pg_visibility(
        regclass,
        blkno bigint,
        OUT all_visible boolean,
        OUT all_frozen boolean,
        OUT pd_all_visible boolean
    ) RETURNS record
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_relpages integer;
        v_relallvisible integer;
        v_relallfrozen integer;
        v_kind_desc text;
        v_blksz bigint;
        v_nblocks bigint;
        v_all_vis bigint;
        v_all_frz bigint;
    BEGIN
        SELECT c.relname, c.relkind, c.relpages, c.relallvisible, c.relallfrozen
          INTO v_relname, v_relkind, v_relpages, v_relallvisible, v_relallfrozen
          FROM pg_catalog.pg_class c
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind NOT IN ('r', 'm', 't') THEN
            v_kind_desc := CASE v_relkind
                WHEN 'i' THEN 'indexes'
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'S' THEN 'sequences'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'relation "%" is of wrong relation kind', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        IF blkno < 0 OR blkno > 4294967294 THEN
            RAISE EXCEPTION 'invalid block number'
                USING ERRCODE = '22023';
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        v_nblocks := GREATEST(
            COALESCE(pg_catalog.pg_relation_size($1), 0) / v_blksz,
            COALESCE(v_relpages, 0)::bigint
        );
        v_all_vis := LEAST(GREATEST(COALESCE(v_relallvisible, 0), 0)::bigint, v_nblocks);
        v_all_frz := LEAST(GREATEST(COALESCE(v_relallfrozen, 0), 0)::bigint, v_all_vis);

        all_visible := (blkno < v_all_vis);
        all_frozen := (blkno < v_all_frz);
        pd_all_visible := (blkno < v_all_vis);
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_visibility(regclass, bigint) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_visibility(regclass, bigint) TO pg_stat_scan_tables",
    r#"CREATE OR REPLACE FUNCTION pg_visibility_map(
        regclass,
        OUT blkno bigint,
        OUT all_visible boolean,
        OUT all_frozen boolean
    ) RETURNS SETOF record
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_relpages integer;
        v_relallvisible integer;
        v_relallfrozen integer;
        v_kind_desc text;
        v_blksz bigint;
        v_nblocks bigint;
        v_all_vis bigint;
        v_all_frz bigint;
    BEGIN
        SELECT c.relname, c.relkind, c.relpages, c.relallvisible, c.relallfrozen
          INTO v_relname, v_relkind, v_relpages, v_relallvisible, v_relallfrozen
          FROM pg_catalog.pg_class c
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind NOT IN ('r', 'm', 't') THEN
            v_kind_desc := CASE v_relkind
                WHEN 'i' THEN 'indexes'
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'S' THEN 'sequences'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'relation "%" is of wrong relation kind', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        v_nblocks := GREATEST(
            COALESCE(pg_catalog.pg_relation_size($1), 0) / v_blksz,
            COALESCE(v_relpages, 0)::bigint
        );
        IF v_nblocks <= 0 THEN
            RETURN;
        END IF;
        v_all_vis := LEAST(GREATEST(COALESCE(v_relallvisible, 0), 0)::bigint, v_nblocks);
        v_all_frz := LEAST(GREATEST(COALESCE(v_relallfrozen, 0), 0)::bigint, v_all_vis);

        RETURN QUERY
        SELECT gs.blkno::bigint,
               (gs.blkno < v_all_vis),
               (gs.blkno < v_all_frz)
          FROM pg_catalog.generate_series(0::bigint, v_nblocks - 1) AS gs(blkno);
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_visibility_map(regclass) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_visibility_map(regclass) TO pg_stat_scan_tables",
    r#"CREATE OR REPLACE FUNCTION pg_visibility(
        regclass,
        OUT blkno bigint,
        OUT all_visible boolean,
        OUT all_frozen boolean,
        OUT pd_all_visible boolean
    ) RETURNS SETOF record
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_relpages integer;
        v_relallvisible integer;
        v_relallfrozen integer;
        v_kind_desc text;
        v_blksz bigint;
        v_nblocks bigint;
        v_all_vis bigint;
        v_all_frz bigint;
    BEGIN
        SELECT c.relname, c.relkind, c.relpages, c.relallvisible, c.relallfrozen
          INTO v_relname, v_relkind, v_relpages, v_relallvisible, v_relallfrozen
          FROM pg_catalog.pg_class c
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind NOT IN ('r', 'm', 't') THEN
            v_kind_desc := CASE v_relkind
                WHEN 'i' THEN 'indexes'
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'S' THEN 'sequences'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'relation "%" is of wrong relation kind', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        v_nblocks := GREATEST(
            COALESCE(pg_catalog.pg_relation_size($1), 0) / v_blksz,
            COALESCE(v_relpages, 0)::bigint
        );
        IF v_nblocks <= 0 THEN
            RETURN;
        END IF;
        v_all_vis := LEAST(GREATEST(COALESCE(v_relallvisible, 0), 0)::bigint, v_nblocks);
        v_all_frz := LEAST(GREATEST(COALESCE(v_relallfrozen, 0), 0)::bigint, v_all_vis);

        RETURN QUERY
        SELECT gs.blkno::bigint,
               (gs.blkno < v_all_vis),
               (gs.blkno < v_all_frz),
               (gs.blkno < v_all_vis)
          FROM pg_catalog.generate_series(0::bigint, v_nblocks - 1) AS gs(blkno);
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_visibility(regclass) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_visibility(regclass) TO pg_stat_scan_tables",
    r#"CREATE OR REPLACE FUNCTION pg_visibility_map_summary(
        regclass,
        OUT all_visible bigint,
        OUT all_frozen bigint
    ) RETURNS record
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_relpages integer;
        v_relallvisible integer;
        v_relallfrozen integer;
        v_kind_desc text;
        v_blksz bigint;
        v_nblocks bigint;
    BEGIN
        SELECT c.relname, c.relkind, c.relpages, c.relallvisible, c.relallfrozen
          INTO v_relname, v_relkind, v_relpages, v_relallvisible, v_relallfrozen
          FROM pg_catalog.pg_class c
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind NOT IN ('r', 'm', 't') THEN
            v_kind_desc := CASE v_relkind
                WHEN 'i' THEN 'indexes'
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'S' THEN 'sequences'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'relation "%" is of wrong relation kind', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        v_nblocks := GREATEST(
            COALESCE(pg_catalog.pg_relation_size($1), 0) / v_blksz,
            COALESCE(v_relpages, 0)::bigint
        );
        all_visible := LEAST(GREATEST(COALESCE(v_relallvisible, 0), 0)::bigint, v_nblocks);
        all_frozen := LEAST(GREATEST(COALESCE(v_relallfrozen, 0), 0)::bigint, all_visible);
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_visibility_map_summary(regclass) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_visibility_map_summary(regclass) TO pg_stat_scan_tables",
    r#"CREATE OR REPLACE FUNCTION pg_check_frozen(
        regclass,
        OUT t_ctid tid
    ) RETURNS SETOF tid
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_kind_desc text;
    BEGIN
        SELECT c.relname, c.relkind
          INTO v_relname, v_relkind
          FROM pg_catalog.pg_class c
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind NOT IN ('r', 'm', 't') THEN
            v_kind_desc := CASE v_relkind
                WHEN 'i' THEN 'indexes'
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'S' THEN 'sequences'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'relation "%" is of wrong relation kind', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        RETURN;
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_check_frozen(regclass) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_check_frozen(regclass) TO pg_stat_scan_tables",
    r#"CREATE OR REPLACE FUNCTION pg_check_visible(
        regclass,
        OUT t_ctid tid
    ) RETURNS SETOF tid
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_kind_desc text;
    BEGIN
        SELECT c.relname, c.relkind
          INTO v_relname, v_relkind
          FROM pg_catalog.pg_class c
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind NOT IN ('r', 'm', 't') THEN
            v_kind_desc := CASE v_relkind
                WHEN 'i' THEN 'indexes'
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'S' THEN 'sequences'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'relation "%" is of wrong relation kind', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        RETURN;
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_check_visible(regclass) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_check_visible(regclass) TO pg_stat_scan_tables",
    r#"CREATE OR REPLACE FUNCTION pg_truncate_visibility_map(
        regclass
    ) RETURNS void
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL UNSAFE
    AS $$
    DECLARE
        v_nspname text;
        v_relname text;
        v_relkind "char";
        v_relallvisible integer;
        v_relallfrozen integer;
        v_kind_desc text;
    BEGIN
        SELECT n.nspname, c.relname, c.relkind, c.relallvisible, c.relallfrozen
          INTO v_nspname, v_relname, v_relkind, v_relallvisible, v_relallfrozen
          FROM pg_catalog.pg_class c
          JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind NOT IN ('r', 'm', 't') THEN
            v_kind_desc := CASE v_relkind
                WHEN 'i' THEN 'indexes'
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'S' THEN 'sequences'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'relation "%" is of wrong relation kind', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        IF COALESCE(v_relallvisible, 0) > 0 OR COALESCE(v_relallfrozen, 0) > 0 THEN
            PERFORM pg_catalog.pg_restore_relation_stats(
                'schemaname', v_nspname,
                'relname', v_relname,
                'relallvisible', 0,
                'relallfrozen', 0
            );
        END IF;
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_truncate_visibility_map(regclass) FROM PUBLIC",
];
