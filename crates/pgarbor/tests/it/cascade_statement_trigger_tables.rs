//! A referential action that writes the table again after a trigger read the transition table gets statement
//! triggers of its own, as in PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use support::{execute, session};

#[test]
fn each_transition_table_has_its_statement_trigger() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION told() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         RAISE NOTICE '% %', tg_level, (SELECT string_agg(a::text, ',' ORDER BY a) FROM o); RETURN NULL; END $$",
    );
    execute(&mut s, "CREATE TABLE r (a int PRIMARY KEY, b int REFERENCES r ON DELETE CASCADE)");
    for level in ["ROW", "STATEMENT"] {
        let name = level.to_lowercase();
        execute(
            &mut s,
            &format!("CREATE TRIGGER z_{name} AFTER DELETE ON r REFERENCING OLD TABLE AS o FOR EACH {level} EXECUTE FUNCTION told()"),
        );
    }
    execute(&mut s, "INSERT INTO r VALUES (1, NULL), (2, 1), (3, 2)");
    let out = s.simple_query("DELETE FROM r WHERE a = 1").expect("delete");
    let got: Vec<&str> = out.iter().flat_map(|o| o.notices.iter()).map(|n| n.message.as_str()).collect();
    assert_eq!(got, ["ROW 1,2", "ROW 1,2", "STATEMENT 1,2", "ROW 3", "STATEMENT 3"]);
}
