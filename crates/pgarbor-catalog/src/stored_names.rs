//! Name resolution for re-binding STORED query text (materialized view refresh).
//!
//! PostgreSQL stores parsed trees, so a stored query keeps the identity of every object it names.
//! PGArbor stores canonical text: names that were visible when it was written are unqualified. In a
//! stored-text env an unqualified name therefore resolves only to `pg_catalog` or to an object in the
//! expression's recorded dependencies, never through the current search_path. A name that cannot be
//! tied to exactly one of those fails, so a changed binding is never used silently.
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data;
use pgarbor_types::text::format::quote_identifier;

use crate::env::CatalogEnv;
use crate::model::{ObjClass, ObjectAddress};

#[derive(Debug)]
pub(crate) struct Frame {
    sql: String,
    deps: Vec<ObjectAddress>,
}

pub(crate) type Frames = Arc<Mutex<Vec<Frame>>>;

fn lock(frames: &Frames) -> MutexGuard<'_, Vec<Frame>> {
    frames.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn frames(sql: &str, deps: &[ObjectAddress]) -> Frames {
    Arc::new(Mutex::new(vec![Frame { sql: sql.to_string(), deps: deps.to_vec() }]))
}

/// Restores the enclosing stored expression's names when dropped.
#[must_use]
pub struct StoredScope(Frames);

impl Drop for StoredScope {
    fn drop(&mut self) {
        lock(&self.0).pop();
    }
}

/// `schema.name` occurs in `sql` as a whole identifier pair.
fn written_qualified(sql: &str, schema: &str, name: &str) -> bool {
    let quote = |s: &str| quote_identifier(s).unwrap_or_else(|_| s.to_string());
    let needle = format!("{}.{}", quote(schema), quote(name));
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$' || c == '"';
    sql.match_indices(&needle).any(|(i, _)| {
        !sql[..i].chars().next_back().is_some_and(ident) && !sql[i + needle.len()..].chars().next().is_some_and(ident)
    })
}

impl CatalogEnv {
    /// Enter a nested stored expression (a view or policy inside a stored query). No effect unless
    /// this env already resolves stored names.
    pub fn enter_stored(&self, sql: &str, deps: &[ObjectAddress]) -> Option<StoredScope> {
        let frames = self.stored.as_ref()?;
        lock(frames).push(Frame { sql: sql.to_string(), deps: deps.to_vec() });
        Some(StoredScope(frames.clone()))
    }

    /// Recorded dependencies of `class` in the innermost stored expression.
    pub(crate) fn stored_deps(&self, class: ObjClass) -> Option<Vec<Oid>> {
        let frames = lock(self.stored.as_ref()?);
        let frame = frames.last()?;
        let mut out: Vec<Oid> = Vec::new();
        for dep in frame.deps.iter().filter(|d| d.class == class) {
            if !out.contains(&dep.oid) {
                out.push(dep.oid);
            }
        }
        Some(out)
    }

    /// Drop the candidates the text writes schema-qualified (an unqualified name is not them), but
    /// only when there is something else the unqualified name could mean.
    pub(crate) fn unqualified_candidates(&self, name: &str, mut found: Vec<(Oid, Oid)>, builtin: bool) -> Vec<Oid> {
        if found.len() > 1 || builtin {
            let sql = self.stored.as_ref().and_then(|f| lock(f).last().map(|f| f.sql.clone())).unwrap_or_default();
            found.retain(|(_, ns)| {
                let schema = self.snapshot().namespace(*ns).map(|n| n.name.as_str()).unwrap_or("");
                !written_qualified(&sql, schema, name)
            });
        }
        found.into_iter().map(|(oid, _)| oid).collect()
    }

    /// The single object an unqualified `name` means among `(oid, namespace)` candidates.
    pub(crate) fn unique_stored(&self, name: &str, found: Vec<(Oid, Oid)>, builtin: bool) -> Result<Option<Oid>> {
        let left = self.unqualified_candidates(name, found, builtin);
        match left.as_slice() {
            [] => Ok(None),
            [oid] => Ok(Some(*oid)),
            _ => Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot tell which \"{name}\" the stored definition refers to"),
            )
            .with_hint("Drop and re-create the object that holds this definition.")),
        }
    }

    /// Relation or sequence named `name` among the recorded dependencies.
    pub(crate) fn stored_class(&self, name: &str) -> Result<Option<Oid>> {
        let Some(deps) = self.stored_deps(ObjClass::Relation) else { return Ok(None) };
        let found = deps
            .into_iter()
            .filter_map(|oid| self.snapshot().class_identity(oid).filter(|c| c.1 == name).map(|c| (oid, c.0)))
            .collect();
        let builtin = crate::builtin::system_rel_by_name(crate::builtin::PG_CATALOG_NAMESPACE, name).is_some();
        self.unique_stored(name, found, builtin)
    }

    /// User type named `name` among the recorded dependencies (or the element of a recorded array).
    pub(crate) fn stored_type(&self, name: &str) -> Result<Option<Oid>> {
        let Some(mut deps) = self.stored_deps(ObjClass::Type) else { return Ok(None) };
        let elements: Vec<Oid> = deps
            .iter()
            .filter_map(|oid| pgarbor_types::registry::element_type_of(self, *oid))
            .filter(|oid| *oid != 0)
            .collect();
        deps.extend(elements);
        let mut found: Vec<(Oid, Oid)> = Vec::new();
        for oid in deps {
            if let Some((ns, type_name)) = self.type_identity(oid) {
                if type_name == name && !found.contains(&(oid, ns)) {
                    found.push((oid, ns));
                }
            }
        }
        let builtin = catalog_data::TYPES
            .iter()
            .any(|t| t.namespace == crate::builtin::PG_CATALOG_NAMESPACE && t.name == name);
        self.unique_stored(name, found, builtin)
    }
}
