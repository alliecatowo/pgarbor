//! Objects of the `pgstattuple` extension (`pgstattuple--1.5.sql`).
//!
//! Native zero-dependency implementation backed by catalog and runtime statistics from
//! `pg_catalog.pg_class`, `pg_catalog.pg_am`, `pg_catalog.pg_index`, `pg_catalog.pg_attribute`,
//! `pg_catalog.pg_relation_size`, `pg_catalog.pg_stat_get_live_tuples`, and
//! `pg_catalog.pg_stat_get_dead_tuples`. Matches PostgreSQL 18.7 function signatures, return
//! types, `pg_stat_scan_tables` execute grants, error messages, and SQLSTATEs.

use super::super::contrib::Script;
#[path = "pgstattuple_idx.rs"]
mod pgstattuple_idx;

pub(crate) static SCRIPTS: &[Script] = &[];

/// Follow-up SQL defining `pgstattuple` 1.5 functions and `pg_stat_scan_tables` grants.
pub(crate) static SQL: &[&str] = &[
    r#"CREATE OR REPLACE FUNCTION pgstattuple(
        IN reloid regclass,
        OUT table_len bigint,
        OUT tuple_count bigint,
        OUT tuple_len bigint,
        OUT tuple_percent float8,
        OUT dead_tuple_count bigint,
        OUT dead_tuple_len bigint,
        OUT dead_tuple_percent float8,
        OUT free_space bigint,
        OUT free_percent float8
    )
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_amname text;
        v_indisvalid boolean;
        v_indrelid oid;
        v_blksz bigint;
        v_pages bigint;
        v_usable bigint;
        v_live bigint;
        v_dead bigint;
        v_total bigint;
        v_avg_width bigint;
        v_live_raw numeric;
        v_dead_raw numeric;
        v_kind_desc text;
    BEGIN
        SELECT c.relname, c.relkind, a.amname
          INTO v_relname, v_relkind, v_amname
          FROM pg_catalog.pg_class c
          LEFT JOIN pg_catalog.pg_am a ON a.oid = c.relam
         WHERE c.oid = reloid::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', reloid::oid
                USING ERRCODE = 'XX000';
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;

        IF v_relkind IN ('r', 'm', 't', 'S') THEN
            table_len := COALESCE(pg_catalog.pg_relation_size(reloid), 0);
            v_pages := table_len / v_blksz;
            v_usable := GREATEST(table_len - v_pages * 24, 0);

            IF v_relkind = 'S' THEN
                tuple_count := 1;
                dead_tuple_count := 0;
                tuple_len := LEAST(v_usable, 64);
                dead_tuple_len := 0;
            ELSE
                v_live := GREATEST(COALESCE(pg_catalog.pg_stat_get_live_tuples(reloid::oid), 0), 0);
                v_dead := GREATEST(COALESCE(pg_catalog.pg_stat_get_dead_tuples(reloid::oid), 0), 0);
                v_total := v_live + v_dead;
                tuple_count := v_live;
                dead_tuple_count := v_dead;

                IF table_len = 0 OR v_total = 0 THEN
                    tuple_len := 0;
                    dead_tuple_len := 0;
                ELSE
                    SELECT COALESCE(SUM(CASE WHEN attlen > 0 THEN attlen::bigint ELSE 16 END), 0) + 28
                      INTO v_avg_width
                      FROM pg_catalog.pg_attribute
                     WHERE attrelid = reloid::oid
                       AND attnum > 0
                       AND NOT attisdropped;
                    v_avg_width := GREATEST(COALESCE(v_avg_width, 28), 28);
                    v_live_raw := v_live::numeric * v_avg_width::numeric;
                    v_dead_raw := v_dead::numeric * v_avg_width::numeric;
                    IF v_live_raw + v_dead_raw > v_usable::numeric AND v_usable > 0 THEN
                        tuple_len := (v_usable::numeric * v_live::numeric / v_total::numeric)::bigint;
                        dead_tuple_len := LEAST(v_usable - tuple_len, (v_usable::numeric * v_dead::numeric / v_total::numeric)::bigint);
                    ELSE
                        tuple_len := LEAST(v_usable, v_live_raw::bigint);
                        dead_tuple_len := LEAST(v_usable - tuple_len, v_dead_raw::bigint);
                    END IF;
                END IF;
            END IF;

            free_space := GREATEST(v_usable - tuple_len - dead_tuple_len, 0);
        ELSIF v_relkind = 'i' THEN
            SELECT i.indisvalid, i.indrelid
              INTO v_indisvalid, v_indrelid
              FROM pg_catalog.pg_index i
             WHERE i.indexrelid = reloid::oid;
            IF v_indisvalid IS DISTINCT FROM true THEN
                RAISE EXCEPTION 'index "%" is not valid', v_relname
                    USING ERRCODE = '55000';
            END IF;
            IF v_amname NOT IN ('btree', 'hash', 'gist') THEN
                RAISE EXCEPTION 'index "%" (% index) is not supported', v_relname, COALESCE(v_amname, 'unknown')
                    USING ERRCODE = '0A000';
            END IF;

            table_len := COALESCE(pg_catalog.pg_relation_size(reloid), 0);
            v_pages := table_len / v_blksz;
            IF v_pages <= 1 THEN
                tuple_count := 0;
                tuple_len := 0;
                dead_tuple_count := 0;
                dead_tuple_len := 0;
                free_space := 0;
            ELSE
                v_usable := GREATEST((v_pages - 1) * (v_blksz - 40), 0);
                v_live := GREATEST(COALESCE(pg_catalog.pg_stat_get_live_tuples(v_indrelid), 0), 0);
                tuple_count := v_live;
                dead_tuple_count := 0;
                dead_tuple_len := 0;
                tuple_len := LEAST(v_usable, v_live * 16);
                free_space := GREATEST(v_usable - tuple_len, 0);
            END IF;
        ELSE
            v_kind_desc := CASE v_relkind
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'cannot get tuple-level statistics for relation "%"', v_relname
                USING ERRCODE = '0A000',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        IF table_len = 0 THEN
            tuple_percent := 0.0;
            dead_tuple_percent := 0.0;
            free_percent := 0.0;
        ELSE
            tuple_percent := round((100.0 * tuple_len::numeric / table_len::numeric), 2)::float8;
            dead_tuple_percent := round((100.0 * dead_tuple_len::numeric / table_len::numeric), 2)::float8;
            free_percent := round((100.0 * free_space::numeric / table_len::numeric), 2)::float8;
        END IF;
    END;
    $$"#,
    "REVOKE EXECUTE ON FUNCTION pgstattuple(regclass) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pgstattuple(regclass) TO pg_stat_scan_tables",
    r#"CREATE OR REPLACE FUNCTION pgstattuple(
        IN relname text,
        OUT table_len bigint,
        OUT tuple_count bigint,
        OUT tuple_len bigint,
        OUT tuple_percent float8,
        OUT dead_tuple_count bigint,
        OUT dead_tuple_len bigint,
        OUT dead_tuple_percent float8,
        OUT free_space bigint,
        OUT free_percent float8
    )
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_reloid regclass;
        v_relname text;
        v_relkind "char";
        v_amname text;
        v_indisvalid boolean;
        v_indrelid oid;
        v_blksz bigint;
        v_pages bigint;
        v_usable bigint;
        v_live bigint;
        v_dead bigint;
        v_total bigint;
        v_avg_width bigint;
        v_live_raw numeric;
        v_dead_raw numeric;
        v_kind_desc text;
    BEGIN
        v_reloid := relname::regclass;
        SELECT c.relname, c.relkind, a.amname
          INTO v_relname, v_relkind, v_amname
          FROM pg_catalog.pg_class c
          LEFT JOIN pg_catalog.pg_am a ON a.oid = c.relam
         WHERE c.oid = v_reloid::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', v_reloid::oid
                USING ERRCODE = 'XX000';
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;

        IF v_relkind IN ('r', 'm', 't', 'S') THEN
            table_len := COALESCE(pg_catalog.pg_relation_size(v_reloid), 0);
            v_pages := table_len / v_blksz;
            v_usable := GREATEST(table_len - v_pages * 24, 0);

            IF v_relkind = 'S' THEN
                tuple_count := 1;
                dead_tuple_count := 0;
                tuple_len := LEAST(v_usable, 64);
                dead_tuple_len := 0;
            ELSE
                v_live := GREATEST(COALESCE(pg_catalog.pg_stat_get_live_tuples(v_reloid::oid), 0), 0);
                v_dead := GREATEST(COALESCE(pg_catalog.pg_stat_get_dead_tuples(v_reloid::oid), 0), 0);
                v_total := v_live + v_dead;
                tuple_count := v_live;
                dead_tuple_count := v_dead;

                IF table_len = 0 OR v_total = 0 THEN
                    tuple_len := 0;
                    dead_tuple_len := 0;
                ELSE
                    SELECT COALESCE(SUM(CASE WHEN attlen > 0 THEN attlen::bigint ELSE 16 END), 0) + 28
                      INTO v_avg_width
                      FROM pg_catalog.pg_attribute
                     WHERE attrelid = v_reloid::oid
                       AND attnum > 0
                       AND NOT attisdropped;
                    v_avg_width := GREATEST(COALESCE(v_avg_width, 28), 28);
                    v_live_raw := v_live::numeric * v_avg_width::numeric;
                    v_dead_raw := v_dead::numeric * v_avg_width::numeric;
                    IF v_live_raw + v_dead_raw > v_usable::numeric AND v_usable > 0 THEN
                        tuple_len := (v_usable::numeric * v_live::numeric / v_total::numeric)::bigint;
                        dead_tuple_len := LEAST(v_usable - tuple_len, (v_usable::numeric * v_dead::numeric / v_total::numeric)::bigint);
                    ELSE
                        tuple_len := LEAST(v_usable, v_live_raw::bigint);
                        dead_tuple_len := LEAST(v_usable - tuple_len, v_dead_raw::bigint);
                    END IF;
                END IF;
            END IF;

            free_space := GREATEST(v_usable - tuple_len - dead_tuple_len, 0);
        ELSIF v_relkind = 'i' THEN
            SELECT i.indisvalid, i.indrelid
              INTO v_indisvalid, v_indrelid
              FROM pg_catalog.pg_index i
             WHERE i.indexrelid = v_reloid::oid;
            IF v_indisvalid IS DISTINCT FROM true THEN
                RAISE EXCEPTION 'index "%" is not valid', v_relname
                    USING ERRCODE = '55000';
            END IF;
            IF v_amname NOT IN ('btree', 'hash', 'gist') THEN
                RAISE EXCEPTION 'index "%" (% index) is not supported', v_relname, COALESCE(v_amname, 'unknown')
                    USING ERRCODE = '0A000';
            END IF;

            table_len := COALESCE(pg_catalog.pg_relation_size(v_reloid), 0);
            v_pages := table_len / v_blksz;
            IF v_pages <= 1 THEN
                tuple_count := 0;
                tuple_len := 0;
                dead_tuple_count := 0;
                dead_tuple_len := 0;
                free_space := 0;
            ELSE
                v_usable := GREATEST((v_pages - 1) * (v_blksz - 40), 0);
                v_live := GREATEST(COALESCE(pg_catalog.pg_stat_get_live_tuples(v_indrelid), 0), 0);
                tuple_count := v_live;
                dead_tuple_count := 0;
                dead_tuple_len := 0;
                tuple_len := LEAST(v_usable, v_live * 16);
                free_space := GREATEST(v_usable - tuple_len, 0);
            END IF;
        ELSE
            v_kind_desc := CASE v_relkind
                WHEN 'I' THEN 'partitioned indexes'
                WHEN 'v' THEN 'views'
                WHEN 'p' THEN 'partitioned tables'
                WHEN 'c' THEN 'composite types'
                WHEN 'f' THEN 'foreign tables'
                ELSE 'this relation kind'
            END;
            RAISE EXCEPTION 'cannot get tuple-level statistics for relation "%"', v_relname
                USING ERRCODE = '0A000',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        IF table_len = 0 THEN
            tuple_percent := 0.0;
            dead_tuple_percent := 0.0;
            free_percent := 0.0;
        ELSE
            tuple_percent := round((100.0 * tuple_len::numeric / table_len::numeric), 2)::float8;
            dead_tuple_percent := round((100.0 * dead_tuple_len::numeric / table_len::numeric), 2)::float8;
            free_percent := round((100.0 * free_space::numeric / table_len::numeric), 2)::float8;
        END IF;
    END;
    $$"#,
    "REVOKE EXECUTE ON FUNCTION pgstattuple(text) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pgstattuple(text) TO pg_stat_scan_tables",
    r#"CREATE OR REPLACE FUNCTION pgstattuple_approx(
        IN reloid regclass,
        OUT table_len bigint,
        OUT scanned_percent float8,
        OUT approx_tuple_count bigint,
        OUT approx_tuple_len bigint,
        OUT approx_tuple_percent float8,
        OUT dead_tuple_count bigint,
        OUT dead_tuple_len bigint,
        OUT dead_tuple_percent float8,
        OUT approx_free_space bigint,
        OUT approx_free_percent float8
    )
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_relallvisible integer;
        v_blksz bigint;
        v_pages bigint;
        v_scanned bigint;
        v_usable bigint;
        v_live bigint;
        v_dead bigint;
        v_total bigint;
        v_avg_width bigint;
        v_live_raw numeric;
        v_dead_raw numeric;
        v_kind_desc text;
    BEGIN
        SELECT c.relname, c.relkind, c.relallvisible
          INTO v_relname, v_relkind, v_relallvisible
          FROM pg_catalog.pg_class c
         WHERE c.oid = reloid::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', reloid::oid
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
                USING ERRCODE = '0A000',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        table_len := COALESCE(pg_catalog.pg_relation_size(reloid), 0);
        v_pages := table_len / v_blksz;
        v_usable := GREATEST(table_len - v_pages * 24, 0);

        v_live := GREATEST(COALESCE(pg_catalog.pg_stat_get_live_tuples(reloid::oid), 0), 0);
        v_dead := GREATEST(COALESCE(pg_catalog.pg_stat_get_dead_tuples(reloid::oid), 0), 0);
        v_total := v_live + v_dead;
        approx_tuple_count := v_live;
        dead_tuple_count := v_dead;

        IF table_len = 0 OR v_total = 0 THEN
            approx_tuple_len := 0;
            dead_tuple_len := 0;
        ELSE
            SELECT COALESCE(SUM(CASE WHEN attlen > 0 THEN attlen::bigint ELSE 16 END), 0) + 28
              INTO v_avg_width
              FROM pg_catalog.pg_attribute
             WHERE attrelid = reloid::oid
               AND attnum > 0
               AND NOT attisdropped;
            v_avg_width := GREATEST(COALESCE(v_avg_width, 28), 28);
            v_live_raw := v_live::numeric * v_avg_width::numeric;
            v_dead_raw := v_dead::numeric * v_avg_width::numeric;
            IF v_live_raw + v_dead_raw > v_usable::numeric AND v_usable > 0 THEN
                approx_tuple_len := (v_usable::numeric * v_live::numeric / v_total::numeric)::bigint;
                dead_tuple_len := LEAST(v_usable - approx_tuple_len, (v_usable::numeric * v_dead::numeric / v_total::numeric)::bigint);
            ELSE
                approx_tuple_len := LEAST(v_usable, v_live_raw::bigint);
                dead_tuple_len := LEAST(v_usable - approx_tuple_len, v_dead_raw::bigint);
            END IF;
        END IF;

        approx_free_space := GREATEST(v_usable - approx_tuple_len - dead_tuple_len, 0);

        IF v_pages = 0 THEN
            scanned_percent := 0.0;
            approx_tuple_percent := 0.0;
            dead_tuple_percent := 0.0;
            approx_free_percent := 0.0;
        ELSE
            v_scanned := GREATEST(v_pages - LEAST(GREATEST(COALESCE(v_relallvisible, 0), 0)::bigint, v_pages), 0);
            scanned_percent := (100.0 * v_scanned::float8 / v_pages::float8);
            approx_tuple_percent := (100.0 * approx_tuple_len::float8 / table_len::float8);
            dead_tuple_percent := (100.0 * dead_tuple_len::float8 / table_len::float8);
            approx_free_percent := (100.0 * approx_free_space::float8 / table_len::float8);
        END IF;
    END;
    $$"#,
    "REVOKE EXECUTE ON FUNCTION pgstattuple_approx(regclass) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pgstattuple_approx(regclass) TO pg_stat_scan_tables",
    pgstattuple_idx::PGSTATINDEX_REGCLASS,
    pgstattuple_idx::PGSTATINDEX_REGCLASS_REVOKE,
    pgstattuple_idx::PGSTATINDEX_REGCLASS_GRANT,
    pgstattuple_idx::PGSTATINDEX_TEXT,
    pgstattuple_idx::PGSTATINDEX_TEXT_REVOKE,
    pgstattuple_idx::PGSTATINDEX_TEXT_GRANT,
    pgstattuple_idx::PGSTATGININDEX_REGCLASS,
    pgstattuple_idx::PGSTATGININDEX_REGCLASS_REVOKE,
    pgstattuple_idx::PGSTATGININDEX_REGCLASS_GRANT,
    pgstattuple_idx::PGSTATHASHINDEX_REGCLASS,
    pgstattuple_idx::PGSTATHASHINDEX_REGCLASS_REVOKE,
    pgstattuple_idx::PGSTATHASHINDEX_REGCLASS_GRANT,
    pgstattuple_idx::PG_RELPAGES_REGCLASS,
    pgstattuple_idx::PG_RELPAGES_REGCLASS_REVOKE,
    pgstattuple_idx::PG_RELPAGES_REGCLASS_GRANT,
    pgstattuple_idx::PG_RELPAGES_TEXT,
    pgstattuple_idx::PG_RELPAGES_TEXT_REVOKE,
    pgstattuple_idx::PG_RELPAGES_TEXT_GRANT,
];
