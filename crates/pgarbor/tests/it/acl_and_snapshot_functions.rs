//! `aclitem` and transaction snapshot functions through SQL; the values are PostgreSQL 18.6's.
use crate::support;
use pgarbor::{Database, Session};
use support::*;

fn text(s: &mut Session, sql: &str) -> String {
    let found = rows(s, sql);
    found[0][0].as_str().unwrap_or_else(|| panic!("{sql}: {found:?}")).to_string()
}

#[test]
fn acldefault_answers_for_every_object_kind() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (kind, acl) in [
        ("c", "{}"),
        ("r", "{99999=arwdDxtm/99999}"),
        ("s", "{99999=rwU/99999}"),
        ("d", "{=Tc/99999,99999=CTc/99999}"),
        ("f", "{=X/99999,99999=X/99999}"),
        ("l", "{=U/99999,99999=U/99999}"),
        ("L", "{99999=rw/99999}"),
        ("n", "{99999=UC/99999}"),
        ("p", "{99999=sA/99999}"),
        ("t", "{99999=C/99999}"),
        ("F", "{99999=U/99999}"),
        ("S", "{99999=U/99999}"),
        ("T", "{=U/99999,99999=U/99999}"),
    ] {
        assert_eq!(text(&mut s, &format!("SELECT acldefault('{kind}', 99999)::text")), acl, "{kind}");
    }
    let err = s.simple_query("SELECT acldefault('z', 10)").unwrap_err();
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("XX000", "unrecognized object type abbreviation: z"));
}

#[test]
fn aclitems_compare_by_grantee_grantor_and_privileges() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (sql, value) in [
        ("makeaclitem(0, 10, 'SELECT', false) = '=r/postgres'::aclitem", "true"),
        ("makeaclitem(0, 10, 'SELECT', true) = '=r/postgres'::aclitem", "false"),
        ("acldefault('r', 10) @> makeaclitem(10, 10, 'maintain, trigger', false)", "true"),
        ("acldefault('r', 10) @> makeaclitem(10, 10, 'maintain', true)", "false"),
        ("acldefault('r', 10) @> makeaclitem(0, 10, 'SELECT', false)", "false"),
    ] {
        assert_eq!(text(&mut s, &format!("SELECT ({sql})::text")), value, "{sql}");
    }
    let err = s.simple_query("SELECT makeaclitem(0, 0, 'select,', false)").unwrap_err();
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("22023", "unrecognized privilege type: \"\""));
}

#[test]
fn the_current_snapshot_lists_the_other_running_transactions() {
    let db = Database::in_memory().unwrap();
    let (mut a, mut b) = (session(&db, "main"), session(&db, "main"));
    b.simple_query("BEGIN").unwrap();
    let running = text(&mut b, "SELECT pg_current_xact_id()::text");
    // The next id is finished, so `b` lies below the snapshot's upper bound.
    a.simple_query("SELECT pg_current_xact_id()").unwrap();
    a.simple_query("BEGIN").unwrap();
    assert_eq!(text(&mut a, "SELECT pg_snapshot_xmin(pg_current_snapshot())::text"), running);
    assert_eq!(text(&mut a, "SELECT string_agg(x::text, ',') FROM txid_snapshot_xip(txid_current_snapshot()) x"), running);
    assert_eq!(text(&mut a, "SELECT (txid_current() >= txid_snapshot_xmin(txid_current_snapshot()))::text"), "true");
    // A transaction never sees its own id in a snapshot as finished.
    assert_eq!(text(&mut a, "SELECT pg_visible_in_snapshot(pg_current_xact_id(), pg_current_snapshot())::text"), "false");
    assert_eq!(text(&mut a, "SELECT pg_visible_in_snapshot('1'::xid8, pg_current_snapshot())::text"), "true");
}
