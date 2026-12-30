//! Index statistics and `pg_relpages` SQL definitions for `pgstattuple` (`pgstattuple--1.5.sql`).

pub(super) const PGSTATINDEX_REGCLASS: &str = r#"CREATE OR REPLACE FUNCTION pgstatindex(
        IN relname regclass,
        OUT version integer,
        OUT tree_level integer,
        OUT index_size bigint,
        OUT root_block_no bigint,
        OUT internal_pages bigint,
        OUT leaf_pages bigint,
        OUT empty_pages bigint,
        OUT deleted_pages bigint,
        OUT avg_leaf_density float8,
        OUT leaf_fragmentation float8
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
        v_nblocks bigint;
        v_data_pages bigint;
        v_live bigint;
        v_max_avail bigint;
        v_used bigint;
    BEGIN
        SELECT c.relname, c.relkind, a.amname
          INTO v_relname, v_relkind, v_amname
          FROM pg_catalog.pg_class c
          LEFT JOIN pg_catalog.pg_am a ON a.oid = c.relam
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind <> 'i' OR v_amname IS DISTINCT FROM 'btree' THEN
            RAISE EXCEPTION 'relation "%" is not a btree index', v_relname
                USING ERRCODE = '42809';
        END IF;

        SELECT i.indisvalid, i.indrelid
          INTO v_indisvalid, v_indrelid
          FROM pg_catalog.pg_index i
         WHERE i.indexrelid = $1::oid;
        IF v_indisvalid IS DISTINCT FROM true THEN
            RAISE EXCEPTION 'index "%" is not valid', v_relname
                USING ERRCODE = '55000';
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        index_size := COALESCE(pg_catalog.pg_relation_size($1), 0);
        v_nblocks := index_size / v_blksz;
        IF v_nblocks < 1 THEN
            v_nblocks := 1;
            index_size := v_blksz;
        END IF;

        version := 4;
        empty_pages := 0;
        deleted_pages := 0;

        IF v_nblocks = 1 THEN
            tree_level := 0;
            root_block_no := 0;
            internal_pages := 0;
            leaf_pages := 0;
            avg_leaf_density := 'NaN'::float8;
            leaf_fragmentation := 'NaN'::float8;
        ELSE
            v_data_pages := v_nblocks - 1;
            IF v_data_pages = 1 THEN
                tree_level := 0;
                internal_pages := 0;
                leaf_pages := 1;
                root_block_no := 1;
            ELSIF v_data_pages <= 128 THEN
                tree_level := 1;
                internal_pages := 1;
                leaf_pages := v_data_pages - 1;
                root_block_no := 2;
            ELSE
                tree_level := 2;
                internal_pages := GREATEST(v_data_pages / 128, 2);
                leaf_pages := v_data_pages - internal_pages;
                root_block_no := 2;
            END IF;
            index_size := (1 + internal_pages + leaf_pages + empty_pages + deleted_pages) * v_blksz;
            v_live := GREATEST(COALESCE(pg_catalog.pg_stat_get_live_tuples(v_indrelid), 0), 0);
            v_max_avail := leaf_pages * (v_blksz - 40);
            v_used := LEAST(v_max_avail, v_live * 16);
            IF v_max_avail > 0 THEN
                avg_leaf_density := round((v_used::numeric * 100.0 / v_max_avail::numeric), 2)::float8;
            ELSE
                avg_leaf_density := 'NaN'::float8;
            END IF;
            leaf_fragmentation := 0.0;
        END IF;
    END;
    $$"#;
