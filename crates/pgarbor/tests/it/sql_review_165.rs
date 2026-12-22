use pgarbor::Database;
use crate::support::{execute, rows, session};

#[test]
fn prepared_statement_names_are_not_keyword_calls() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "PREPARE nullif(int) AS SELECT $1");
    assert_eq!(rows(&mut s, "EXECUTE nullif(3)").len(), 1);
    assert!(!rows(&mut s, "EXPLAIN EXECUTE nullif(3)").is_empty());
    execute(&mut s, "DEALLOCATE nullif; PREPARE nullif(int, int, int) AS SELECT $3");
    for sql in [
        "PREPARE coalesce() AS SELECT 1",
        "PREPARE coalesce(int) AS SELECT NULLIF(1)",
        "PREPARE p AS SELECT NULLIF(1)",
        "EXPLAIN EXECUTE p(NULLIF(1))",
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!(err.sqlstate.code(), "42601", "{sql}");
    }
}

struct Output(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl pgarbor::CopyChannel for Output {
    fn start(&mut self, _direction: pgarbor::CopyDirection, _binary: bool, _columns: usize) -> pgarbor_common::Result<()> {
        Ok(())
    }
    fn read_chunk(&mut self) -> pgarbor_common::Result<Option<Vec<u8>>> {
        Ok(None)
    }
    fn write_chunk(&mut self, data: &[u8]) -> pgarbor_common::Result<()> {
        self.0.lock().expect("output").extend_from_slice(data);
        Ok(())
    }
}

#[test]
fn copy_query_keeps_the_overriding_clause_of_cte_inserts() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(id int GENERATED ALWAYS AS IDENTITY, v int)");
    let written = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    s.set_copy_channel(Some(Box::new(Output(written.clone()))));
    execute(&mut s, "COPY (WITH a AS (INSERT INTO t OVERRIDING SYSTEM VALUE VALUES (42, 1) RETURNING id), \
                                b AS (INSERT INTO t(id, v) OVERRIDING USER VALUE VALUES (99, 2) RETURNING id) \
                           SELECT a.id, b.id FROM a, b) TO STDOUT");
    assert_eq!(written.lock().expect("output").as_slice(), b"42\t1\n");
}

#[test]
fn inheritance_marker_precedes_an_alias_spelled_nullif() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(x int); INSERT INTO t VALUES (1)");
    for sql in ["SELECT x FROM t * nullif(x)", "SELECT x FROM public.t * coalesce(x)"] {
        assert_eq!(rows(&mut s, sql).len(), 1, "{sql}");
    }
    let err = s.simple_query("SELECT 1, x * nullif(x) FROM t").expect_err("one argument");
    assert_eq!(err.sqlstate.code(), "42601");
}
