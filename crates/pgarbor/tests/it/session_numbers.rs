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

#[test]
fn a_session_belongs_to_the_role_that_logged_in_not_to_its_name() {
    let db = Database::in_memory().expect("create");
    let mut admin = db.session("main", SessionOptions::default()).expect("session");
    let login = |user: &str| {
        let options = SessionOptions { user: user.into(), ..SessionOptions::default() };
        db.session("main", options).expect("session")
    };
    text(&mut admin, "CREATE ROLE carol LOGIN");
    let mut old = login("carol");
    // The row and the function both give the role's OID.
    text(&mut old, "DO $$ BEGIN
        IF (SELECT usename || ':' || (usesysid = current_user::regrole)::text FROM pg_stat_activity
              WHERE pid = pg_backend_pid()) IS DISTINCT FROM 'carol:true'
           OR (SELECT pg_stat_get_backend_userid(n) FROM pg_stat_get_backend_idset() n
              WHERE pg_stat_get_backend_pid(n) = pg_backend_pid()) <> current_user::regrole THEN
            RAISE EXCEPTION 'the session does not show its role';
        END IF;
    END $$");
    text(&mut admin, "DROP ROLE carol");
    text(&mut admin, "CREATE ROLE carol LOGIN");
    let mut new = login("carol");
    // A new role of the same name reads nothing of the old session and may not signal it.
    text(&mut new, "DO $$ DECLARE other int; BEGIN
        SELECT pid INTO STRICT other FROM pg_stat_activity WHERE usename IS NULL AND datname IS NOT NULL;
        IF (SELECT pg_stat_get_backend_activity(n) FROM pg_stat_get_backend_idset() n
              WHERE pg_stat_get_backend_pid(n) = other) <> '<insufficient privilege>' THEN
            RAISE EXCEPTION 'the old session is readable';
        END IF;
        BEGIN
            PERFORM pg_cancel_backend(other);
            RAISE EXCEPTION 'the old session could be signalled';
        EXCEPTION WHEN insufficient_privilege THEN NULL;
        END;
    END $$");
}
