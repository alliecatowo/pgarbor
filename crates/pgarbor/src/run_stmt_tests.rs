use super::*;
use super::run_stmt_helpers::{command_name, drop_command, maintenance_command, now_unix_ms, simple_dml_lock_oid};
use pgarbor_catalog::ddl::drop_stmt::DropKind;
use pgarbor_exec::error::is_catalog_retry;
use pgarbor_sql::ir::MaintenanceKind;
    use pgarbor_common::SqlState;

    #[test]
    fn views_read_inside_functions_stay_locked() -> Result<()> {
        use pgarbor_types::Datum;

        let db = crate::database::Database::in_memory()?;
        let mut session = db.session("main", crate::types::SessionOptions::default())?;
        session.simple_query(
            "CREATE TABLE t(a int);
             CREATE VIEW v_static AS SELECT a FROM t;
             CREATE VIEW v_expr AS SELECT a FROM t;
             CREATE VIEW v_loop AS SELECT a FROM t;
             CREATE VIEW v_inner AS SELECT a FROM t;
             CREATE VIEW v_dynamic AS SELECT a FROM v_inner;
             CREATE VIEW v_sql AS SELECT a FROM t;
             CREATE VIEW v_text AS SELECT a::text::tsvector FROM t;
             CREATE FUNCTION read_plpgsql() RETURNS void LANGUAGE plpgsql AS $$
             DECLARE n bigint; r record;
             BEGIN
                 PERFORM * FROM v_static;
                 n := (SELECT count(*) FROM v_expr);
                 FOR r IN SELECT * FROM v_loop LOOP END LOOP;
                 EXECUTE 'SELECT * FROM v_dynamic';
             END $$;
             CREATE FUNCTION read_sql() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM v_sql';",
        )?;
        session.simple_query("BEGIN")?;
        session.simple_query("SELECT read_plpgsql(), read_sql()")?;
        session.simple_query("SELECT * FROM ts_stat('SELECT * FROM v_text')")?;
        let locked = session.query(
            "SELECT c.relname::text FROM pg_locks l JOIN pg_class c ON c.oid = l.relation
             WHERE c.relkind = 'v' AND c.relname LIKE 'v\\_%' AND l.mode = 'AccessShareLock' ORDER BY 1",
            &[],
        )?;
        let expected = ["v_dynamic", "v_expr", "v_inner", "v_loop", "v_sql", "v_static", "v_text"];
        assert_eq!(locked.rows(), expected.map(|v| vec![Datum::Text(v.into())]));
        session.simple_query("ROLLBACK")?;
        Ok(())
    }

    #[test]
    fn view_locks_reject_stale_binding_even_without_waiting() -> Result<()> {
        let db = crate::database::Database::in_memory()?;
        let mut reader = db.session("main", crate::types::SessionOptions::default())?;
        let mut writer = db.session("main", crate::types::SessionOptions::default())?;
        writer.simple_query("CREATE VIEW v AS SELECT 1")?;

        // Model the interleaving between binding and acquiring the view lock.
        reader.ensure_txn()?;
        reader.live_txn()?.begin_statement()?;
        reader.refresh_env()?;
        let statement = pgarbor_sql::parse_one("SELECT * FROM v")?;
        let bound = reader.bind_statement(&statement, &[])?;
        assert!(!bound.views.is_empty());
        writer.simple_query("DROP VIEW v")?;
        let error = reader.lock_views(&bound.views).expect_err("stale catalog");
        assert!(is_catalog_retry(&error));
        reader.simple_query("ROLLBACK")?;
        Ok(())
    }

    #[test]
    fn catalog_aggregate_overloads_and_transactional_drop() -> Result<()> {
        use pgarbor_types::Datum;

        let db = crate::database::Database::in_memory()?;
        let mut session = db.session("main", crate::types::SessionOptions::default())?;
        session.simple_query(
            "CREATE FUNCTION my_add(bigint, integer) RETURNS bigint LANGUAGE sql IMMUTABLE
                AS 'SELECT coalesce($1, 0) + $2';
             CREATE AGGREGATE myavg(integer) (SFUNC = my_add, STYPE = bigint, INITCOND = '0');
             CREATE AGGREGATE myavg(bigint) (SFUNC = int8pl, STYPE = bigint, INITCOND = '10')",
        )?;
        let integers = "SELECT myavg(x) FROM (VALUES (1), (2), (3)) AS v(x)";
        assert_eq!(session.query(integers, &[])?.rows(), &[vec![Datum::Int8(6)]]);
        session.simple_query("BEGIN; DROP AGGREGATE myavg(integer)")?;
        assert_eq!(session.query(integers, &[])?.rows(), &[vec![Datum::Int8(16)]]);
        session.simple_query("ROLLBACK")?;
        assert_eq!(session.query(integers, &[])?.rows(), &[vec![Datum::Int8(6)]]);
        session.simple_query("DROP AGGREGATE myavg(bigint)")?;
        session.simple_query("BEGIN; DROP AGGREGATE myavg(integer); COMMIT")?;
        assert_eq!(session.query(integers, &[]).unwrap_err().sqlstate, SqlState::UNDEFINED_FUNCTION);
        Ok(())
    }

    #[test]
    fn catalog_aggregate_transition_and_final_null_semantics() -> Result<()> {
        use pgarbor_types::Datum;

        let db = crate::database::Database::in_memory()?;
        let mut session = db.session("main", crate::types::SessionOptions::default())?;
        session.simple_query(
            "CREATE FUNCTION resetting_step(bigint, bigint) RETURNS bigint LANGUAGE sql IMMUTABLE STRICT
                AS 'SELECT CASE WHEN $2 = 2 THEN NULL ELSE $1 + $2 END';
             CREATE FUNCTION finish_total(bigint, bigint) RETURNS bigint LANGUAGE sql IMMUTABLE
                AS 'SELECT coalesce($1, -1) + coalesce($2, 0)';
             CREATE AGGREGATE resetting_total(bigint)
                (SFUNC = resetting_step, STYPE = bigint, FINALFUNC = finish_total, FINALFUNC_EXTRA);
             CREATE FUNCTION count_input(bigint, bigint) RETURNS bigint LANGUAGE sql IMMUTABLE
                AS 'SELECT coalesce($1, 0) + coalesce($2, 10)';
             CREATE AGGREGATE count_nulls(bigint) (SFUNC = count_input, STYPE = bigint)",
        )?;
        let result = session.query(
            "SELECT resetting_total(x ORDER BY ord), count_nulls(x),
                    resetting_total(x) FILTER (WHERE false)
               FROM (VALUES (1, NULL::bigint), (2, 7), (3, 2), (4, 9)) AS v(ord, x)",
            &[],
        )?;
        assert_eq!(result.rows(), &[vec![Datum::Int8(-1), Datum::Int8(28), Datum::Int8(-1)]]);
        let result = session.query(
            "SELECT resetting_total(x), count_nulls(x) FROM (VALUES (NULL::bigint), (7)) AS v(x)",
            &[],
        )?;
        assert_eq!(result.rows(), &[vec![Datum::Int8(7), Datum::Int8(17)]]);
        let empty = session.query(
            "SELECT resetting_total(x), count_nulls(x)
               FROM (VALUES (7::bigint)) AS v(x) WHERE false",
            &[],
        )?;
        assert_eq!(empty.rows(), &[vec![Datum::Int8(-1), Datum::Null]]);
        let window = session.query("SELECT resetting_total(x) OVER () FROM (VALUES (7::bigint)) AS v(x)", &[])?;
        assert_eq!(window.rows(), &[vec![Datum::Int8(7)]]);
        Ok(())
    }

    #[test]
    fn command_names_for_read_only_errors() {
        assert_eq!(command_name(&BoundStatement::Empty), "statement");
        assert_eq!(
            command_name(&BoundStatement::DropDatabase { name: "d".into(), if_exists: false, force: false }),
            "DROP DATABASE"
        );
        assert_eq!(drop_command(DropKind::Routine), "DROP ROUTINE");
        assert_eq!(maintenance_command(&MaintenanceKind::Checkpoint), "CHECKPOINT");
    }

    #[test]
    fn unix_clock_is_after_2020() {
        assert!(now_unix_ms() > 1_577_836_800_000);
    }

    #[test]
    fn snapshot_classification() {
        let session_sql = [
            "BEGIN",
            "COMMIT",
            "ROLLBACK TO SAVEPOINT s",
            "SET search_path = public",
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
            "SHOW server_version",
            "LISTEN ch",
            "NOTIFY ch, 'x'",
            "LOCK TABLE t",
            "CHECKPOINT",
        ];
        for sql in session_sql {
            let raw = pgarbor_sql::parse_one(sql).expect("fixture parses");
            assert!(!statement_needs_snapshot(&raw), "{sql} must not take a snapshot");
        }
        for sql in ["SELECT 1", "INSERT INTO t VALUES (1)", "CREATE TABLE t(id int)", "PREPARE p AS SELECT 1", "EXECUTE p", "DEALLOCATE p", "DISCARD ALL"] {
            let raw = pgarbor_sql::parse_one(sql).expect("fixture parses");
            assert!(statement_needs_snapshot(&raw), "{sql} must take a snapshot");
        }
    }

    #[test]
    fn create_insert_select_tags_and_rows() {
        let db = crate::database::Database::in_memory().expect("in-memory database");
        let mut s = db.session("main", crate::types::SessionOptions::default()).expect("session");
        let outs = s
            .simple_query("CREATE TABLE t(id int primary key); INSERT INTO t VALUES (1); SELECT * FROM t")
            .expect("statements succeed");
        let tags: Vec<&str> = outs.iter().map(|o| o.result.tag()).collect();
        assert_eq!(tags, vec!["CREATE TABLE", "INSERT 0 1", "SELECT 1"]);
        assert_eq!(outs[2].result.rows().len(), 1);
    }

    #[test]
    fn simple_dml_lock_oid_matches_single_table_dml_and_rejects_extra_deps() -> Result<()> {
        let db = crate::database::Database::in_memory()?;
        let mut s = db.session("main", crate::types::SessionOptions::default())?;
        s.simple_query(
            "CREATE TABLE lpa (id int PRIMARY KEY, b int NOT NULL);
             CREATE TABLE lpb (id int PRIMARY KEY, b int NOT NULL);
             CREATE VIEW lpv AS SELECT id, b FROM lpa;",
        )?;
        let bind_sql = |s: &mut Session, sql: &str, declared: &[TypeId]| -> Result<BoundStatement> {
            s.ensure_txn()?;
            s.live_txn()?.begin_statement()?;
            s.refresh_env()?;
            let raw = pgarbor_sql::parse_one(sql)?;
            let out = s.bind_statement(&raw, declared)?.statement;
            s.end_transaction(true)?;
            Ok(out)
        };
        for sql in [
            "UPDATE lpa SET b = b + 1 WHERE id = $1",
            "INSERT INTO lpa VALUES ($1, 10)",
            "DELETE FROM lpa WHERE id = $1",
        ] {
            let bound = bind_sql(&mut s, sql, &[TypeId::INT4])?;
            assert!(simple_dml_lock_oid(&bound).is_some(), "expected fast path for: {sql}");
        }
        for sql in [
            "UPDATE lpa SET b = lpb.b FROM lpb WHERE lpa.id = lpb.id",
            "UPDATE lpa SET b = (SELECT b FROM lpb WHERE lpb.id = lpa.id) WHERE id = 1",
            "INSERT INTO lpa SELECT id, b FROM lpb",
            "WITH x AS (SELECT 1 AS k) DELETE FROM lpa WHERE id IN (SELECT k FROM x)",
            "SELECT * FROM lpa",
            "UPDATE lpa SET b = 'lpb'::regclass::oid::int WHERE id = 1",
            "INSERT INTO lpa VALUES (1, 2) ON CONFLICT (id) DO NOTHING",
        ] {
            let bound = bind_sql(&mut s, sql, &[])?;
            assert_eq!(simple_dml_lock_oid(&bound), None, "expected fallback for: {sql}");
        }
        Ok(())
    }

    #[test]
    fn lock_prepared_fast_path_locks_target_and_rejects_stale_catalog() -> Result<()> {
        use pgarbor_types::Datum;
        let db = crate::database::Database::in_memory()?;
        let mut reader = db.session("main", crate::types::SessionOptions::default())?;
        let mut writer = db.session("main", crate::types::SessionOptions::default())?;
        writer.simple_query("CREATE TABLE lpt (id int PRIMARY KEY, b int NOT NULL)")?;

        reader.ensure_txn()?;
        reader.live_txn()?.begin_statement()?;
        reader.refresh_env()?;
        let raw = pgarbor_sql::parse_one("UPDATE lpt SET b = b + 1 WHERE id = $1")?;
        let bound = reader.bind_statement(&raw, &[TypeId::INT4])?.statement;
        let oid = simple_dml_lock_oid(&bound).expect("fast path oid");
        reader.lock_prepared(&bound)?;
        let locked = reader.query(
            "SELECT l.relation::bigint, l.mode::text FROM pg_locks l
             WHERE l.relation = $1 AND l.mode = 'RowExclusiveLock'",
            &[Datum::Oid(oid)],
        )?;
        assert_eq!(locked.rows().len(), 1);
        reader.end_transaction(true)?;

        // Stale catalog between bind and lock_prepared must still trigger catalog_retry.
        reader.ensure_txn()?;
        reader.live_txn()?.begin_statement()?;
        reader.refresh_env()?;
        let bound = reader.bind_statement(&raw, &[TypeId::INT4])?.statement;
        writer.simple_query("ALTER TABLE lpt ADD COLUMN extra int DEFAULT 0")?;
        let err = reader.lock_prepared(&bound).expect_err("stale catalog");
        assert!(is_catalog_retry(&err));
        reader.end_transaction(false)?;
        Ok(())
    }
