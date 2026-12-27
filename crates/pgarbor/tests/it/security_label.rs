//! SECURITY LABEL with a registered provider (PG `ExecSecLabelStmt`, `SetSecurityLabel`). The
//! provider is registered in this test binary only, so the default server stays without providers.
use crate::support;
use std::sync::Arc;

use pgarbor::Database;
use pgarbor_catalog::seclabel::register_label_provider;
use pgarbor_common::{PgError, SqlState};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn text(s: &str) -> Datum {
    Datum::Text(s.to_string())
}

#[test]
fn a_registered_provider_stores_replaces_removes_and_forgets_labels() {
    register_label_provider(
        "test_provider",
        Arc::new(|_addr, label| match label {
            Some(l) if l.starts_with("reject") => Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "label rejected")),
            _ => Ok(()),
        }),
    );
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE sl_lab (id int4, c text)");
    execute(&mut s, "SECURITY LABEL ON TABLE sl_lab IS 'label-one'");
    assert_eq!(
        rows(&mut s, "SELECT provider, label FROM pg_seclabel WHERE objoid = 'sl_lab'::regclass"),
        vec![vec![text("test_provider"), text("label-one")]]
    );
    execute(&mut s, "SECURITY LABEL ON TABLE sl_lab IS 'label-two'");
    assert_eq!(
        rows(&mut s, "SELECT label FROM pg_seclabel WHERE objoid = 'sl_lab'::regclass"),
        vec![vec![text("label-two")]],
        "a second label of the same provider replaces the first"
    );
    assert_eq!(
        rows(&mut s, "SELECT objtype, objname, provider, label FROM pg_seclabels WHERE objoid = 'sl_lab'::regclass"),
        vec![vec![text("table"), text("sl_lab"), text("test_provider"), text("label-two")]]
    );
    let vetoed = s.simple_query("SECURITY LABEL ON TABLE sl_lab IS 'reject-me'").unwrap_err();
    assert_eq!((vetoed.sqlstate, vetoed.message.as_str()), (SqlState::INVALID_PARAMETER_VALUE, "label rejected"));
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_seclabel WHERE objoid = 'sl_lab'::regclass"), vec![vec![Datum::Int8(1)]]);
    execute(&mut s, "SECURITY LABEL ON TABLE sl_lab IS NULL");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_seclabel WHERE objoid = 'sl_lab'::regclass"), vec![vec![Datum::Int8(0)]]);
    execute(&mut s, "SECURITY LABEL ON TABLE sl_lab IS 'label-three'");
    execute(&mut s, "DROP TABLE sl_lab");
    execute(&mut s, "CREATE TABLE sl_lab (id int4)");
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM pg_seclabel WHERE objoid = 'sl_lab'::regclass"),
        vec![vec![Datum::Int8(0)]],
        "a dropped object takes its labels with it"
    );
    let missing = s.simple_query("SECURITY LABEL ON TABLE no_such_table IS 'x'").unwrap_err();
    assert_eq!(missing.sqlstate, SqlState::UNDEFINED_TABLE);
    let unnamed = s.simple_query("SECURITY LABEL FOR other_provider ON TABLE sl_lab IS 'x'").unwrap_err();
    assert_eq!(unnamed.message, "security label provider \"other_provider\" is not loaded");
    execute(&mut s, "CREATE ROLE sl_user");
    execute(&mut s, "SET ROLE sl_user");
    let not_owner = s.simple_query("SECURITY LABEL ON TABLE sl_lab IS 'x'").unwrap_err();
    assert_eq!((not_owner.sqlstate, not_owner.message.as_str()), (SqlState::INSUFFICIENT_PRIVILEGE, "must be owner of table sl_lab"));
    let not_owner_column = s.simple_query("SECURITY LABEL ON COLUMN sl_lab.id IS 'x'").unwrap_err();
    assert_eq!(not_owner_column.message, "must be owner of relation sl_lab");
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "CREATE DOMAIN sl_dom AS int");
    execute(&mut s, "SECURITY LABEL ON DOMAIN sl_dom IS 'dom-label'");
    assert_eq!(
        rows(&mut s, "SELECT objtype, objname, label FROM pg_seclabels WHERE objname = 'sl_dom'"),
        vec![vec![text("domain"), text("sl_dom"), text("dom-label")]]
    );
    execute(&mut s, "SECURITY LABEL ON COLUMN sl_lab.id IS 'col-label'");
    assert_eq!(
        rows(&mut s, "SELECT objtype, objname, label FROM pg_seclabels WHERE objoid = 'sl_lab'::regclass AND objsubid = 1"),
        vec![vec![text("column"), text("sl_lab.id"), text("col-label")]]
    );
    let no_column = s.simple_query("SECURITY LABEL ON COLUMN sl_lab.nope IS 'x'").unwrap_err();
    assert_eq!((no_column.sqlstate, no_column.message.as_str()), (SqlState::UNDEFINED_COLUMN, "column \"nope\" of relation \"sl_lab\" does not exist"));
    execute(&mut s, "CREATE SEQUENCE sl_seq");
    let on_sequence = s.simple_query("SECURITY LABEL ON COLUMN sl_seq.last_value IS 'x'").unwrap_err();
    assert_eq!(on_sequence.message, "cannot set security label on relation \"sl_seq\"");
    assert_eq!(on_sequence.detail.as_deref(), Some("This operation is not supported for sequences."));
    execute(&mut s, "ALTER TABLE sl_lab DROP COLUMN id");
    assert_eq!(rows(&mut s, "SELECT label FROM pg_seclabel WHERE objoid = 'sl_lab'::regclass AND objsubid = 1"), Vec::<Vec<Datum>>::new());
}
