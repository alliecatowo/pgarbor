use super::*;
use crate::vrel::{ScanContext, ScanRequest};
use crate::session::NullSessionInfo;
use crate::testing;
use pgarbor_types::IoConfig;

fn scan_rows(env: &CatalogEnv, oid: Oid) -> Vec<Row> {
    let io = IoConfig::default();
    let session = NullSessionInfo;
    let ctx = ScanContext { env, session: &session, io_config: &io };
    crate::vrel::scan(&ctx, oid, &ScanRequest::all()).unwrap()
}

fn col_idx(oid: Oid, name: &str) -> usize {
    builtin::system_rel(oid).unwrap().columns.iter().position(|c| c.name == name).unwrap()
}

fn text_at(row: &Row, idx: usize) -> Option<String> {
    match &row[idx] {
        Datum::Text(s) => Some(s.clone()),
        _ => None,
    }
}

#[test]
fn schemata_lists_builtin_schemas_in_oid_order() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let rows = scan_rows(&env, relid::IS_SCHEMATA);
    let name_idx = col_idx(relid::IS_SCHEMATA, "schema_name");
    let owner_idx = col_idx(relid::IS_SCHEMATA, "schema_owner");
    let names: Vec<String> = rows.iter().filter_map(|r| text_at(r, name_idx)).collect();
    assert_eq!(names, vec!["pg_catalog", "pg_toast", "public", "information_schema"]);
    let public = rows.iter().find(|r| text_at(r, name_idx).as_deref() == Some("public")).unwrap();
    assert_eq!(text_at(public, owner_idx).as_deref(), Some("pg_database_owner"));
}

#[test]
fn tables_show_system_tables_as_base_tables_and_views_as_views() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let rows = scan_rows(&env, relid::IS_TABLES);
    let schema_idx = col_idx(relid::IS_TABLES, "table_schema");
    let name_idx = col_idx(relid::IS_TABLES, "table_name");
    let type_idx = col_idx(relid::IS_TABLES, "table_type");
    let ins_idx = col_idx(relid::IS_TABLES, "is_insertable_into");
    let class = rows
        .iter()
        .find(|r| text_at(r, schema_idx).as_deref() == Some("pg_catalog") && text_at(r, name_idx).as_deref() == Some("pg_class"))
        .unwrap();
    assert_eq!(text_at(class, type_idx).as_deref(), Some("BASE TABLE"));
    assert_eq!(text_at(class, ins_idx).as_deref(), Some("YES"));
    let view = rows.iter().find(|r| text_at(r, name_idx).as_deref() == Some("pg_tables")).unwrap();
    assert_eq!(text_at(view, type_idx).as_deref(), Some("VIEW"));
    assert_eq!(text_at(view, ins_idx).as_deref(), Some("NO"));
}

#[test]
fn views_report_check_option_none() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let rows = scan_rows(&env, relid::IS_VIEWS);
    let name_idx = col_idx(relid::IS_VIEWS, "table_name");
    let opt_idx = col_idx(relid::IS_VIEWS, "check_option");
    let row = rows.iter().find(|r| text_at(r, name_idx).as_deref() == Some("pg_tables")).unwrap();
    assert_eq!(text_at(row, opt_idx).as_deref(), Some("NONE"));
}

#[test]
fn character_sets_has_one_utf8_row_for_the_database() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let rows = scan_rows(&env, relid::IS_CHARACTER_SETS);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(text_at(row, col_idx(relid::IS_CHARACTER_SETS, "character_set_name")).as_deref(), Some("UTF8"));
    assert_eq!(text_at(row, col_idx(relid::IS_CHARACTER_SETS, "character_repertoire")).as_deref(), Some("UCS"));
    assert_eq!(text_at(row, col_idx(relid::IS_CHARACTER_SETS, "form_of_use")).as_deref(), Some("UTF8"));
    assert_eq!(
        text_at(row, col_idx(relid::IS_CHARACTER_SETS, "default_collate_catalog")).as_deref(),
        Some("postgres")
    );
}

#[test]
fn catalog_name_is_the_current_database() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let rows = scan_rows(&env, relid::IS_INFORMATION_SCHEMA_CATALOG_NAME);
    assert_eq!(rows.len(), 1);
    assert_eq!(text_at(&rows[0], 0).as_deref(), Some("postgres"));
}

#[test]
fn enabled_roles_lists_every_role_for_a_superuser() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let rows = scan_rows(&env, relid::IS_ENABLED_ROLES);
    assert_eq!(rows.len(), env.snapshot().indexes().roles.len());
    let names: Vec<String> = rows.iter().filter_map(|r| text_at(r, 0)).collect();
    assert!(names.iter().any(|n| n == "postgres"));
}

#[test]
fn applicable_roles_include_database_owner_membership() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let rows = scan_rows(&env, relid::IS_APPLICABLE_ROLES);
    let grantee_idx = col_idx(relid::IS_APPLICABLE_ROLES, "grantee");
    let role_idx = col_idx(relid::IS_APPLICABLE_ROLES, "role_name");
    let grant_idx = col_idx(relid::IS_APPLICABLE_ROLES, "is_grantable");
    let row = rows
        .iter()
        .find(|r| {
            text_at(r, grantee_idx).as_deref() == Some("postgres")
                && text_at(r, role_idx).as_deref() == Some("pg_database_owner")
        })
        .unwrap();
    assert_eq!(text_at(row, grant_idx).as_deref(), Some("NO"));
    let admin = scan_rows(&env, relid::IS_ADMINISTRABLE_ROLE_AUTHORIZATIONS);
    assert!(admin.iter().all(|r| text_at(r, grant_idx).as_deref() == Some("YES")));
}

#[test]
fn collations_are_pg_catalog_no_pad() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    let rows = scan_rows(&env, relid::IS_COLLATIONS);
    assert!(!rows.is_empty());
    let schema_idx = col_idx(relid::IS_COLLATIONS, "collation_schema");
    let pad_idx = col_idx(relid::IS_COLLATIONS, "pad_attribute");
    for r in &rows {
        assert_eq!(text_at(r, schema_idx).as_deref(), Some("pg_catalog"));
        assert_eq!(text_at(r, pad_idx).as_deref(), Some("NO PAD"));
    }
}

#[test]
fn sequences_and_composite_views_are_empty_on_a_fresh_branch() {
    let (_kv, env) = testing::bootstrapped().unwrap();
    assert!(scan_rows(&env, relid::IS_SEQUENCES).is_empty());
    assert!(scan_rows(&env, relid::IS_USER_DEFINED_TYPES).is_empty());
    assert!(scan_rows(&env, relid::IS_ATTRIBUTES).is_empty());
}
