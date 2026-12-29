//! Unit tests for `shell_describe`.
use super::{listing_sql, name_clause, quote_identifier, Listing};

#[test]
fn name_clause_checks_visibility_only_without_a_schema() {
    let visible = "pg_catalog.pg_type_is_visible(t.oid)";
    assert_eq!(
        name_clause("", "n.nspname", "t.typname", visible),
        format!("AND n.nspname <> 'pg_catalog' AND n.nspname <> 'information_schema' AND {visible}")
    );
    assert_eq!(name_clause("a*", "n.nspname", "t.typname", visible), format!("AND t.typname ~ '^a.*$' AND {visible}"));
    assert_eq!(name_clause("s.a*", "n.nspname", "t.typname", visible), "AND n.nspname ~ '^s$' AND t.typname ~ '^a.*$'");
}

#[test]
fn roles_hide_system_roles_unless_asked() {
    assert!(listing_sql(Listing::Roles, false, "").contains("rolname !~ '^pg_'"));
    assert!(!listing_sql(Listing::Roles, true, "").contains("rolname !~ '^pg_'"));
    assert!(listing_sql(Listing::Roles, false, "pg_x").contains("rolname ~ '^pg_x$'"));
}

#[test]
fn identifiers_are_quoted_only_when_needed() {
    assert_eq!(quote_identifier("users_1"), "users_1");
    assert_eq!(quote_identifier("Users"), "\"Users\"");
    assert_eq!(quote_identifier("a\"b"), "\"a\"\"b\"");
}
