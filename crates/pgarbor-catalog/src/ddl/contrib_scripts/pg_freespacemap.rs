//! Objects of the `pg_freespacemap` extension (`pg_freespacemap--1.2.sql` / `--1.3.sql`).
//!
//! Native zero-dependency implementation backed by `pg_catalog.pg_class`,
//! `pg_catalog.pg_attribute`, `pg_catalog.pg_relation_size`, `pg_catalog.pg_stat_get_live_tuples`,
//! `pg_catalog.pg_stat_get_dead_tuples`, and `current_setting('block_size')`. Matches PostgreSQL
//! 18.7 signatures, return types, `pg_stat_scan_tables` grants, error messages, and SQLSTATEs.

use super::super::contrib::Script;

pub(crate) static SCRIPTS: &[Script] = &[];

/// Follow-up SQL defining `pg_freespacemap` functions and `pg_stat_scan_tables` grants.
pub(crate) static SQL: &[&str] = &[
    r#"CREATE OR REPLACE FUNCTION pg_freespace(
        regclass,
        bigint
    ) RETURNS int2
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_relpages integer;
        v_reloptions text[];
        v_kind_desc text;
        v_blksz bigint;
        v_nblocks bigint;
        v_usable bigint;
        v_fillfactor bigint;
        v_opt text;
        v_live bigint;
        v_dead bigint;
        v_total bigint;
        v_avg_width bigint;
        v_used_total bigint;
        v_target_used bigint;
        v_free bigint;
    BEGIN
        SELECT c.relname, c.relkind, c.relpages, c.reloptions
          INTO v_relname, v_relkind, v_relpages, v_reloptions
          FROM pg_catalog.pg_class c
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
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

        IF $2 < 0 OR $2 > 4294967294 THEN
            RAISE EXCEPTION 'invalid block number'
                USING ERRCODE = '22023';
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        v_nblocks := GREATEST(
            COALESCE(pg_catalog.pg_relation_size($1), 0) / v_blksz,
            COALESCE(v_relpages, 0)::bigint
        );

        IF $2 >= v_nblocks THEN
            RETURN 0::int2;
        END IF;

        IF v_relkind = 'i' THEN
            v_usable := GREATEST(v_blksz - 40, 0);
            v_fillfactor := 90;
        ELSE
            v_usable := GREATEST(v_blksz - 24, 0);
            v_fillfactor := 100;
        END IF;

        IF v_reloptions IS NOT NULL THEN
            FOREACH v_opt IN ARRAY v_reloptions LOOP
                IF v_opt LIKE 'fillfactor=%' THEN
                    v_fillfactor := LEAST(GREATEST(pg_catalog.substr(v_opt, 12)::bigint, 10), 100);
                END IF;
            END LOOP;
        END IF;

        IF v_relkind = 'S' THEN
            v_free := GREATEST(v_usable - 64, 0);
        ELSIF v_relkind = 'i' THEN
            IF $2 = 0 THEN
                -- Index metapage has no insertable free space in the FSM.
                RETURN 0::int2;
            END IF;
            v_target_used := (v_usable * v_fillfactor) / 100;
            v_free := GREATEST(v_usable - v_target_used, 0);
        ELSE
            v_live := GREATEST(COALESCE(pg_catalog.pg_stat_get_live_tuples($1::oid), 0), 0);
            v_dead := GREATEST(COALESCE(pg_catalog.pg_stat_get_dead_tuples($1::oid), 0), 0);
            v_total := v_live + v_dead;

            IF v_total = 0 THEN
                v_free := v_usable;
            ELSE
                SELECT COALESCE(SUM(CASE WHEN attlen > 0 THEN attlen::bigint ELSE 16 END), 0) + 28
                  INTO v_avg_width
                  FROM pg_catalog.pg_attribute
                 WHERE attrelid = $1::oid
                   AND attnum > 0
                   AND NOT attisdropped;
                v_avg_width := GREATEST(COALESCE(v_avg_width, 28), 28);
                v_used_total := v_total * v_avg_width;
                IF $2 < v_nblocks - 1 THEN
                    v_target_used := LEAST(
                        (v_usable * v_fillfactor) / 100,
                        GREATEST(v_used_total / v_nblocks, 0)
                    );
                    v_free := GREATEST(v_usable - v_target_used, 0);
                ELSE
                    v_target_used := GREATEST(v_used_total - (v_nblocks - 1) * LEAST((v_usable * v_fillfactor) / 100, v_used_total / v_nblocks), 0);
                    v_free := GREATEST(v_usable - LEAST(v_usable, v_target_used), 0);
                END IF;
            END IF;
        END IF;

        -- Quantize down to PostgreSQL FSM 32-byte step categories.
        v_free := (v_free / 32) * 32;
        RETURN LEAST(GREATEST(v_free, 0), 32767)::int2;
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_freespace(regclass, bigint) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_freespace(regclass, bigint) TO pg_stat_scan_tables",
    r#"CREATE OR REPLACE FUNCTION pg_freespace(
        rel regclass,
        OUT blkno bigint,
        OUT avail int2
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
        v_kind_desc text;
        v_blksz bigint;
        v_nblocks bigint;
    BEGIN
        SELECT c.relname, c.relkind, c.relpages
          INTO v_relname, v_relkind, v_relpages
          FROM pg_catalog.pg_class c
         WHERE c.oid = rel::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', rel::oid
                USING ERRCODE = 'XX000';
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
        v_nblocks := GREATEST(
            COALESCE(pg_catalog.pg_relation_size(rel), 0) / v_blksz,
            COALESCE(v_relpages, 0)::bigint
        );

        IF v_nblocks <= 0 THEN
            RETURN;
        END IF;

        RETURN QUERY
        SELECT gs.blkno::bigint, @extschema@.pg_freespace(rel, gs.blkno::bigint)
          FROM pg_catalog.generate_series(0::bigint, v_nblocks - 1) AS gs(blkno);
    END;
    $$"#,
    "REVOKE ALL ON FUNCTION pg_freespace(regclass) FROM PUBLIC",
    "GRANT EXECUTE ON FUNCTION pg_freespace(regclass) TO pg_stat_scan_tables",
];
