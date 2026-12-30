    use super::*;
    use crate::types::StatementResult;
    use crate::database::Database;
    use crate::types::SessionOptions;

    #[test]
    fn cursor_positions_counts_and_descriptors() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        let out = s.simple_query(
            r#"BEGIN; DECLARE "C" SCROLL CURSOR FOR VALUES (1), (2), (3);
               DECLARE c CURSOR FOR SELECT 9;
               FETCH 0 FROM "C"; MOVE 1 IN "C"; FETCH NEXT FROM "C";
               FETCH c; FETCH 0 FROM "C"; FETCH 8 FROM "C";
               FETCH ALL FROM "C"; FETCH BACKWARD 2 FROM "C"; CLOSE ALL; COMMIT"#,
        )?;
        let tags: Vec<_> = out.iter().map(|o| o.result.tag()).collect();
        assert_eq!(tags, [
            "BEGIN", "DECLARE CURSOR", "DECLARE CURSOR", "FETCH 0", "MOVE 1",
            "FETCH 1", "FETCH 1", "FETCH 1", "FETCH 1", "FETCH 0", "FETCH 2",
            "CLOSE CURSOR ALL", "COMMIT",
        ]);
        assert_eq!(out[5].result.rows(), &[vec![Datum::Int4(2)]]);
        assert_eq!(out[6].result.rows(), &[vec![Datum::Int4(9)]]);
        assert_eq!(out[7].result.rows(), out[5].result.rows());
        assert!(matches!(&out[9].result, StatementResult::Rows { columns, rows, .. }
            if columns.len() == 1 && rows.is_empty()));
        assert_eq!(out[10].result.rows(), &[vec![Datum::Int4(3)], vec![Datum::Int4(2)]]);
        Ok(())
    }

    #[test]
    fn cursor_exact_end_and_relative_positions() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        let out = s.simple_query(
            r#"BEGIN; DECLARE "select" SCROLL CURSOR FOR VALUES (1), (2);
               MOVE 2 FROM "select"; FETCH RELATIVE 0 FROM "select";
               MOVE NEXT FROM "select"; FETCH RELATIVE 0 FROM "select";
               FETCH ABSOLUTE -1 FROM "select"; FETCH FORWARD -1 FROM "select";
               MOVE ABSOLUTE 0 FROM "select"; FETCH NEXT FROM "select"; COMMIT"#,
        )?;
        assert_eq!(out[2].result.tag(), "MOVE 2");
        assert_eq!(out[3].result.rows(), &[vec![Datum::Int4(2)]]);
        assert_eq!(out[4].result.tag(), "MOVE 0");
        assert_eq!(out[5].result.tag(), "FETCH 0");
        assert_eq!(out[6].result.rows(), out[3].result.rows());
        assert_eq!(out[7].result.rows(), &[vec![Datum::Int4(1)]]);
        assert_eq!(out[8].result.tag(), "MOVE 0");
        assert_eq!(out[9].result.rows(), out[7].result.rows());
        assert_eq!(s.simple_query("CLOSE select").unwrap_err().sqlstate.code(), "42601");
        Ok(())
    }

    #[test]
    fn cursor_signed_counts() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        let out = s.simple_query(
            "BEGIN; DECLARE c SCROLL CURSOR FOR VALUES (1), (2), (3), (4);
             FETCH +1 FROM c; MOVE FORWARD +2 FROM c;
             FETCH ABSOLUTE +2 FROM c; FETCH RELATIVE +1 FROM c; COMMIT",
        )?;
        assert_eq!(out[2].result.rows(), &[vec![Datum::Int4(1)]]);
        assert_eq!(out[3].result.tag(), "MOVE 2");
        assert_eq!(out[4].result.rows(), &[vec![Datum::Int4(2)]]);
        assert_eq!(out[5].result.rows(), &[vec![Datum::Int4(3)]]);
        Ok(())
    }

    #[test]
    fn cursor_no_scroll_zero_count() -> Result<()> {
        for fetch in ["FETCH 0 FROM c", "FETCH RELATIVE 0 FROM c"] {
            let db = Database::in_memory()?;
            let mut s = db.session("main", SessionOptions::default())?;
            s.simple_query("BEGIN; DECLARE c NO SCROLL CURSOR FOR VALUES (1), (2)")?;
            assert_eq!(s.simple_query(fetch)?[0].result.tag(), "FETCH 0");
            s.simple_query("FETCH NEXT FROM c")?;
            assert_eq!(s.simple_query("MOVE 0 FROM c")?[0].result.tag(), "MOVE 1");
            assert_eq!(s.simple_query(fetch).unwrap_err().sqlstate.code(), "55000");
            s.simple_query("ROLLBACK")?;
        }
        Ok(())
    }

    #[test]
    fn cursor_savepoints_and_hold_scope() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        s.simple_query("BEGIN; DECLARE h CURSOR WITH HOLD FOR VALUES (1), (2);
                        DECLARE a CURSOR FOR SELECT 1; SAVEPOINT p;
                        FETCH h; CLOSE a; DECLARE b CURSOR FOR SELECT 2; ROLLBACK TO p")?;
        for sql in ["FETCH a", "FETCH b"] {
            assert_eq!(s.simple_query(sql).unwrap_err().sqlstate.code(), "34000");
            s.simple_query("ROLLBACK TO p")?;
        }
        s.simple_query("DECLARE a CURSOR FOR SELECT 3; COMMIT")?;
        assert_eq!(s.simple_query("FETCH a").unwrap_err().sqlstate.code(), "34000");
        assert_eq!(s.simple_query("FETCH h")?[0].result.rows(), &[vec![Datum::Int4(2)]]);
        s.simple_query("BEGIN; DECLARE b CURSOR WITH HOLD FOR SELECT 4; ROLLBACK")?;
        assert_eq!(s.simple_query("FETCH b").unwrap_err().sqlstate.code(), "34000");
        s.simple_query("CLOSE h")?;
        Ok(())
    }

    #[test]
    fn cursor_errors_respect_batch_and_transaction_boundaries() -> Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        let bad = s.simple_query_raw("BEGIN; FETCH ABSOLUTE FROM c");
        assert!(bad.statements.is_empty());
        assert_eq!(bad.error.unwrap().sqlstate.code(), "42601");
        let declare = "DECLARE c NO SCROLL CURSOR FOR SELECT 1";
        assert_eq!(s.simple_query(declare).unwrap_err().sqlstate.code(), "25P01");
        s.simple_query("BEGIN")?;
        s.simple_query(declare)?;
        s.simple_query("SAVEPOINT p")?;
        assert_eq!(s.simple_query(declare).unwrap_err().sqlstate.code(), "42P03");
        assert_eq!(s.simple_query("CLOSE c").unwrap_err().sqlstate.code(), "25P02");
        s.simple_query("ROLLBACK TO p; FETCH c")?;
        assert_eq!(s.simple_query("FETCH PRIOR FROM c").unwrap_err().sqlstate.code(), "55000");
        s.simple_query("ROLLBACK")?;
        Ok(())
    }

    #[test]
    fn bit_strings_bind_store_and_evaluate() {
        let db = Database::in_memory().unwrap();
        let mut session = db.session("main", SessionOptions::default()).unwrap();
        session.simple_query("CREATE TABLE bits (fixed bit(5), varying bit varying(9))").unwrap();
        session.simple_query("INSERT INTO bits VALUES (B'00100', X'0a'), (B'00000', B'')").unwrap();
        let result = session.simple_query(
            "SELECT fixed::text, varying::text, length(fixed), (fixed << 1)::text, \
             (fixed # B'00011')::text, (fixed || B'0')::text FROM bits ORDER BY fixed",
        ).unwrap();
        assert_eq!(result[0].result.rows(), &[
            vec![
                Datum::text("00000"), Datum::text(""), Datum::Int4(5),
                Datum::text("00000"), Datum::text("00011"), Datum::text("000000"),
            ],
            vec![
                Datum::text("00100"), Datum::text("00001010"), Datum::Int4(5),
                Datum::text("01000"), Datum::text("00111"), Datum::text("001000"),
            ],
        ]);
        for (sql, state) in [
            ("INSERT INTO bits VALUES (B'1', B'')", "22026"),
            ("INSERT INTO bits VALUES (B'00000', X'000')", "22001"),
            ("SELECT B'001' & B'10'", "22026"),
            ("SELECT B' 0'", "22P02"),
            ("SELECT X'0 '", "22P02"),
        ] {
            let error = session.simple_query(sql).unwrap_err();
            assert_eq!(error.sqlstate.code(), state, "{sql}");
            if state == "22P02" {
                assert_eq!(error.position, Some(8), "{sql}");
            }
        }
    }

    #[test]
    fn param_oids_follow_datum_variants() {
        assert_eq!(param_type_oid(&Datum::Null).unwrap(), oids::UNKNOWN);
        assert_eq!(param_type_oid(&Datum::Bool(true)).unwrap(), oids::BOOL);
        assert_eq!(param_type_oid(&Datum::Int2(1)).unwrap(), oids::INT2);
        assert_eq!(param_type_oid(&Datum::Int4(1)).unwrap(), oids::INT4);
        assert_eq!(param_type_oid(&Datum::Int8(1)).unwrap(), oids::INT8);
        assert_eq!(param_type_oid(&Datum::Text("x".to_string())).unwrap(), oids::TEXT);
        assert_eq!(param_type_oid(&Datum::Char(b'a')).unwrap(), oids::CHAR);
        assert_eq!(param_type_oid(&Datum::Json("{}".to_string())).unwrap(), oids::JSON);
        assert_eq!(param_type_oid(&Datum::Oid(5)).unwrap(), oids::OID);
    }

    #[test]
    fn composite_params_are_rejected_0a000() {
        let err = param_type_oid(&Datum::record(Vec::new())).unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");
        assert!(err.hint.is_some());
    }

    #[test]
    fn clock_is_after_2020() {
        assert!(now_unix_us() > 1_577_836_800_000_000);
    }

    #[test]
    fn empty_string_gives_one_empty_result() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let out = s.simple_query_raw("");
        assert!(out.error.is_none());
        assert_eq!(out.statements.len(), 1);
        assert_eq!(out.statements[0].result, StatementResult::Empty);
        assert_eq!(out.status, TxnStatus::Idle);
    }

    #[test]
    fn empty_query_keeps_the_unnamed_portal() {
        // PG exec_simple_query: only a statement that runs creates (and replaces) the unnamed portal.
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        assert!(s.simple_query_raw("BEGIN").error.is_none());
        s.parse("", "select 42", &[]).unwrap();
        s.bind("", "", &[], &[], &[]).unwrap();
        assert!(s.simple_query_raw("  -- nothing\n").error.is_none());
        let out = s.execute("", 0).unwrap();
        assert_eq!(out.rows, vec![vec![Some(b"42".to_vec())]]);
    }

    #[test]
    fn results_before_error_are_returned() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let out = s.simple_query_raw("select 1; select 1/0; select 2");
        assert_eq!(out.statements.len(), 1);
        assert_eq!(out.statements[0].result.tag(), "SELECT 1");
        assert_eq!(out.error.as_ref().unwrap().sqlstate.code(), "22012");
        assert_eq!(out.status, TxnStatus::Idle);
    }

    #[test]
    fn multi_statement_tags_in_order() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let outs = s.simple_query("create table t(a int); insert into t values (1), (2); select a from t").unwrap();
        let tags: Vec<&str> = outs.iter().map(|o| o.result.tag()).collect();
        assert_eq!(tags, vec!["CREATE TABLE", "INSERT 0 2", "SELECT 2"]);
    }

    #[test]
    fn syntax_error_runs_nothing() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let out = s.simple_query_raw("create table t(a int); selec 1");
        assert!(out.statements.is_empty());
        assert_eq!(out.error.as_ref().unwrap().sqlstate.code(), "42601");
    }

    #[test]
    fn explicit_block_fails_and_commit_rolls_back() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let out = s.simple_query_raw("begin; select 1/0; commit;");
        assert_eq!(out.error.as_ref().unwrap().sqlstate.code(), "22012");
        // The error ends the whole message, so its trailing COMMIT never runs.
        assert_eq!(out.status, TxnStatus::Failed);
        let commit = s.simple_query_raw("commit");
        assert!(matches!(&commit.statements[0].result, StatementResult::Command { tag } if tag == "ROLLBACK"));
        assert_eq!(commit.status, TxnStatus::Idle);
    }

    #[test]
    fn set_local_warns_only_as_single_statement() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let multi = s.simple_query("set local statement_timeout = 0; select 1").unwrap();
        assert!(multi.iter().all(|o| o.notices.is_empty()));
        let single = s.simple_query_raw("set local statement_timeout = 0");
        assert_eq!(single.statements[0].notices[0].sqlstate.code(), "25P01");
    }

