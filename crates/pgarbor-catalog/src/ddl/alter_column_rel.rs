//! Relation rename, schema move, and ownership `CatalogTxn` methods split from `alter_column.rs`.

use super::*;

impl<'a> CatalogTxn<'a> {
    /// RENAME TO for table/view/matview/sequence/index/composite type relations.
    // CONTRACT
    pub fn rename_relation(&mut self, rel: Oid, new_name: &str, rewriter: &dyn ExprRewriter) -> Result<()> {
        let before = self.env()?;
        let snap = self.snapshot()?;
        let (ns, old_name, kind) = match snap.class_identity(rel) {
            Some((n, s, k)) => (n, s.to_string(), k),
            None => return Err(errors::cache_lookup_failed("relation", rel)),
        };
        if matches!(kind, RelKind::Index | RelKind::PartitionedIndex) && !self.is_system_class(rel) {
            // Index rename also renames the owning constraint (`ddl::index`).
            return self.rename_index(rel, new_name);
        }
        self.require_owner(&ObjectAddress::relation(rel))?;
        if kind == RelKind::Toast && self.system_table_mods {
            return self.rename_toast(rel, new_name, false);
        }
        if self.is_system_class(rel) {
            return Err(errors::system_catalog_permission(&old_name));
        }
        if kind == RelKind::Toast {
            return Err(errors::alter_action_not_supported("RENAME", &old_name, kind_plural(kind)));
        }
        // PG `RenameType` asks for the ownership of the type alone.
        if kind != RelKind::CompositeType {
            self.require_schema_create(ns)?;
        }
        if kind.has_rowtype() {
            // pg_class clash (42P07) and the rowtype name in pg_type (an auto array type is moved aside).
            self.check_new_relation_name(ns, new_name, false)?;
        } else if snap.class_in_namespace(ns, new_name).is_some() {
            return Err(errors::relation_already_exists(new_name));
        }

        if kind == RelKind::Sequence {
            let n = new_name.to_string();
            self.update_sequence(rel, |s| {
                s.name = n;
                Ok(())
            })?;
        } else {
            // Array type name: PG renames the array type to makeArrayTypeName(new). If the clash
            // handling above already moved this relation's own array out of the way (renaming `foo`
            // to `_foo`), keep that name.
            let before = snap.relation(rel).and_then(|r| r.array_type_name.clone());
            let snap2 = self.snapshot()?;
            let after = snap2.relation(rel).and_then(|r| r.array_type_name.clone());
            let array_name = if after != before {
                after
            } else if kind.has_rowtype() {
                let chosen = naming::choose_array_type_name(&snap2, ns, new_name, &[])?;
                if chosen == naming::array_type_name(new_name) {
                    None
                } else {
                    Some(chosen)
                }
            } else {
                None
            };
            let n = new_name.to_string();
            self.update_relation(rel, |r| {
                r.name = n;
                r.array_type_name = array_name;
                Ok(())
            })?;
        }

        let rowtype = self.snapshot()?.relation(rel).map_or(0, |r| r.rowtype);
        let depends = |_, on: &[ObjectAddress]| {
            on.iter().any(|d| match d.class {
                ObjClass::Relation => d.oid == rel,
                ObjClass::Type => rowtype != 0 && d.oid == rowtype,
                _ => false,
            })
        };
        self.rewrite_dependent_queries(&before, &depends, rewriter)?;
        let change = NameChange::Relation { oid: rel, old: old_name.clone(), new: new_name.to_string() };
        self.rewrite_dependents(&[ObjectAddress::relation(rel)], &change, rewriter)?;
        if kind.has_rowtype() {
            let rowtype = self.snapshot()?.relation(rel).map(|r| r.rowtype).unwrap_or(0);
            if rowtype != 0 {
                let snap = self.snapshot()?;
                let schema = snap
                    .relation(rel)
                    .and_then(|r| snap.namespace(r.namespace))
                    .map(|n| n.name.clone())
                    .ok_or_else(|| errors::cache_lookup_failed("relation", rel))?;
                let tchange = NameChange::Type {
                    oid: rowtype,
                    old_schema: schema.clone(),
                    old: old_name,
                    new_schema: schema,
                    new: new_name.to_string(),
                };
                self.rewrite_dependents(&[ObjectAddress::type_(rowtype)], &tchange, rewriter)?;
            }
        }
        Ok(())
    }

