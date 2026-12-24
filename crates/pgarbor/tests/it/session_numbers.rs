//! Session numbers: the names of temporary schemas and `pg_stat_get_backend_*`.

use pgarbor::{Database, Session, SessionOptions};

fn text(s: &mut Session, sql: &str) -> String {
    let results = s.simple_query(sql).expect("query");
    format!("{results:?}")
}

#[test]
fn temporary_schemas_are_named_after_session_numbers() {
    let db = Database::in_memory().expect("create");
    let mut a = db.session("main", SessionOptions::default()).expect("session");
    let mut b = db.session("main", SessionOptions::default()).expect("session");
    let check = "DO $$ BEGIN
        IF (SELECT count(*) FROM pg_stat_get_backend_idset() n WHERE pg_stat_get_backend_pid(n) = pg_backend_pid()
              AND pg_my_temp_schema()::regnamespace::text = 'pg_temp_' || n) <> 1 THEN
            RAISE EXCEPTION 'temporary schema and session number disagree';
        END IF;
        IF (SELECT n.nspname FROM pg_class t JOIN pg_class c ON c.oid = t.reltoastrelid
              JOIN pg_namespace n ON n.oid = c.relnamespace WHERE t.oid = 'pg_temp.t'::regclass)
           IS DISTINCT FROM replace(pg_my_temp_schema()::regnamespace::text, 'pg_', 'pg_toast_') THEN
            RAISE EXCEPTION 'no TOAST relation in the temporary TOAST schema';
        END IF;
    END $$";
    for s in [&mut a, &mut b] {
        text(s, "CREATE TEMP TABLE t(a text)");
        text(s, check);
        text(s, "DISCARD TEMP");
        // The schema outlives its contents.
        text(s, "DO $$ BEGIN IF pg_my_temp_schema() = 0 THEN RAISE EXCEPTION 'schema gone'; END IF; END $$");
    }
}
