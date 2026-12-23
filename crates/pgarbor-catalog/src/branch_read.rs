//! Reading relations of another branch (`pgarbor_table_at`).

use std::fmt::Write;
use std::sync::Arc;

use pgarbor_common::{BranchId, PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;

use crate::env::CatalogEnv;
use crate::model::{RelKind, Relation};

/// Committed catalogs of the branches in the database file, as the session's role and search path
/// see them.
// CONTRACT
pub trait BranchCatalogs: std::fmt::Debug + Send + Sync {
    /// The branch now named `branch`: its id and catalog.
    fn env(&self, branch: &str) -> Result<(BranchId, CatalogEnv)>;
}

/// The relation `table` names on `branch`, looked up with `env`'s search path and role.
pub fn resolve_on_branch(env: &CatalogEnv, other: &CatalogEnv, branch: &str, table: &str) -> Result<Relation> {
    let names = crate::typeenv::parse_names(table, env.database_text().encoding)?;
    let (schema, name) = match names.as_slice() {
        [name] => (None, name.as_str()),
        [schema, name] => (Some(schema.as_str()), name.as_str()),
        _ => return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("improper relation name (too many dotted names): {table}"))),
    };
    let rel = other.resolve_relation(schema, name).map_err(|e| {
        if e.sqlstate == SqlState::UNDEFINED_TABLE {
            PgError::new(SqlState::UNDEFINED_TABLE, format!("relation \"{table}\" does not exist on branch \"{branch}\""))
        } else {
            e
        }
    })?;
    if rel.kind == RelKind::CompositeType || rel.is_virtual() {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot read \"{table}\" from another branch")));
    }
    // A type defined by users must mean the same here as there, or its values would be misread.
    for column in rel.columns.iter().filter(|c| !c.dropped) {
        if !same_type(env, other, column.type_id.oid) {
            return Err(PgError::unimplemented(
                "feat-sql",
                &format!("column \"{}\" of a type that differs between the branches", column.name),
            ));
        }
    }
    Ok(rel.clone())
}

fn same_type(env: &CatalogEnv, other: &CatalogEnv, oid: u32) -> bool {
    if oid < pgarbor_common::FIRST_NORMAL_OID {
        return true;
    }
    let (Some(a), Some(b)) = (env.type_info(oid), other.type_info(oid)) else { return false };
    if a != b {
        return false;
    }
    let labels = |e: &CatalogEnv| e.enum_labels_of(oid).ok().flatten();
    // Row types of tables are refused: their fields can change while the type entry does not.
    a.relid == 0
        && labels(env) == labels(other)
        && (a.elem == 0 || same_type(env, other, a.elem))
        && (a.basetype == 0 || same_type(env, other, a.basetype))
}

/// Branch and relation identity and names and types of the live columns, to detect changes after
/// planning. Sibling branches can reuse both a name and an OID, so the branch id is part of it.
pub fn relation_shape(branch: BranchId, rel: &Relation) -> String {
    let mut shape = format!("{branch} {} {} {:?}: ", rel.oid, rel.namespace, rel.name);
    for column in rel.columns.iter().filter(|c| !c.dropped) {
        // Writing to a String cannot fail.
        let _ = write!(shape, "{:?} {} {},", column.name, column.type_id.oid, column.type_id.typmod);
    }
    shape
}

/// Shared handle carried by the environment.
pub type BranchCatalogsRef = Arc<dyn BranchCatalogs>;
