//! `ALTER DEFAULT PRIVILEGES` (PG `aclchk.c`: `ExecAlterDefaultPrivilegesStmt`, `SetDefaultACL`,
//! `get_user_default_acl`). Entries are `ExtObject::DefaultAcl` rows; they are applied to the objects
//! a DDL statement created when that statement finishes.

use crate::acl::{self, AclObject, RoleGraph};
use crate::ddl::spec::DefaultPrivilegesSpec;
use crate::errors;
use crate::model::ext::DefaultAcl;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// `defaclobjtype` of an object kind that has default privileges.
fn objtype_code(kind: AclObject) -> Result<u8> {
    match kind {
        AclObject::Table => Ok(b'r'),
        AclObject::Sequence => Ok(b'S'),
        AclObject::Function => Ok(b'f'),
        AclObject::Type => Ok(b'T'),
        AclObject::Schema => Ok(b'n'),
        AclObject::LargeObject => Ok(b'L'),
        _ => Err(PgError::internal("object kind without default privileges")),
    }
}

/// The plural PostgreSQL uses in "default privileges on new ...".
fn objtype_plural(code: u8) -> &'static str {
    match code {
        b'r' => "relations",
        b'S' => "sequences",
        b'f' => "functions",
        b'T' => "types",
        b'L' => "large objects",
        _ => "schemas",
    }
}

fn find(snap: &CatalogSnapshot, role: Oid, namespace: Oid, objtype: u8) -> Option<&DefaultAcl> {
    snap.default_acls().find(|d| d.role == role && d.namespace == namespace && d.objtype == objtype)
}

impl<'a> CatalogTxn<'a> {
    /// Apply one `ALTER DEFAULT PRIVILEGES` statement.
    pub fn alter_default_privileges(&mut self, spec: &DefaultPrivilegesSpec) -> Result<()> {
        let current = self.current_user();
        let roles = if spec.roles.is_empty() { vec![current] } else { spec.roles.clone() };
        let schemas = if spec.schemas.is_empty() { vec![0] } else { spec.schemas.clone() };
        let objtype = objtype_code(spec.kind)?;
        let privileges = spec.privileges.unwrap_or_else(|| spec.kind.all_privileges());
        for role in roles {
            let snap = self.snapshot()?;
            let graph = RoleGraph::build(&snap, self.env()?.database())?;
            if role != current && !graph.has_privs_of_role(current, role)? {
                return Err(PgError::new(
                    SqlState::INSUFFICIENT_PRIVILEGE,
                    "permission denied to change default privileges",
                ));
            }
            for &namespace in &schemas {
                let snap = self.snapshot()?;
                // A per-schema entry only adds to the global one, so it starts empty.
                let base = if namespace == 0 { acl::acldefault(spec.kind, role)? } else { Vec::new() };
                let existing = find(&snap, role, namespace, objtype).cloned();
                let old = existing.as_ref().map_or_else(|| base.clone(), |d| d.acl.clone());
                let change = acl::DefaultAclChange {
                    role,
                    privileges,
                    grantees: &spec.grantees,
                    is_grant: spec.is_grant,
                    grant_option: spec.grant_option,
                    cascade: spec.cascade,
                };
                let new = acl::merge_default_acl(&graph, old, &change)?;
                if acl::same_items(&new, &base) {
                    if let Some(d) = existing {
                        self.remove(ObjKind::Ext, d.oid)?;
                    }
                } else {
                    let oid = match existing {
                        Some(d) => d.oid,
                        None => self.new_oid()?,
                    };
                    self.put_ext(ExtObject::DefaultAcl(DefaultAcl { oid, role, namespace, objtype, acl: new }))?;
                }
            }
        }
        Ok(())
    }

