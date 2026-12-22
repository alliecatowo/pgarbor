//! SELECT actions of rules: their rows go to the client of a simple query, and an action that reads neither OLD
//! nor NEW runs without the target when the statement's condition does not read it either. Every expectation was
//! recorded from PostgreSQL 18.6.
use pgarbor::{Database, Session, StatementOutput, StatementResult};

fn session(db: &Database, setup: &str) -> Session {
    let mut s = db.connect(None, Default::default()).unwrap();
    s.simple_query(setup).unwrap();
    s
}

/// Each result set as `columns: rows [tag]`.
fn sets(s: &mut Session, sql: &str) -> Vec<String> {
    let outputs: Vec<StatementOutput> = s.simple_query(sql).unwrap();
    let mut shown = Vec::new();
    for out in &outputs {
        for result in out.earlier.iter().chain([&out.result]) {
            shown.push(match result {
                StatementResult::Rows { columns, rows, tag } => {
                    let names: Vec<_> = columns.iter().map(|c| c.name.as_str()).collect();
                    let rows: Vec<String> = rows
                        .iter()
                        .map(|row| {
                            let values = s.encode_row(columns, &[], row).unwrap();
                            let text = |v: Option<Vec<u8>>| v.map_or("null".into(), |v| String::from_utf8(v).unwrap());
                            values.into_iter().map(text).collect::<Vec<_>>().join(",")
                        })
                        .collect();
                    format!("{}: {} [{tag}]", names.join(","), rows.join(" "))
                }
                other => other.tag().to_string(),
            });
        }
    }
    shown
}

const TABLES: &str = "create table t(k int, v text); insert into t values (1, 'a'), (2, 'b'), (3, 'c'); \
                      create table o(k int); insert into o values (1), (2);";

#[test]
fn every_select_action_is_a_result_set() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, TABLES);
    sets(&mut s, "create rule d as on delete to t do instead select count(*) from t");
    assert_eq!(sets(&mut s, "delete from t"), ["count: 3 [DELETE 0]"]);
    sets(&mut s, "prepare p as delete from t");
    assert_eq!(sets(&mut s, "execute p"), ["count: 3 [DELETE 0]"]);
    sets(&mut s, "create rule i as on insert to t do also (select 'x' as a; select new.k as b, 2 as c)");
    assert_eq!(sets(&mut s, "insert into t values (5)"), ["a: x []", "b,c: 5,2 [INSERT 0 1]"]);
    sets(&mut s, "create rule u as on update to t do also (delete from o; select old.k, new.v from o)");
    assert_eq!(sets(&mut s, "update t set v = 'z' where k = 1"), ["k,v:  [UPDATE 1]"]);
}

#[test]
fn rows_of_rules_stay_out_of_returning_and_routines() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, TABLES);
    sets(&mut s, "create rule u as on update to t do also select 1 as one");
    assert_eq!(sets(&mut s, "update t set k = k + 1 returning k"), ["k: 2 3 4 [UPDATE 3]"]);
    assert_eq!(sets(&mut s, "do $$ begin update t set k = 1; end $$"), ["DO"]);
    sets(&mut s, "create function f() returns void language sql as 'update t set k = 2'");
    assert_eq!(sets(&mut s, "select f()"), ["f: null [SELECT 1]"]);
}

#[test]
fn an_action_that_reads_no_row_runs_once() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, TABLES);
    sets(&mut s, "create table log(x text); create rule d as on delete to t do also insert into log values ('d')");
    for (delete, logged) in [
        ("delete from t", 1),
        ("delete from t where false", 0),
        ("delete from t where k > 0", 3),
        ("delete from t using o where o.k = 1", 1),
        ("delete from t using o", 2),
        ("delete from t using o where o.k = t.k", 2),
    ] {
        sets(&mut s, &format!("begin; {delete}"));
        assert_eq!(sets(&mut s, "select count(*) from log"), [format!("count: {logged} [SELECT 1]")], "{delete}");
        sets(&mut s, "rollback");
    }
}
