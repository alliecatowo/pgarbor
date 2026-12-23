//! Large-object behavior the recorded cases do not reach. Expected behavior is PostgreSQL 18's.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(s: &mut Session, sql: &str) -> String {
    match &rows(s, sql)[0][0] {
        Datum::Text(t) => t.clone(),
        other => panic!("expected text from {sql}: {other:?}"),
    }
}

#[test]
fn descriptors_follow_subtransactions_and_read_only_ones_are_frozen() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SELECT lo_from_bytea(7001, 'old'::bytea)");
    execute(&mut s, "BEGIN");
    // INV_READ keeps seeing the object as it was at open; INV_WRITE sees the latest.
    execute(&mut s, "SELECT lo_open(7001, 262144)");
    execute(&mut s, "SELECT lo_put(7001, 0, 'new'::bytea)");
    assert_eq!(text(&mut s, "SELECT encode(loread(0, 10), 'escape')"), "old");
    execute(&mut s, "SAVEPOINT a");
    execute(&mut s, "SELECT lo_open(7001, 131072)");
    execute(&mut s, "SELECT lowrite(1, 'zz'::bytea)");
    execute(&mut s, "ROLLBACK TO SAVEPOINT a");
    assert_eq!(text(&mut s, "SELECT encode(lo_get(7001), 'escape')"), "new");
    // The descriptor opened inside the rolled-back subtransaction is gone.
    let outcome = format!("{:?}", s.simple_query("SELECT lo_tell(1)"));
    assert!(outcome.contains("invalid large-object descriptor: 1"), "{outcome}");
    execute(&mut s, "ROLLBACK");
}

#[test]
fn owned_large_objects_follow_drop_and_reassign_owned() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE lo_a");
    execute(&mut s, "CREATE ROLE lo_b");
    execute(&mut s, "SELECT lo_from_bytea(7002, 'x'::bytea)");
    execute(&mut s, "ALTER LARGE OBJECT 7002 OWNER TO lo_a");
    execute(&mut s, "REASSIGN OWNED BY lo_a TO lo_b");
    assert_eq!(
        text(&mut s, "SELECT lomowner::regrole::text FROM pg_largeobject_metadata WHERE oid = 7002"),
        "lo_b"
    );
    execute(&mut s, "DROP OWNED BY lo_b");
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM pg_largeobject"), "0");
    execute(&mut s, "DROP ROLE lo_b");
}

#[test]
fn drop_owned_takes_the_grants_made_through_a_revoked_grant_option() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for role in ["lo_owner", "lo_a", "lo_b", "lo_c"] {
        execute(&mut s, &format!("CREATE ROLE {role}"));
    }
    execute(&mut s, "SELECT lo_from_bytea(7003, 'x'::bytea)");
    execute(&mut s, "ALTER LARGE OBJECT 7003 OWNER TO lo_owner");
    execute(&mut s, "SET ROLE lo_owner");
    execute(&mut s, "GRANT SELECT ON LARGE OBJECT 7003 TO lo_a WITH GRANT OPTION");
    execute(&mut s, "GRANT SELECT ON LARGE OBJECT 7003 TO lo_c");
    execute(&mut s, "SET ROLE lo_a");
    execute(&mut s, "GRANT SELECT ON LARGE OBJECT 7003 TO lo_b");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "DROP OWNED BY lo_a");
    assert_eq!(
        text(&mut s, "SELECT lomacl::text FROM pg_largeobject_metadata WHERE oid = 7003"),
        "{lo_owner=rw/lo_owner,lo_c=r/lo_owner}"
    );
    execute(&mut s, "DROP ROLE lo_a");
    execute(&mut s, "DROP ROLE lo_b");

    // Both ends of a chain in one statement.
    execute(&mut s, "CREATE ROLE lo_d");
    execute(&mut s, "CREATE ROLE lo_e");
    execute(&mut s, "SET ROLE lo_owner");
    execute(&mut s, "GRANT SELECT ON LARGE OBJECT 7003 TO lo_d WITH GRANT OPTION");
    execute(&mut s, "SET ROLE lo_d");
    execute(&mut s, "GRANT SELECT ON LARGE OBJECT 7003 TO lo_e WITH GRANT OPTION");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "DROP OWNED BY lo_d, lo_e");
    assert_eq!(
        text(&mut s, "SELECT lomacl::text FROM pg_largeobject_metadata WHERE oid = 7003"),
        "{lo_owner=rw/lo_owner,lo_c=r/lo_owner}"
    );
}