pub(super) const PGSTATINDEX_REGCLASS_REVOKE: &str = "REVOKE EXECUTE ON FUNCTION pgstatindex(regclass) FROM PUBLIC";
pub(super) const PGSTATINDEX_REGCLASS_GRANT: &str = "GRANT EXECUTE ON FUNCTION pgstatindex(regclass) TO pg_stat_scan_tables";
pub(super) const PGSTATINDEX_TEXT: &str = r#"CREATE OR REPLACE FUNCTION pgstatindex(
        IN relname text,
        OUT version integer,
        OUT tree_level integer,
        OUT index_size bigint,
        OUT root_block_no bigint,
        OUT internal_pages bigint,
        OUT leaf_pages bigint,
        OUT empty_pages bigint,
        OUT deleted_pages bigint,
        OUT avg_leaf_density float8,
        OUT leaf_fragmentation float8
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
        v_nblocks bigint;
        v_data_pages bigint;
        v_live bigint;
        v_max_avail bigint;
        v_used bigint;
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

        IF v_relkind <> 'i' OR v_amname IS DISTINCT FROM 'btree' THEN
            RAISE EXCEPTION 'relation "%" is not a btree index', v_relname
                USING ERRCODE = '42809';
        END IF;

        SELECT i.indisvalid, i.indrelid
          INTO v_indisvalid, v_indrelid
          FROM pg_catalog.pg_index i
         WHERE i.indexrelid = v_reloid::oid;
        IF v_indisvalid IS DISTINCT FROM true THEN
            RAISE EXCEPTION 'index "%" is not valid', v_relname
                USING ERRCODE = '55000';
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        index_size := COALESCE(pg_catalog.pg_relation_size(v_reloid), 0);
        v_nblocks := index_size / v_blksz;
        IF v_nblocks < 1 THEN
            v_nblocks := 1;
            index_size := v_blksz;
        END IF;

        version := 4;
        empty_pages := 0;
        deleted_pages := 0;

        IF v_nblocks = 1 THEN
            tree_level := 0;
            root_block_no := 0;
            internal_pages := 0;
            leaf_pages := 0;
            avg_leaf_density := 'NaN'::float8;
            leaf_fragmentation := 'NaN'::float8;
        ELSE
            v_data_pages := v_nblocks - 1;
            IF v_data_pages = 1 THEN
                tree_level := 0;
                internal_pages := 0;
                leaf_pages := 1;
                root_block_no := 1;
            ELSIF v_data_pages <= 128 THEN
                tree_level := 1;
                internal_pages := 1;
                leaf_pages := v_data_pages - 1;
                root_block_no := 2;
            ELSE
                tree_level := 2;
                internal_pages := GREATEST(v_data_pages / 128, 2);
                leaf_pages := v_data_pages - internal_pages;
                root_block_no := 2;
            END IF;
            index_size := (1 + internal_pages + leaf_pages + empty_pages + deleted_pages) * v_blksz;
            v_live := GREATEST(COALESCE(pg_catalog.pg_stat_get_live_tuples(v_indrelid), 0), 0);
            v_max_avail := leaf_pages * (v_blksz - 40);
            v_used := LEAST(v_max_avail, v_live * 16);
            IF v_max_avail > 0 THEN
                avg_leaf_density := round((v_used::numeric * 100.0 / v_max_avail::numeric), 2)::float8;
            ELSE
                avg_leaf_density := 'NaN'::float8;
            END IF;
            leaf_fragmentation := 0.0;
        END IF;
    END;
    $$"#;
pub(super) const PGSTATINDEX_TEXT_REVOKE: &str = "REVOKE EXECUTE ON FUNCTION pgstatindex(text) FROM PUBLIC";
pub(super) const PGSTATINDEX_TEXT_GRANT: &str = "GRANT EXECUTE ON FUNCTION pgstatindex(text) TO pg_stat_scan_tables";
pub(super) const PGSTATGININDEX_REGCLASS: &str = r#"CREATE OR REPLACE FUNCTION pgstatginindex(
        IN relname regclass,
        OUT version integer,
        OUT pending_pages integer,
        OUT pending_tuples bigint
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
    BEGIN
        SELECT c.relname, c.relkind, a.amname
          INTO v_relname, v_relkind, v_amname
          FROM pg_catalog.pg_class c
          LEFT JOIN pg_catalog.pg_am a ON a.oid = c.relam
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind <> 'i' OR v_amname IS DISTINCT FROM 'gin' THEN
            RAISE EXCEPTION 'relation "%" is not a GIN index', v_relname
                USING ERRCODE = '42809';
        END IF;

        SELECT i.indisvalid
          INTO v_indisvalid
          FROM pg_catalog.pg_index i
         WHERE i.indexrelid = $1::oid;
        IF v_indisvalid IS DISTINCT FROM true THEN
            RAISE EXCEPTION 'index "%" is not valid', v_relname
                USING ERRCODE = '55000';
        END IF;

        version := 2;
        pending_pages := 0;
        pending_tuples := 0;
    END;
    $$"#;
