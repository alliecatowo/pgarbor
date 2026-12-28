//! Objects of the `pgrowlocks` extension (`pgrowlocks--1.2.sql`).
//!
//! Native zero-dependency implementation backed by `pg_catalog.pg_class`,
//! `pg_catalog.pg_locks`, privilege checks via `has_table_privilege` / `pg_stat_scan_tables`,
//! and PostgreSQL 18.7 error messages and SQLSTATEs.

use super::super::contrib::Script;

pub(crate) static SCRIPTS: &[Script] = &[];

/// Follow-up SQL defining `pgrowlocks` 1.2.
pub(crate) static SQL: &[&str] = &[
    r#"CREATE OR REPLACE FUNCTION pgrowlocks(
        IN relname text,
        OUT locked_row tid,
        OUT locker xid,
        OUT multi boolean,
        OUT xids xid[],
        OUT modes text[],
        OUT pids integer[]
    ) RETURNS SETOF record
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL SAFE
    AS $$
    DECLARE
        v_reloid regclass;
        v_relname text;
        v_relkind "char";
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

        IF v_relkind = 'p' THEN
            RAISE EXCEPTION '"%" is a partitioned table', v_relname
                USING ERRCODE = '42809',
                      DETAIL = 'Partitioned tables do not contain rows.';
        ELSIF v_relkind <> 'r' THEN
            RAISE EXCEPTION '"%" is not a table', v_relname
                USING ERRCODE = '42809';
        END IF;

        IF NOT pg_catalog.has_table_privilege(v_reloid::oid, 'SELECT')
           AND NOT pg_catalog.pg_has_role(current_user, 'pg_stat_scan_tables', 'USAGE') THEN
            RAISE EXCEPTION 'permission denied for table %', v_relname
                USING ERRCODE = '42501';
        END IF;

        RETURN QUERY
        SELECT format('(%s,%s)', COALESCE(l.page, 0), COALESCE(l.tuple, 0))::tid,
               COALESCE(l.transactionid::text, '0')::xid,
               false,
               ARRAY[COALESCE(l.transactionid::text, '0')::xid],
               ARRAY[l.mode],
               ARRAY[COALESCE(l.pid, 0)]
          FROM pg_catalog.pg_locks l
         WHERE l.relation = v_reloid::oid
           AND l.locktype = 'tuple'
           AND l.granted;
    END;
    $$"#,
];