#[test]
fn read_only_descriptors_ignore_later_commits_by_other_sessions() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let mut other = session(&db, "main");
    execute(&mut s, "SELECT lo_from_bytea(7002, 'old'::bytea)");
    execute(&mut s, "BEGIN");
    execute(&mut s, "SELECT lo_open(7002, 262144)");
    execute(&mut other, "SELECT lo_put(7002, 0, 'newer'::bytea)");
    // A later READ COMMITTED statement sees the commit; the descriptor does not.
    assert_eq!(text(&mut s, "SELECT encode(lo_get(7002), 'escape')"), "newer");
    assert_eq!(text(&mut s, "SELECT encode(loread(0, 10), 'escape')"), "old");
    execute(&mut s, "COMMIT");
}

#[test]
fn a_rolled_back_exception_block_closes_its_descriptors() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SELECT lo_from_bytea(7003, 'abc'::bytea)");
    let outcome = format!(
        "{:?}",
        s.simple_query(
            "DO $$DECLARE fd int; BEGIN
                BEGIN fd := lo_open(7003, 262144); RAISE EXCEPTION 'x'; EXCEPTION WHEN OTHERS THEN NULL; END;
                PERFORM loread(fd, 3);
            END$$"
        )
    );
    assert!(outcome.contains("invalid large-object descriptor: 0"), "{outcome}");
    // A block that completes hands its descriptors to the enclosing level.
    execute(
        &mut s,
        "DO $$DECLARE fd int; BEGIN
            BEGIN fd := lo_open(7003, 262144); EXCEPTION WHEN OTHERS THEN NULL; END;
            PERFORM loread(fd, 3);
        END$$",
    );
}

#[test]
fn lo_put_needs_select_and_update() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE lo_w");
    execute(&mut s, "SELECT lo_from_bytea(7004, 'abc'::bytea)");
    execute(&mut s, "GRANT UPDATE ON LARGE OBJECT 7004 TO lo_w");
    execute(&mut s, "SET ROLE lo_w");
    let e = s.simple_query("SELECT lo_put(7004, 0, 'x'::bytea)").expect_err("UPDATE alone");
    assert_eq!(e.sqlstate.0, *b"42501");
    assert_eq!(e.message, "permission denied for large object 7004");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "GRANT SELECT ON LARGE OBJECT 7004 TO lo_w");
    execute(&mut s, "SET ROLE lo_w");
    execute(&mut s, "SELECT lo_put(7004, 0, 'x'::bytea)");
    assert_eq!(text(&mut s, "SELECT encode(lo_get(7004), 'escape')"), "xbc");
}

// PG `NumericOnly`: each OID of the list may carry a sign, and the oid input reads the signed value.
#[test]
fn a_large_object_grant_takes_signed_oids() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE lo_s");
    execute(&mut s, "SELECT lo_from_bytea(7005, 'x'::bytea)");
    execute(&mut s, "SELECT lo_from_bytea(7006, 'y'::bytea)");
    execute(&mut s, "GRANT SELECT ON LARGE OBJECT +7005, + 7006 TO lo_s");
    execute(&mut s, "REVOKE SELECT ON LARGE OBJECT 7005, +7006 FROM lo_s");
    execute(&mut s, "GRANT SELECT ON LARGE OBJECT +7005 TO lo_s");
    execute(&mut s, "SET ROLE lo_s");
    assert_eq!(text(&mut s, "SELECT encode(lo_get(7005), 'escape')"), "x");
    for (oid, state, message) in [
        ("-1", "42704", "large object 4294967295 does not exist"),
        ("- 7005", "42704", "large object 4294960291 does not exist"),
        ("+1.5", "22P02", "invalid input syntax for type oid: \"1.5\""),
        ("-4294000000", "22003", "value \"-4294000000\" is out of range for type oid"),
    ] {
        let sql = format!("GRANT SELECT ON LARGE OBJECT {oid} TO lo_s");
        let e = s.simple_query(&sql).expect_err(&sql);
        assert_eq!((e.sqlstate.code(), e.message.as_str()), (state, message), "{sql}");
    }
    for oid in ["+-7005", "++7005"] {
        let sql = format!("GRANT SELECT ON LARGE OBJECT {oid} TO lo_s");
        assert_eq!(s.simple_query(&sql).expect_err(&sql).sqlstate.code(), "42601", "{sql}");
    }
}

#[test]
fn unlinking_an_object_takes_its_grants_with_it() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE lo_reader");
    execute(&mut s, "SELECT lo_create(7004)");
    execute(&mut s, "GRANT SELECT ON LARGE OBJECT 7004 TO lo_reader");
    execute(&mut s, "SELECT lo_unlink(7004)");
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM pg_largeobject_metadata"), "0");
    // A new object of the same number starts with the default privileges.
    execute(&mut s, "SELECT lo_create(7004)");
    assert_eq!(text(&mut s, "SELECT coalesce(lomacl::text, 'default') FROM pg_largeobject_metadata"), "default");
    // Nothing depends on the role any more.
    execute(&mut s, "DROP ROLE lo_reader");
}