pub(super) const PGSTATGININDEX_REGCLASS_REVOKE: &str = "REVOKE EXECUTE ON FUNCTION pgstatginindex(regclass) FROM PUBLIC";
pub(super) const PGSTATGININDEX_REGCLASS_GRANT: &str = "GRANT EXECUTE ON FUNCTION pgstatginindex(regclass) TO pg_stat_scan_tables";
pub(super) const PGSTATHASHINDEX_REGCLASS: &str = r#"CREATE OR REPLACE FUNCTION pgstathashindex(
        IN relname regclass,
        OUT version integer,
        OUT bucket_pages bigint,
        OUT overflow_pages bigint,
        OUT bitmap_pages bigint,
        OUT unused_pages bigint,
        OUT live_items bigint,
        OUT dead_items bigint,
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
        v_nblocks bigint;
        v_space_per_page bigint;
        v_total_space bigint;
        v_used_space bigint;
        v_free_space bigint;
    BEGIN
        SELECT c.relname, c.relkind, a.amname
          INTO v_relname, v_relkind, v_amname
          FROM pg_catalog.pg_class c
          LEFT JOIN pg_catalog.pg_am a ON a.oid = c.relam
         WHERE c.oid = $1::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', $1::oid
                USING ERRCODE = 'XX000';
        END IF;

        IF v_relkind <> 'i' OR v_amname IS DISTINCT FROM 'hash' THEN
            RAISE EXCEPTION 'relation "%" is not a hash index', v_relname
                USING ERRCODE = '42809';
        END IF;

        SELECT i.indisvalid, i.indrelid
          INTO v_indisvalid, v_indrelid
          FROM pg_catalog.pg_index i
         WHERE i.indexrelid = $1::oid;
        IF v_indisvalid IS DISTINCT FROM true THEN
            RAISE EXCEPTION 'index "%" is not valid', v_relname
                USING ERRCODE = '55000';
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        v_nblocks := GREATEST(COALESCE(pg_catalog.pg_relation_size($1), 0) / v_blksz, 1);
        v_space_per_page := v_blksz - 40;

        version := 4;
        overflow_pages := 0;
        unused_pages := 0;
        dead_items := 0;
        IF v_nblocks <= 1 THEN
            bucket_pages := 0;
            bitmap_pages := 0;
            live_items := 0;
            free_percent := 0.0;
        ELSE
            IF v_nblocks >= 3 THEN
                bitmap_pages := 1;
                bucket_pages := v_nblocks - 2;
            ELSE
                bitmap_pages := 0;
                bucket_pages := v_nblocks - 1;
            END IF;
            live_items := GREATEST(COALESCE(pg_catalog.pg_stat_get_live_tuples(v_indrelid), 0), 0);
            v_total_space := bucket_pages * v_space_per_page;
            IF v_total_space = 0 THEN
                free_percent := 0.0;
            ELSE
                v_used_space := LEAST(v_total_space, live_items * 16);
                v_free_space := v_total_space - v_used_space;
                free_percent := (100.0 * v_free_space::float8 / v_total_space::float8);
            END IF;
        END IF;
    END;
    $$"#;
pub(super) const PGSTATHASHINDEX_REGCLASS_REVOKE: &str = "REVOKE EXECUTE ON FUNCTION pgstathashindex(regclass) FROM PUBLIC";
pub(super) const PGSTATHASHINDEX_REGCLASS_GRANT: &str = "GRANT EXECUTE ON FUNCTION pgstathashindex(regclass) TO pg_stat_scan_tables";
pub(super) const PG_RELPAGES_REGCLASS: &str = r#"CREATE OR REPLACE FUNCTION pg_relpages(
        IN relname regclass
    ) RETURNS bigint
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_relname text;
        v_relkind "char";
        v_kind_desc text;
        v_blksz bigint;
    BEGIN
        SELECT c.relname, c.relkind
          INTO v_relname, v_relkind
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
            RAISE EXCEPTION 'cannot get page count of relation "%"', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        RETURN COALESCE(pg_catalog.pg_relation_size($1), 0) / v_blksz;
    END;
    $$"#;
pub(super) const PG_RELPAGES_REGCLASS_REVOKE: &str = "REVOKE EXECUTE ON FUNCTION pg_relpages(regclass) FROM PUBLIC";
pub(super) const PG_RELPAGES_REGCLASS_GRANT: &str = "GRANT EXECUTE ON FUNCTION pg_relpages(regclass) TO pg_stat_scan_tables";
pub(super) const PG_RELPAGES_TEXT: &str = r#"CREATE OR REPLACE FUNCTION pg_relpages(
        IN relname text
    ) RETURNS bigint
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_reloid regclass;
        v_relname text;
        v_relkind "char";
        v_kind_desc text;
        v_blksz bigint;
    BEGIN
        v_reloid := relname::regclass;
        SELECT c.relname, c.relkind
          INTO v_relname, v_relkind
          FROM pg_catalog.pg_class c
         WHERE c.oid = v_reloid::oid;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'could not open relation with OID %', v_reloid::oid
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
            RAISE EXCEPTION 'cannot get page count of relation "%"', v_relname
                USING ERRCODE = '42809',
                      DETAIL = format('This operation is not supported for %s.', v_kind_desc);
        END IF;

        v_blksz := pg_catalog.current_setting('block_size')::bigint;
        RETURN COALESCE(pg_catalog.pg_relation_size(v_reloid), 0) / v_blksz;
    END;
    $$"#;
pub(super) const PG_RELPAGES_TEXT_REVOKE: &str = "REVOKE EXECUTE ON FUNCTION pg_relpages(text) FROM PUBLIC";
pub(super) const PG_RELPAGES_TEXT_GRANT: &str = "GRANT EXECUTE ON FUNCTION pg_relpages(text) TO pg_stat_scan_tables";
