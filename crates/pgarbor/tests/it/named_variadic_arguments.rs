//! Named arguments and VARIADIC parameters: by name, the parameter is reached only with the VARIADIC keyword, and the
//! argument so marked must be in its own place. Expected results are PostgreSQL 18.6's.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn a_variadic_parameter_is_named_only_with_the_keyword() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE FUNCTION v(a int, VARIADIC b text[]) RETURNS text LANGUAGE sql AS $$ SELECT a || array_to_string(b, ',') $$;
         CREATE FUNCTION w(a int DEFAULT 5, VARIADIC b text[] DEFAULT '{d}') RETURNS text LANGUAGE sql AS
           $$ SELECT a || array_to_string(b, ',') $$;
         CREATE FUNCTION n(a int DEFAULT 5, b text[] DEFAULT '{d}') RETURNS text LANGUAGE sql AS
           $$ SELECT a || array_to_string(b, ',') $$;",
    );
    for round in 0..2 {
        for (call, expected) in [
            ("v(1, b => array['x'])", "42883 function v(integer, b => text[]) does not exist"),
            ("v(1, b => 'x')", "42883 function v(integer, b => unknown) does not exist"),
            ("v(1, VARIADIC b => array['x', 'y'])", "1x,y"),
            ("v(1, VARIADIC B := '{x}')", "1x"),
            ("v(a => 1, VARIADIC b => array['x'])", "1x"),
            ("v(1, 'x', 'y')", "1x,y"),
            ("w()", "5d"),
            ("w(a => 2)", "42883 function w(a => integer) does not exist"),
            ("w(VARIADIC a => 2)", "2d"),
            ("w(VARIADIC b => array['x'])", "42883 function w(b => text[]) does not exist"),
            ("w(b => array['x'], VARIADIC a => 2)", "42883 function w(b => text[], a => integer) does not exist"),
            ("n(b => array['x'])", "5x"),
            ("n(VARIADIC b => array['x'])", "42883 function n(b => text[]) does not exist"),
            ("v(VARIADIC b => array['x'], a => 1)", "42601 syntax error at or near \",\""),
            ("v(a => 1, VARIADIC array['x'])", "42601 positional argument cannot follow named argument"),
            ("v(1, b => '{a}', VARIADIC b => '{b}')", "42601 argument name \"b\" used more than once"),
        ] {
            assert_eq!(seen(&mut s, &format!("SELECT {call}")), expected, "{call}, round {round}");
        }
        // An overload that takes one argument does not change any of it.
        if round == 0 {
            execute(&mut s, "CREATE FUNCTION v(o int) RETURNS text LANGUAGE sql AS 'SELECT ''one'''");
        }
    }
}

#[test]
fn call_follows_the_same_rule() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE PROCEDURE p(a int, VARIADIC b text[]) LANGUAGE sql AS ''");
    assert_eq!(seen(&mut s, "CALL p(1, b => array['x'])"), "42883 procedure p(integer, b => text[]) does not exist");
    execute(&mut s, "CALL p(1, VARIADIC b => array['x']); CALL p(a => 1, VARIADIC b => '{x}')");
    assert_eq!(seen(&mut s, "CALL p(a => 1, a => 2)"), "42601 argument name \"a\" used more than once");
}