#[cfg(test)]
mod row_trigger_tests {
    use crate::{Database, SessionOptions};
    use pgarbor_types::Datum;

    #[test]
    fn trigger_pseudotype_rejects_sql_functions_casts_and_declared_arguments() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        let err = s.simple_query("CREATE FUNCTION bad() RETURNS trigger LANGUAGE sql AS 'SELECT 1'").unwrap_err();
        assert_eq!(err.sqlstate.code(), "42P13");
        assert_eq!(err.message, "SQL functions cannot return type trigger");

        let err = s.simple_query("SELECT CAST(NULL AS trigger)").unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");
        assert_eq!(err.message, "cannot accept a value of type trigger");
        assert_eq!(err.position, Some(13));

        let err = s.simple_query("CREATE FUNCTION f(a int) RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$")
            .unwrap_err();
        assert_eq!(err.sqlstate.code(), "42P13");
        assert_eq!(err.message, "trigger functions cannot have declared arguments");
        s.simple_query("CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$").unwrap();
        assert_eq!(s.simple_query("SELECT f()").unwrap_err().sqlstate.code(), "0A000");
    }

    #[test]
    fn before_row_trigger_rejects_a_returned_row_with_the_wrong_column_count() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("
            CREATE TABLE t (id int);
            CREATE TYPE pair AS (x int, y int);
            CREATE FUNCTION wrong_shape() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN RETURN ROW(1, 2)::pair; END $$;
            CREATE TRIGGER check_shape BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION wrong_shape();
        ").unwrap();
        let err = s.simple_query("INSERT INTO t VALUES (1)").unwrap_err();
        assert_eq!(err.sqlstate.code(), "42804");
        assert_eq!(err.message, "returned row structure does not match the structure of the triggering table");
        assert_eq!(
            err.detail.as_deref(),
            Some("Number of returned columns (2) does not match expected column count (1).")
        );
        let out = s.simple_query("SELECT id FROM t").unwrap();
        assert!(out[0].result.rows().is_empty());
    }

    #[test]
    fn suppress_redundant_updates_keeps_columns_in_place_after_a_dropped_column() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("
            CREATE TABLE t (a int, b int, c text);
            ALTER TABLE t DROP COLUMN b;
            CREATE TRIGGER z BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger();
            INSERT INTO t VALUES (1, 'x');
        ").unwrap();
        let out = s.simple_query("UPDATE t SET c = 'y' RETURNING a, c").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(1), Datum::Text("y".into())]]);
        let out = s.simple_query("UPDATE t SET c = 'y' RETURNING a, c").unwrap();
        assert!(out[0].result.rows().is_empty());
        let out = s.simple_query("SELECT a, c FROM t").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(1), Datum::Text("y".into())]]);
    }

    #[test]
    fn before_row_triggers_rewrite_skip_and_rollback() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("
            CREATE TABLE t (n int);
            CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                IF TG_OP = 'DELETE' THEN
                    IF OLD.n > 10 THEN RETURN NULL; END IF;
                    RETURN OLD;
                END IF;
                IF NEW.n IS NULL THEN RETURN NULL; END IF;
                NEW.n := NEW.n + 10;
                RETURN NEW;
            END $$;
            CREATE TRIGGER b BEFORE INSERT OR UPDATE OR DELETE ON t
                FOR EACH ROW EXECUTE PROCEDURE bump();
        ").unwrap();
        let out = s.simple_query("INSERT INTO t VALUES (1), (NULL) RETURNING n").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(11)]]);
        let out = s.simple_query("UPDATE t SET n = n + 1 RETURNING n").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(22)]]);
        let out = s.simple_query("DELETE FROM t RETURNING n").unwrap();
        assert!(out[0].result.rows().is_empty());
        s.simple_query("BEGIN; DROP TRIGGER b ON t; DELETE FROM t; ROLLBACK").unwrap();
        let out = s.simple_query("DELETE FROM t RETURNING n").unwrap();
        assert!(out[0].result.rows().is_empty());
        s.simple_query("DROP TRIGGER b ON t").unwrap();
        let out = s.simple_query("DELETE FROM t RETURNING n").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(22)]]);
        s.simple_query("BEGIN; CREATE TRIGGER b BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION bump(); ROLLBACK").unwrap();
        let out = s.simple_query("INSERT INTO t VALUES (1) RETURNING n").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(1)]]);
    }

    #[test]
    fn before_row_triggers_use_name_order_and_publish_catalog_rows() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("
            CREATE TABLE t (n int);
            CREATE TABLE log (n int);
            CREATE FUNCTION add_one() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN
                INSERT INTO log VALUES (pg_trigger_depth());
                NEW.n := NEW.n + 1;
                RETURN NEW;
            END $$;
            CREATE FUNCTION double() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN NEW.n := NEW.n * 2; RETURN NEW; END $$;
            CREATE TRIGGER z_double BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION double();
            CREATE TRIGGER a_add_one BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION add_one();
        ").unwrap();
        let out = s.simple_query("SELECT tgname, tgtype FROM pg_trigger ORDER BY tgname").unwrap();
        assert_eq!(out[0].result.rows(), &[
            vec![Datum::Text("a_add_one".into()), Datum::Int2(7)],
            vec![Datum::Text("z_double".into()), Datum::Int2(7)],
        ]);
        s.simple_query("BEGIN; INSERT INTO t VALUES (9); ROLLBACK").unwrap();
        let out = s.simple_query("SELECT n FROM log").unwrap();
        assert!(out[0].result.rows().is_empty());
        let out = s.simple_query("INSERT INTO t VALUES (3) RETURNING n; SELECT n FROM log").unwrap();
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(8)]]);
        assert_eq!(out[1].result.rows(), &[vec![Datum::Int4(1)]]);
        s.simple_query("DROP TABLE t; DROP FUNCTION add_one(); DROP FUNCTION double()").unwrap();
        let out = s.simple_query("SELECT tgname FROM pg_trigger").unwrap();
        assert!(out[0].result.rows().is_empty());
    }

    #[test]
    fn invalid_trigger_definitions_fail_before_catalog_write() {
        let db = Database::in_memory().unwrap();
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("
            CREATE TABLE t (n int);
            CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
        ").unwrap();
        let definition =
            "CREATE TRIGGER bad BEFORE INSERT ON t REFERENCING NEW TABLE AS n FOR EACH STATEMENT EXECUTE FUNCTION f()";
        assert_eq!(s.simple_query(definition).unwrap_err().sqlstate.code(), "42P17", "{definition}");
        assert_eq!(s.simple_query("DROP TRIGGER bad ON t").unwrap_err().sqlstate.code(), "42704");
        s.simple_query("CREATE TRIGGER bad BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()").unwrap();
        assert_eq!(s.simple_query("CREATE TRIGGER bad BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()")
            .unwrap_err().sqlstate.code(), "42710");
        assert_eq!(s.simple_query("DROP FUNCTION f()").unwrap_err().sqlstate.code(), "2BP01");
        s.simple_query("DROP FUNCTION f() CASCADE").unwrap();
        assert_eq!(s.simple_query("DROP TRIGGER bad ON t").unwrap_err().sqlstate.code(), "42704");
    }

    #[test]
    fn on_conflict_non_arbiter_violation_leaves_no_phantom_row() -> pgarbor_common::Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        s.simple_query("CREATE TABLE t (id int primary key, email text unique)")?;
        s.simple_query("INSERT INTO t VALUES (1, 'a')")?;
        for sql in [
            "INSERT INTO t VALUES (2, 'a') ON CONFLICT (id) DO NOTHING",
            "INSERT INTO t VALUES (2, 'a') ON CONFLICT (id) DO UPDATE SET email = excluded.email",
            "BEGIN; SAVEPOINT sp; INSERT INTO t VALUES (2, 'a') ON CONFLICT (id) DO NOTHING",
        ] {
            let code = s.simple_query(sql).err().map(|e| e.sqlstate.code().to_string());
            assert_eq!(code.as_deref(), Some("23505"), "{sql}");
            s.simple_query("ROLLBACK").ok();
            let out = s.simple_query("SELECT count(*) FROM t")?;
            assert_eq!(out[0].result.rows(), &[vec![Datum::Int8(1)]], "{sql}");
        }
        Ok(())
    }

    #[test]
    fn on_conflict_do_update_recomputes_stored_generated_column() -> pgarbor_common::Result<()> {
        let db = Database::in_memory()?;
        let mut s = db.session("main", SessionOptions::default())?;
        s.simple_query("CREATE TABLE g (id int primary key, a int, b int GENERATED ALWAYS AS (a * 2) STORED)")?;
        s.simple_query("INSERT INTO g (id, a) VALUES (1, 1)")?;
        s.simple_query("INSERT INTO g (id, a) VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET a = excluded.a")?;
        let out = s.simple_query("SELECT b FROM g")?;
        assert_eq!(out[0].result.rows(), &[vec![Datum::Int4(10)]]);
        Ok(())
    }
}
