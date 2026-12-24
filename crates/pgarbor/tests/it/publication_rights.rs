//! Who may create a publication and become its owner. Recorded from PostgreSQL 18.6.
use crate::support::*;
use pgarbor::Database;

#[test]
fn creating_and_giving_away_a_publication_need_rights_on_the_database() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE a");
    execute(&mut s, "CREATE ROLE b");
    execute(&mut s, "SET ROLE a");
    let got = seen(&mut s, "CREATE PUBLICATION p");
    assert!(got.starts_with("42501 permission denied for database "), "{got}");
    execute(&mut s, "RESET ROLE");
    let database = seen(&mut s, "SELECT current_database()::text");
    execute(&mut s, &format!("GRANT CREATE ON DATABASE \"{database}\" TO a"));
    execute(&mut s, "SET ROLE a");
    execute(&mut s, "CREATE PUBLICATION p");
    assert_eq!(seen(&mut s, "ALTER PUBLICATION p OWNER TO b"), "42501 must be able to SET ROLE \"b\"");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "GRANT b TO a");
    execute(&mut s, "SET ROLE a");
    assert_eq!(seen(&mut s, "ALTER PUBLICATION p OWNER TO b"), format!("42501 permission denied for database {database}"));
    execute(&mut s, "RESET ROLE");
    execute(&mut s, &format!("GRANT CREATE ON DATABASE \"{database}\" TO b"));
    execute(&mut s, "SET ROLE a");
    execute(&mut s, "ALTER PUBLICATION p OWNER TO b");
}
