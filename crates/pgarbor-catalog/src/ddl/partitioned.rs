//! Partitioned tables: partition key validation and storage, partition bound checks
//! (`tablecmds.c` `ComputePartitionAttrs`, `partbounds.c` `check_new_partition_bound`,
//! `check_default_partition_contents`). Amendment pgarbor-catalog-09.
use super::alter_column::kind_plural;
use super::spec::*;
use crate::errors;
use crate::model::*;
use crate::partition::{self, PartitionBound, ResolvedBound};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::names::format_type;
use pgarbor_types::TypeEnv;

/// Default operator class of `ty` for access method `am` (403 btree, 405 hash), following domains
/// and the string / enum / array pseudo families.
pub(crate) fn has_default_opclass(env: &dyn TypeEnv, ty: Oid, am: Oid) -> bool {
    let am_s = am.to_string();
    let lookup = |t: Oid| {
        let key = t.to_string();
        crate::builtin::OPCLASSES.rows.iter().any(|r| {
            r.get(1).copied().flatten() == Some(am_s.as_str())
                && r.get(6).copied().flatten() == Some(key.as_str())
                && r.get(7).copied().flatten() == Some("t")
        })
    };
    if lookup(ty) {
        return true;
    }
    let Some(info) = env.type_info(ty) else { return false };
    if info.basetype != 0 && info.basetype != ty {
        return has_default_opclass(env, info.basetype, am);
    }
    match info.category {
        b'S' => lookup(25),
        b'E' => lookup(3500),
        b'A' => lookup(2277),
        b'R' => lookup(3831),
        b'C' => lookup(2249),
        _ => false,
    }
}

impl<'a> CatalogTxn<'a> {
    /// Temporary relations may be created in the session's temp schema only.
    pub(crate) fn temp_namespace_allowed(&self, ns: Oid) -> bool {
        self.data().namespaces.get(&ns).is_some_and(|n| n.name.starts_with("pg_temp_"))
    }

