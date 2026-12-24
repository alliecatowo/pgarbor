//! `pg_class.relacl` and `pg_attribute.attacl` of the built-in relations as initdb leaves them: owner
//! rights for the bootstrap superuser, `SELECT` for PUBLIC except on the relations `system_views.sql`
//! and `information_schema.sql` keep private. Oracle: `select relname, relacl from pg_class` (18.6).

use super::{BOOTSTRAP_SUPERUSER, INFORMATION_SCHEMA_NAMESPACE, PG_CATALOG_NAMESPACE};
use crate::acl::RESTRICTED_CATALOGS;
use crate::model::{acl_mode, Acl, AclItem};

const PG_READ_ALL_STATS: u32 = 3375;

/// `information_schema` relations initdb grants nothing on (their ACL is NULL).
const UNGRANTED: &[&str] = &[
    "sql_parts",
    "_pg_foreign_data_wrappers",
    "_pg_foreign_servers",
    "_pg_foreign_table_columns",
    "_pg_foreign_tables",
    "_pg_user_mappings",
    "transforms",
];

fn item(grantee: u32, privileges: u32) -> AclItem {
    AclItem { grantee, grantor: BOOTSTRAP_SUPERUSER, privileges, grant_options: 0 }
}

/// `relacl` of the built-in table or view `name` (None = NULL).
pub fn initial_relation_acl(namespace: u32, name: &str) -> Option<Acl> {
    if namespace == INFORMATION_SCHEMA_NAMESPACE && UNGRANTED.contains(&name) {
        return None;
    }
    let mut acl = vec![item(BOOTSTRAP_SUPERUSER, acl_mode::ALL_RELATION)];
    let restricted = RESTRICTED_CATALOGS.iter().find(|(n, ..)| *n == name);
    match restricted {
        _ if namespace != PG_CATALOG_NAMESPACE => acl.push(item(0, acl_mode::SELECT)),
        Some(&(_, _, true)) => acl.push(item(PG_READ_ALL_STATS, acl_mode::SELECT)),
        Some(_) => {}
        None if name == "pg_subscription" => {}
        None if name == "pg_settings" => acl.push(item(0, acl_mode::SELECT | acl_mode::UPDATE)),
        None => acl.push(item(0, acl_mode::SELECT)),
    }
    Some(acl)
}

/// `attacl` of a column of a built-in relation: PUBLIC reads all of `pg_subscription` but `subconninfo`.
pub fn initial_column_acl(name: &str, column: &str) -> Option<Acl> {
    (name == "pg_subscription" && column != "subconninfo").then(|| vec![item(0, acl_mode::SELECT)])
}