    /// SET SCHEMA.
    // CONTRACT
    pub fn set_relation_schema(&mut self, rel: Oid, new_schema: Oid, rewriter: &dyn ExprRewriter) -> Result<()> {
        let before = self.env()?;
        let snap = self.snapshot()?;
        let (old_ns, name, kind) = match snap.class_identity(rel) {
            Some((n, s, k)) => (n, s.to_string(), k),
            None => return Err(errors::cache_lookup_failed("relation", rel)),
        };
        self.require_owner(&ObjectAddress::relation(rel))?;
        if self.is_system_class(rel) {
            return Err(errors::system_catalog_permission(&name));
        }
        let unmovable = |m: String, hint: &str| PgError::new(SqlState::WRONG_OBJECT_TYPE, m).with_hint(hint);
        match kind {
            RelKind::Toast => {
                return Err(unmovable(format!("cannot change schema of TOAST table \"{name}\""), "Change the schema of the table instead."));
            }
            RelKind::Index | RelKind::PartitionedIndex => {
                return Err(unmovable(format!("cannot change schema of index \"{name}\""), "Change the schema of the table instead."));
            }
            RelKind::Sequence => {
                if let Some(seq) = snap.sequence(rel)
                    && (seq.owned_by.is_some() || seq.identity) {
                        let table_name = seq
                            .owned_by
                            .and_then(|(t, _)| snap.class_identity(t).map(|(_, n, _)| n.to_string()))
                            .unwrap_or_default();
                        return Err(PgError::new(
                            SqlState::FEATURE_NOT_SUPPORTED,
                            "cannot move an owned sequence into another schema",
                        )
                        .with_detail(format!("Sequence \"{name}\" is linked to table \"{table_name}\".")));
                    }
            }
            _ => {}
        }

        let new_ns_name = match snap.namespace(new_schema) {
            Some(n) => n.name.clone(),
            None => return Err(errors::cache_lookup_failed("schema", new_schema)),
        };
        self.require_schema_create(new_schema)?;
        let old_ns_name = snap.namespace(old_ns).map(|n| n.name.clone()).unwrap_or_default();
        if is_temp_schema_name(&new_ns_name) || is_temp_schema_name(&old_ns_name) {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "cannot move objects into or out of temporary schemas",
            ));
        }
        if new_schema == crate::builtin::PG_TOAST_NAMESPACE || old_ns == crate::builtin::PG_TOAST_NAMESPACE {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "cannot move objects into or out of TOAST schema",
            ));
        }
        if old_ns == new_schema {
            return Ok(());
        }

        // Everything that moves with the relation.
        let idx_moves: Vec<(Oid, String)> = snap.indexes_of(rel).iter().map(|i| (i.oid, i.name.clone())).collect();
        let seq_moves: Vec<(Oid, String)> = snap
            .data()
            .sequences
            .values()
            .filter(|s| s.owned_by.map(|(t, _)| t) == Some(rel))
            .map(|s| (s.oid, s.name.clone()))
            .collect();
        let con_moves: Vec<Oid> = snap.constraints_of(rel).iter().map(|c| c.oid).collect();

        let clash = |n: &str| -> Option<PgError> {
            if snap.class_in_namespace(new_schema, n).is_some() {
                Some(PgError::new(
                    SqlState::DUPLICATE_TABLE,
                    format!("relation \"{n}\" already exists in schema \"{new_ns_name}\""),
                ))
            } else {
                None
            }
        };
        if let Some(e) = clash(&name) {
            return Err(e);
        }
        for (_, n) in idx_moves.iter().chain(seq_moves.iter()) {
            if let Some(e) = clash(n) {
                return Err(e);
            }
        }
        if kind.has_rowtype() {
            self.resolve_type_name_clash(new_schema, &name)?;
        }

        // Apply.
        if kind == RelKind::Sequence {
            self.update_sequence(rel, |s| {
                s.namespace = new_schema;
                Ok(())
            })?;
        } else {
            let array_name = if kind.has_rowtype() {
                let snap2 = self.snapshot()?;
                let chosen = naming::choose_array_type_name(&snap2, new_schema, &name, &[])?;
                if chosen == naming::array_type_name(&name) {
                    None
                } else {
                    Some(chosen)
                }
            } else {
                None
            };
            self.update_relation(rel, |r| {
                r.namespace = new_schema;
                if r.kind.has_rowtype() {
                    r.array_type_name = array_name;
                }
                Ok(())
            })?;
        }
        for (oid, _) in &idx_moves {
            self.update_index(*oid, |i| {
                i.namespace = new_schema;
                Ok(())
            })?;
        }
        for (oid, _) in &seq_moves {
            self.update_sequence(*oid, |s| {
                s.namespace = new_schema;
                Ok(())
            })?;
        }
        for oid in &con_moves {
            self.update_constraint(*oid, |c| {
                c.namespace = new_schema;
                Ok(())
            })?;
        }

        // Stored text that prints the schema qualifier (regclass literals, view queries).
        let mut moved: Vec<Oid> = vec![rel];
        moved.extend(seq_moves.iter().map(|(o, _)| *o));
        let rowtype = self.snapshot()?.relation(rel).map_or(0, |r| r.rowtype);
        let depends = |_, on: &[ObjectAddress]| {
            on.iter().any(|d| match d.class {
                ObjClass::Relation => moved.contains(&d.oid),
                ObjClass::Type => rowtype != 0 && d.oid == rowtype,
                _ => false,
            })
        };
        self.rewrite_dependent_queries(&before, &depends, rewriter)?;
        for oid in moved {
            let change = NameChange::RelationSchema { oid, old_schema: old_ns, new_schema };
            self.rewrite_dependents(&[ObjectAddress::relation(oid)], &change, rewriter)?;
        }
        Ok(())
    }

    /// OWNER TO.
    // CONTRACT
    pub fn alter_relation_owner(&mut self, rel: Oid, new_owner: Oid) -> Result<()> {
        if self.data().relations.get(&rel).is_some_and(|r| r.detach_pending) {
            self.require_owner(&ObjectAddress::relation(rel))?;
            self.require_no_pending_detach(rel)?;
        }
        self.change_relation_owner(rel, new_owner, true)
    }

    /// OWNER TO with the schema CREATE check made explicit. `schema_create` is false for REASSIGN
    /// OWNED: PG's shared-dependency reassignment does not require the new owner to hold CREATE on the
    /// object's schema (plain ALTER ... OWNER TO does, 42501 `permission denied for schema s`).
    pub(crate) fn change_relation_owner(&mut self, rel: Oid, new_owner: Oid, schema_create: bool) -> Result<()> {
        let snap = self.snapshot()?;
        let (ns, name, kind) = match snap.class_identity(rel) {
            Some((n, s, k)) => (n, s.to_string(), k),
            None => return Err(errors::cache_lookup_failed("relation", rel)),
        };
        if snap.role(new_owner).is_none() {
            return Err(errors::cache_lookup_failed("role", new_owner));
        }
        self.require_owner(&ObjectAddress::relation(rel))?;
        if self.is_system_class(rel) {
            return Err(errors::system_catalog_permission(&name));
        }
        let old_owner = match kind {
            RelKind::Index | RelKind::PartitionedIndex => snap.index(rel).map(|i| i.owner),
            RelKind::Sequence => snap.sequence(rel).map(|s| s.owner),
            _ => snap.relation(rel).map(|r| r.owner),
        }
        .ok_or_else(|| errors::cache_lookup_failed("relation", rel))?;

        match kind {
            RelKind::Table
            | RelKind::PartitionedTable
            | RelKind::View
            | RelKind::MatView
            | RelKind::ForeignTable
            | RelKind::CompositeType => {}
            RelKind::Index => {
                // PG keeps accepting ALTER INDEX OWNER TO (old pg_dump output) as a warned no-op.
                if old_owner != new_owner {
                    self.notice(
                        warning(SqlState::WRONG_OBJECT_TYPE, format!("cannot change owner of index \"{name}\""))
                            .with_hint("Change the ownership of the index's table instead."),
                    );
                }
                return Ok(());
            }
            RelKind::PartitionedIndex => {
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("cannot change owner of index \"{name}\""),
                )
                .with_hint("Change the ownership of the index's table instead."));
            }
            RelKind::Sequence => {
                if old_owner != new_owner
                    && let Some(seq) = snap.sequence(rel)
                        && (seq.owned_by.is_some() || seq.identity) {
                            let table_name = seq
                                .owned_by
                                .and_then(|(t, _)| snap.class_identity(t).map(|(_, n, _)| n.to_string()))
                                .unwrap_or_default();
                            return Err(PgError::new(
                                SqlState::FEATURE_NOT_SUPPORTED,
                                format!("cannot change owner of sequence \"{name}\""),
                            )
                            .with_detail(format!("Sequence \"{name}\" is linked to table \"{table_name}\".")));
                        }
            }
            RelKind::Toast => {
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("cannot change owner of relation \"{name}\""),
                ));
            }
        }

        if old_owner == new_owner {
            return Ok(());
        }

        let cur = self.current_user();
        if !self.is_superuser(cur)? {
            let env = self.env()?;
            let graph = acl::RoleGraph::build(env.snapshot(), env.database())?;
            if cur != new_owner && !graph.can_set_role(cur, new_owner)? {
                let rname = snap.role_name(new_owner).unwrap_or("").to_string();
                return Err(PgError::new(
                    SqlState::INSUFFICIENT_PRIVILEGE,
                    format!("must be able to SET ROLE \"{rname}\""),
                ));
            }
            let nsobj = snap.namespace(ns).ok_or_else(|| errors::cache_lookup_failed("schema", ns))?;
            let eff = acl::effective_acl(acl::AclObject::Schema, nsobj.owner, nsobj.acl.as_ref())?;
            if schema_create && !acl::has_privilege(&graph, new_owner, nsobj.owner, &eff, acl_mode::CREATE)? {
                return Err(errors::permission_denied_for("schema", &nsobj.name));
            }
        }

        if kind == RelKind::Sequence {
            let seq_acl = match snap.sequence(rel).and_then(|s| s.acl.clone()) {
                Some(a) => Some(acl::aclnewowner(&a, old_owner, new_owner)?),
                None => None,
            };
            return self.update_sequence(rel, |s| {
                s.owner = new_owner;
                s.acl = seq_acl;
                Ok(())
            });
        }

        // Objects that follow the relation: its indexes and its owned (serial / identity) sequences.
        let idx_oids: Vec<Oid> = snap.indexes_of(rel).iter().map(|i| i.oid).collect();
        let seq_oids: Vec<Oid> = snap
            .data()
            .sequences
            .values()
            .filter(|s| s.owned_by.map(|(t, _)| t) == Some(rel))
            .map(|s| s.oid)
            .collect();

        // ACL rewrites (PG `aclnewowner`) are computed before any write so a failure leaves nothing half done.
        let rel_acl = match snap.relation(rel).and_then(|r| r.acl.clone()) {
            Some(a) => Some(acl::aclnewowner(&a, old_owner, new_owner)?),
            None => None,
        };
        let rowtype = snap.relation(rel).map_or(0, |r| r.rowtype);
        let type_acl = match snap.unstored_type_acl(rowtype) {
            Some(a) => Some(acl::aclnewowner(a, old_owner, new_owner)?),
            None => None,
        };
        let mut col_acls: Vec<(i16, Acl)> = Vec::new();
        if let Some(r) = snap.relation(rel) {
            for (attnum, a) in r.column_acls() {
                col_acls.push((attnum, acl::aclnewowner(a, old_owner, new_owner)?));
            }
        }
        let mut seq_acls: Vec<(Oid, Option<Acl>)> = Vec::with_capacity(seq_oids.len());
        for oid in seq_oids {
            let a = match snap.sequence(oid).and_then(|s| s.acl.clone()) {
                Some(a) => Some(acl::aclnewowner(&a, old_owner, new_owner)?),
                None => None,
            };
            seq_acls.push((oid, a));
        }

        self.update_relation(rel, |r| {
            r.owner = new_owner;
            r.acl = rel_acl;
            for (attnum, a) in col_acls {
                r.set_column_acl(attnum, Some(a));
            }
            Ok(())
        })?;
        if type_acl.is_some() {
            self.store_type_acl(rowtype, type_acl)?;
        }
        for oid in idx_oids {
            self.update_index(oid, |i| {
                i.owner = new_owner;
                Ok(())
            })?;
        }
        for (oid, a) in seq_acls {
            self.update_sequence(oid, |s| {
                s.owner = new_owner;
                s.acl = a;
                Ok(())
            })?;
        }
        Ok(())
    }
}