    /// `PARTITION BY` checks over the final column list (PG `ComputePartitionAttrs`).
    pub(crate) fn check_partition_key_spec(&mut self, spec: &CreateTableSpec) -> Result<()> {
        let Some(key) = &spec.extra.partition_key else { return Ok(()) };
        let env = self.env()?;
        if key.strategy == b'l' && key.items.len() != 1 {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                "cannot use \"list\" partition strategy with more than one column",
            ));
        }
        for item in &key.items {
            let ty = match &item.column {
                Some(name) => {
                    if super::common::SYSTEM_COLUMNS.iter().any(|(n, _)| n == name) {
                        return Err(PgError::new(
                            SqlState::INVALID_OBJECT_DEFINITION,
                            format!("cannot use system column \"{name}\" in partition key"),
                        ));
                    }
                    let Some(col) = spec.columns.iter().find(|c| &c.name == name) else {
                        return Err(PgError::new(
                            SqlState::UNDEFINED_COLUMN,
                            format!("column \"{name}\" named in partition key does not exist"),
                        ));
                    };
                    if col.generated.is_some() {
                        return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, "cannot use generated column in partition key")
                            .with_detail(format!("Column \"{name}\" is a generated column.")));
                    }
                    col.serial.map(|s| pgarbor_types::TypeId::of(s.type_oid())).unwrap_or(col.type_id)
                }
                None => {
                    if let Some(e) = &item.expr {
                        for d in &e.depends_on {
                            if d.class == ObjClass::Relation && d.oid == SELF_REL && d.sub_id > 0 {
                                if let Some(c) = spec.columns.get((d.sub_id - 1) as usize) {
                                    if c.generated.is_some() {
                                        return Err(PgError::new(
                                            SqlState::INVALID_OBJECT_DEFINITION,
                                            "cannot use generated column in partition key",
                                        )
                                        .with_detail(format!("Column \"{}\" is a generated column.", c.name)));
                                    }
                                }
                            }
                        }
                    }
                    item.expr_type.unwrap_or(pgarbor_types::TypeId::TEXT)
                }
            };
            let (am, am_name) = if key.strategy == b'h' { (405, "hash") } else { (403, "btree") };
            if !has_default_opclass(&env, ty.oid, am) {
                let t = format_type(&env, ty.oid, -1)?;
                return Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("data type {t} has no default operator class for access method \"{am_name}\""),
                )
                .with_hint(format!(
                    "You must specify a {am_name} operator class or define a default {am_name} operator class for the data type."
                )));
            }
        }
        Ok(())
    }

    /// Store the partition key and validate a new partition's bound against its siblings.
    pub(crate) fn finish_partitioning(&mut self, table: Oid, spec: &CreateTableSpec) -> Result<()> {
        if let Some(key) = &spec.extra.partition_key {
            let rel = self.data().relations.get(&table).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
            let mut columns = Vec::with_capacity(key.items.len());
            let mut exprs = Vec::new();
            let mut expr_types = Vec::new();
            for item in &key.items {
                match (&item.column, &item.expr) {
                    (Some(name), _) => {
                        let col = rel.column_by_name(name).ok_or_else(|| errors::column_does_not_exist(name))?;
                        columns.push(col.attnum);
                    }
                    (None, Some(e)) => {
                        columns.push(0);
                        exprs.push(Self::bind_self_deps(e, table));
                        expr_types.push(item.expr_type.unwrap_or(pgarbor_types::TypeId::TEXT));
                    }
                    (None, None) => return Err(PgError::internal("empty partition key item")),
                }
            }
            let pk = PartitionKey { strategy: key.strategy, columns, exprs, expr_types };
            self.update_relation(table, |r| {
                r.partition_key = Some(pk);
                Ok(())
            })?;
        }
        if let Some(p) = &spec.extra.partition_of {
            self.check_partition_bound(table, &spec.name, p.parent, &p.bound, &p.positions)?;
        }
        // Constraints written by this CREATE TABLE precede the partition key: check them now.
        let snap = self.snapshot()?;
        if let Some(rel) = snap.relation(table) {
            for index in snap.indexes_of(table) {
                self.check_partitioned_unique(rel, index)?;
            }
        }
        if let Some(p) = &spec.extra.partition_of {
            self.clone_parent_indexes(p.parent, table)?;
        }
        Ok(())
    }

    /// Validate `bound` of new partition `name` (OID `table`) under `parent`: the parent must be
    /// partitioned, the bound must not overlap a sibling, and an existing DEFAULT partition is
    /// re-validated (follow-up).
    pub(crate) fn check_partition_bound(
        &mut self,
        table: Oid,
        name: &str,
        parent: Oid,
        bound: &PartitionBound,
        positions: &partition::BoundPositions,
    ) -> Result<()> {
        let env = self.env()?;
        let prel = self.data().relations.get(&parent).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", parent))?;
        if prel.kind != RelKind::PartitionedTable || prel.partition_key.is_none() {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not partitioned", prel.name)));
        }
        let types = partition::key_types(&prel);
        let new_bound = bound.resolve(&env, &types)?;
        let snap = self.snapshot()?;
        let mut existing: Vec<(String, ResolvedBound)> = Vec::new();
        let mut default_part: Option<Oid> = None;
        for (oid, b) in partition::partitions_of(&snap, parent)? {
            if oid == table {
                continue;
            }
            let n = snap.relation(oid).map(|r| r.name.clone()).unwrap_or_default();
            if b.is_default() {
                default_part = Some(oid);
            }
            existing.push((n, b.resolve(&env, &types)?));
        }
        partition::check_new_partition_bound(&env, &types, name, &new_bound, &existing, positions)?;
        if let (Some(def), false) = (default_part, bound.is_default()) {
            self.follow_up(FollowUp::ValidatePartitionRows { table: def, default_update: true });
        }
        Ok(())
    }

    /// An owned table that may take part in ATTACH / DETACH PARTITION.
    fn partition_cmd_relation(&mut self, oid: Oid, action: &str, allowed: &[RelKind]) -> Result<Relation> {
        let snap = self.snapshot()?;
        let (name, kind) = match snap.class_identity(oid) {
            Some((_, n, k)) => (n.to_string(), k),
            None => return Err(errors::cache_lookup_failed("relation", oid)),
        };
        self.require_owner(&ObjectAddress::relation(oid))?;
        match snap.relation(oid) {
            Some(r) if allowed.contains(&kind) => Ok(r.clone()),
            _ => Err(errors::alter_action_not_supported(action, &name, kind_plural(kind))),
        }
    }

    /// `ALTER TABLE parent ATTACH PARTITION child FOR VALUES ...` (PG `ATExecAttachPartition`).
    /// The existing rows are validated by a follow-up.
    pub fn attach_partition(&mut self, parent: Oid, child: Oid, spec: &PartitionOfSpec) -> Result<()> {
        let par = self.partition_cmd_relation(parent, "ATTACH PARTITION", &[RelKind::PartitionedTable])?;
        let rel = self.partition_cmd_relation(child, "ATTACH PARTITION", &[RelKind::Table, RelKind::PartitionedTable])?;
        let wrong = |m: String| PgError::new(SqlState::WRONG_OBJECT_TYPE, m);
        if rel.partition_of.is_some() {
            return Err(wrong(format!("\"{}\" is already a partition", rel.name)));
        }
        if rel.of_type.is_some() {
            return Err(wrong("cannot attach a typed table as partition".into()));
        }
        if !rel.inherits.is_empty() {
            return Err(wrong("cannot attach inheritance child as partition".into()));
        }
        if self.snapshot()?.inheritance_tree(child).contains(&parent) {
            return Err(PgError::new(SqlState::DUPLICATE_TABLE, "circular inheritance not allowed")
                .with_detail(format!("\"{}\" is already a child of \"{}\".", par.name, rel.name)));
        }
        if rel.kind == RelKind::Table && !self.snapshot()?.inheritance_children(child).is_empty() {
            return Err(wrong("cannot attach inheritance parent as partition".into()));
        }
        if let Some(c) = rel.columns.iter().find(|c| !c.dropped && c.identity.is_some()) {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("table \"{}\" being attached contains an identity column \"{}\"", rel.name, c.name),
            )
            .with_detail("The new partition may not contain an identity column."));
        }
        if let Some(c) = rel.columns.iter().find(|c| !c.dropped && par.column_by_name(&c.name).is_none()) {
            return Err(PgError::new(
                SqlState::DATATYPE_MISMATCH,
                format!("table \"{}\" contains column \"{}\" not found in parent \"{}\"", rel.name, c.name, par.name),
            )
            .with_detail("The new partition may contain only the columns present in parent."));
        }
        self.merge_into_existing(&rel, &par, true)?;
        let text = spec.bound.to_sql(&partition::key_types(&par));
        let identities: Vec<(String, Identity)> = par
            .columns
            .iter()
            .filter(|c| !c.dropped)
            .filter_map(|c| c.identity.map(|i| (c.name.clone(), i)))
            .collect();
        self.update_relation(child, |r| {
            for c in r.columns.iter_mut().filter(|c| !c.dropped) {
                if let Some((_, i)) = identities.iter().find(|(n, _)| *n == c.name) {
                    c.identity = Some(*i);
                }
            }
            r.partition_of = Some((parent, text));
            Ok(())
        })?;
        self.check_partition_bound(child, &rel.name, parent, &spec.bound, &spec.positions)?;
        let mut indexes: Vec<Oid> = self.data().indexes.values().filter(|i| i.table == parent).map(|i| i.oid).collect();
        indexes.sort_unstable();
        for index in indexes {
            self.clone_index_to_partition(index, child, false)?;
        }
        self.clone_row_triggers_to_partition(parent, child)?;
        self.follow_up(FollowUp::ValidatePartitionRows { table: child, default_update: false });
        Ok(())
    }

    /// `ALTER TABLE parent DETACH PARTITION child` (PG `ATExecDetachPartition`).
    pub fn detach_partition(&mut self, parent: Oid, child: Oid) -> Result<()> {
        let par = self.partition_cmd_relation(parent, "DETACH PARTITION", &[RelKind::PartitionedTable])?;
        let rel = self
            .snapshot()?
            .relation(child)
            .cloned()
            .ok_or_else(|| errors::cache_lookup_failed("relation", child))?;
        if rel.partition_of.as_ref().map(|(p, _)| *p) != Some(parent) {
            return Err(PgError::new(
                SqlState::UNDEFINED_TABLE,
                format!("relation \"{}\" is not a partition of relation \"{}\"", rel.name, par.name),
            ));
        }
        let constraints: Vec<Oid> =
            self.snapshot()?.constraints_of(child).into_iter().filter(|k| k.inh_count > 0).map(|k| k.oid).collect();
        for oid in constraints {
            self.update_constraint(oid, |k| {
                k.inh_count = 0;
                k.is_local = true;
                Ok(())
            })?;
        }
        let indexes: Vec<Oid> =
            self.data().indexes.values().filter(|i| i.table == child && i.parent != 0).map(|i| i.oid).collect();
        for oid in indexes {
            self.update_index(oid, |i| {
                i.parent = 0;
                Ok(())
            })?;
        }
        self.drop_cloned_triggers(child)?;
        let shared: Vec<String> =
            par.columns.iter().filter(|c| !c.dropped && c.identity.is_some()).map(|c| c.name.clone()).collect();
        self.update_relation(child, |r| {
            for c in r.columns.iter_mut().filter(|c| !c.dropped) {
                c.inh_count = 0;
                c.is_local = true;
                if shared.contains(&c.name) {
                    c.identity = None;
                }
            }
            r.inherits.retain(|p| *p != parent);
            r.partition_of = None;
            Ok(())
        })
    }
}