    /// Remember an object that this statement is about to insert for the first time.
    pub(crate) fn note_created_for_default_acl(&mut self, obj: &CatalogObject) {
        let oid = obj.oid();
        let is_new = match obj {
            CatalogObject::Namespace(_) => !self.data.namespaces.contains_key(&oid),
            CatalogObject::Relation(_) => !self.data.relations.contains_key(&oid),
            CatalogObject::Sequence(_) => !self.data.sequences.contains_key(&oid),
            CatalogObject::Type(_) => !self.data.types.contains_key(&oid),
            CatalogObject::Function(_) => !self.data.functions.contains_key(&oid),
            _ => false,
        };
        if is_new && !self.removed.contains(&oid) {
            self.created_for_acl.push((obj.kind(), oid));
        }
    }

    /// Give the objects created by this statement their default privileges, and drop the entries of
    /// schemas that no longer exist.
    pub(crate) fn apply_default_acls(&mut self) -> Result<()> {
        if self.data.ext.values().all(|e| !matches!(e, ExtObject::DefaultAcl(_))) {
            return Ok(());
        }
        let orphans: Vec<Oid> = self
            .data
            .ext
            .values()
            .filter_map(|e| match e {
                ExtObject::DefaultAcl(d) if d.namespace != 0 && self.removed.contains(&d.namespace) => Some(d.oid),
                _ => None,
            })
            .collect();
        for oid in orphans {
            self.remove(ObjKind::Ext, oid)?;
        }
        for (kind, oid) in std::mem::take(&mut self.created_for_acl) {
            match kind {
                ObjKind::Namespace => {
                    let Some(mut n) = self.data.namespaces.get(&oid).cloned() else { continue };
                    // Temporary schemas are made without default privileges.
                    if n.acl.is_none() && !n.name.starts_with("pg_") {
                        n.acl = self.default_acl_for(AclObject::Schema, n.owner, 0)?;
                        if n.acl.is_some() {
                            self.put(CatalogObject::Namespace(n))?;
                        }
                    }
                }
                ObjKind::Relation => {
                    let Some(mut r) = self.data.relations.get(&oid).cloned() else { continue };
                    if r.kind == RelKind::CompositeType {
                        // Only a composite type's row type counts as created; a table's gets no defaults.
                        let acl = self.default_acl_for(AclObject::Type, r.owner, r.namespace)?;
                        if acl.is_some() {
                            self.store_type_acl(r.rowtype, acl)?;
                        }
                    } else if r.acl.is_none() && r.kind != RelKind::Index {
                        r.acl = self.default_acl_for(AclObject::Table, r.owner, r.namespace)?;
                        if r.acl.is_some() {
                            self.put(CatalogObject::Relation(r))?;
                        }
                    }
                }
                ObjKind::Sequence => {
                    let Some(mut s) = self.data.sequences.get(&oid).cloned() else { continue };
                    if s.acl.is_none() {
                        s.acl = self.default_acl_for(AclObject::Sequence, s.owner, s.namespace)?;
                        if s.acl.is_some() {
                            self.put(CatalogObject::Sequence(s))?;
                        }
                    }
                }
                ObjKind::Type => {
                    let Some(mut t) = self.data.types.get(&oid).cloned() else { continue };
                    if t.acl.is_none() {
                        t.acl = self.default_acl_for(AclObject::Type, t.owner, t.namespace)?;
                        if t.acl.is_some() {
                            self.put(CatalogObject::Type(t))?;
                        }
                    }
                }
                ObjKind::Function => {
                    let Some(mut f) = self.data.functions.get(&oid).cloned() else { continue };
                    if f.acl.is_none() {
                        f.acl = self.default_acl_for(AclObject::Function, f.owner, f.namespace)?;
                        if f.acl.is_some() {
                            self.put(CatalogObject::Function(f))?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Give a new large object its owner's default privileges.
    pub fn apply_large_object_default_acl(&mut self, oid: Oid, owner: Oid) -> Result<()> {
        if let Some(acl) = self.default_acl_for(AclObject::LargeObject, owner, 0)? {
            crate::large_object::put_acl(&mut *self.store, oid, Some(&acl))?;
        }
        Ok(())
    }

    fn default_acl_for(&mut self, kind: AclObject, owner: Oid, namespace: Oid) -> Result<Option<Acl>> {
        let code = objtype_code(kind)?;
        let snap = self.snapshot()?;
        let global = find(&snap, owner, 0, code).map(|d| &d.acl);
        let schema = if namespace == 0 { None } else { find(&snap, owner, namespace, code).map(|d| &d.acl) };
        let graph = RoleGraph::build(&snap, self.env()?.database())?;
        acl::user_default_acl(&graph, kind, owner, global, schema)
    }

    /// The `DROP ROLE` detail lines for default privileges that own or mention `role`.
    pub(crate) fn default_acl_role_dependencies(&self, snap: &CatalogSnapshot, role: Oid) -> Vec<(Oid, String)> {
        let mut entries: Vec<&DefaultAcl> = snap.default_acls().collect();
        entries.sort_by_key(|d| d.oid);
        let mut lines = Vec::new();
        for d in entries {
            let prefix = if d.role == role {
                "owner of"
            } else if d.acl.iter().any(|a| a.grantee == role || a.grantor == role) {
                "privileges for"
            } else {
                continue;
            };
            let owner = snap.role_name(d.role).map(str::to_string).unwrap_or_else(|| d.role.to_string());
            let mut line = format!(
                "{prefix} default privileges on new {} belonging to role {owner}",
                objtype_plural(d.objtype)
            );
            if let Some(n) = snap.namespace(d.namespace) {
                line.push_str(&format!(" in schema {}", n.name));
            }
            lines.push((d.oid, line));
        }
        lines
    }

    /// `DROP OWNED BY`: the roles' entries go away, and other entries lose their grants to them.
    pub(crate) fn drop_owned_default_acls(&mut self, roles: &[Oid]) -> Result<()> {
        let entries: Vec<DefaultAcl> = self.snapshot()?.default_acls().cloned().collect();
        for mut d in entries {
            if roles.contains(&d.role) {
                self.remove(ObjKind::Ext, d.oid)?;
                continue;
            }
            let before = d.acl.len();
            d.acl.retain(|a| !roles.contains(&a.grantee));
            if d.acl.len() == before {
                continue;
            }
            let kind = match d.objtype {
                b'r' => AclObject::Table,
                b'S' => AclObject::Sequence,
                b'f' => AclObject::Function,
                b'T' => AclObject::Type,
                b'n' => AclObject::Schema,
                b'L' => AclObject::LargeObject,
                _ => return Err(errors::cache_lookup_failed("default ACL", d.oid)),
            };
            let base = if d.namespace == 0 { acl::acldefault(kind, d.role)? } else { Vec::new() };
            if acl::same_items(&d.acl, &base) {
                self.remove(ObjKind::Ext, d.oid)?;
            } else {
                self.put_ext(ExtObject::DefaultAcl(d))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    #[test]
    fn defaults_reach_new_schemas_and_block_nothing_after_being_restored() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let spec = |is_grant| DefaultPrivilegesSpec {
            roles: Vec::new(),
            schemas: Vec::new(),
            kind: AclObject::Schema,
            is_grant,
            grant_option: false,
            privileges: Some(acl_mode::USAGE),
            grantees: vec![0],
            cascade: false,
        };
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.alter_default_privileges(&spec(true))?;
            let owner = t.current_user();
            t.create_schema("granted", owner, false).map(|_| ())
        })?;
        let snap = env.snapshot();
        assert_eq!(snap.default_acls().count(), 1);
        let public = |acl: Option<&Acl>| acl.is_some_and(|a| a.iter().any(|i| i.grantee == 0));
        assert!(public(snap.namespace_by_name("granted").and_then(|n| n.acl.as_ref())));

        // Back at the hardwired default the entry goes away.
        let (_, env) = testing::run(&mut kv, &env, |t| t.alter_default_privileges(&spec(false)))?;
        assert_eq!(env.snapshot().default_acls().count(), 0);
        Ok(())
    }
}
