use crate::ddl::spec::*;
use super::{InhCheck, Merged};
use crate::ddl::alter_column::kind_plural;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::printer::PrintStyle;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};

/// Whether two CHECK constraints print the same (PG `constraints_equivalent`): the search_path each was
/// created under does not matter.
fn same_check(env: &CatalogEnv, a: &Constraint, b: &Constraint) -> Result<bool> {
    let (Some(x), Some(y)) = (&a.check, &b.check) else { return Ok(a.check.is_none() && b.check.is_none()) };
    let style = PrintStyle::default();
    Ok(x.sql == y.sql || env.print_stored(a.text_owner(), x, style)? == env.print_stored(b.text_owner(), y, style)?)
}

impl<'a> CatalogTxn<'a> {
    /// After the child relation exists: column inheritance flags, parent links, inherited CHECK and
    /// NOT NULL constraints (module docs).
    pub(crate) fn finish_inheritance(&mut self, table: Oid, merged: &Merged, spec: &CreateTableSpec) -> Result<()> {
        let parents = merged.parents.clone();
        let partition_of = spec.extra.partition_of.clone();
        let key_text = match &partition_of {
            Some(p) => {
                let parent = self
                    .data()
                    .relations
                    .get(&p.parent)
                    .cloned()
                    .ok_or_else(|| errors::cache_lookup_failed("relation", p.parent))?;
                Some((p.parent, p.bound.to_sql(&crate::partition::key_types(&parent))))
            }
            None => None,
        };
        // A partition's identity columns share the parent's identity sequence (PG copies attidentity to the
        // partition; the sequence is the parent's, so no new sequence is created for the partition).
        let parent_identities: Vec<(String, Identity)> = match &partition_of {
            Some(p) => self
                .data()
                .relations
                .get(&p.parent)
                .map(|parent| {
                    parent
                        .columns
                        .iter()
                        .filter(|c| !c.dropped)
                        .filter_map(|c| c.identity.map(|idn| (c.name.clone(), idn)))
                        .collect()
                })
                .unwrap_or_default(),
            None => Vec::new(),
        };
        self.update_relation(table, |r| {
            for (i, c) in r.columns.iter_mut().enumerate() {
                if let (Some(l), Some(n)) = (merged.is_local.get(i), merged.inh_count.get(i)) {
                    c.is_local = *l;
                    c.inh_count = *n;
                }
                if c.identity.is_none() && !c.dropped
                    && let Some((_, idn)) = parent_identities.iter().find(|(name, _)| *name == c.name) {
                        c.identity = Some(*idn);
                    }
            }
            r.inherits = parents.clone();
            r.partition_of = key_text.clone();
            Ok(())
        })?;
        let rel = self
            .data()
            .relations
            .get(&table)
            .cloned()
            .ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
        self.finish_inherited_checks(table, &rel, &merged.checks)?;
        self.finish_inherited_not_nulls(table, &rel, &merged.not_nulls)?;
        Ok(())
    }

    /// Inherited CHECK constraints (merge with same-named local ones).
    fn finish_inherited_checks(&mut self, table: Oid, rel: &Relation, checks: &[InhCheck]) -> Result<()> {
        for k in checks {
            let existing = self
                .data()
                .constraints
                .values()
                .find(|c| c.table == table && c.name == k.name)
                .cloned();
            let expr = Self::bind_self_deps(&k.expr, table);
            match existing {
                Some(c) => {
                    let same = c.kind == ConstraintKind::Check && c.check.as_ref().map(|e| e.sql.as_str()) == Some(expr.sql.as_str());
                    if !same {
                        return Err(errors::constraint_already_exists(&k.name, &rel.name));
                    }
                    if c.no_inherit {
                        return Err(PgError::new(
                            SqlState::INVALID_OBJECT_DEFINITION,
                            format!(
                                "constraint \"{}\" conflicts with inherited constraint on relation \"{}\"",
                                k.name, rel.name
                            ),
                        ));
                    }
                    // PG `MergeWithExistingConstraint`: the local definition may not opt out of enforcement,
                    // but it may ask for it.
                    if k.enforced && !c.enforced {
                        return Err(PgError::new(
                            SqlState::INVALID_OBJECT_DEFINITION,
                            format!(
                                "constraint \"{}\" conflicts with NOT ENFORCED constraint on relation \"{}\"",
                                k.name, rel.name
                            ),
                        ));
                    }
                    self.notice(PgError::notice(format!("merging constraint \"{}\" with inherited definition", k.name)));
                    let (n, partition) = (k.inh_count, rel.partition_of.is_some());
                    self.update_constraint(c.oid, |c| {
                        c.inh_count = n;
                        c.is_local &= !partition;
                        Ok(())
                    })?;
                }
                None => {
                    let oid = self.new_oid()?;
                    let con = Constraint {
                        oid,
                        name: k.name.clone(),
                        namespace: rel.namespace,
                        kind: ConstraintKind::Check,
                        table,
                        domain: 0,
                        columns: k.columns.clone(),
                        index: 0,
                        deferrable: false,
                        initially_deferred: false,
                        validated: k.enforced,
                        enforced: k.enforced,
                        is_local: false,
                        inh_count: k.inh_count,
                        exclusion_ops: Vec::new(),
                        detached: false,
                        referenced_side: false,
                        no_inherit: false,
                        period: false,
                        fk: None,
                        check: Some(expr),
                        parent: 0,
                        triggers: Vec::new(),
                    };
                    self.put(CatalogObject::Constraint(con))?;
                    self.record_created(ObjectAddress::constraint(oid));
                }
            }
        }
        Ok(())
    }

    /// Inherited NOT NULL constraints.
    fn finish_inherited_not_nulls(&mut self, table: Oid, rel: &Relation, not_nulls: &[(i16, String, i16)]) -> Result<()> {
        for (attnum, name, count) in not_nulls {
            let existing = self
                .data()
                .constraints
                .values()
                .find(|c| c.table == table && c.kind == ConstraintKind::NotNull && c.columns.first() == Some(attnum))
                .cloned();
            match existing {
                Some(c) => {
                    if c.no_inherit {
                        let col = rel.column(*attnum).map(|c| c.name.clone()).unwrap_or_default();
                        return Err(PgError::new(
                            SqlState::DATATYPE_MISMATCH,
                            format!("cannot define not-null constraint with NO INHERIT on column \"{col}\""),
                        )
                        .with_detail("The column has an inherited not-null constraint."));
                    }
                    let n = *count;
                    self.update_constraint(c.oid, |c| {
                        c.inh_count = n;
                        Ok(())
                    })?;
                }
                None => {
                    let taken = self.data().constraints.values().any(|c| c.table == table && &c.name == name);
                    let cname = if taken {
                        let snap = self.snapshot()?;
                        let col = rel.column(*attnum).map(|c| c.name.clone()).unwrap_or_default();
                        crate::naming::choose_constraint_name(&snap, rel.namespace, &rel.name, Some(&col), "not_null", &[])?
                    } else {
                        name.clone()
                    };
                    let oid = self.new_oid()?;
                    let con = Constraint {
                        oid,
                        name: cname,
                        namespace: rel.namespace,
                        kind: ConstraintKind::NotNull,
                        table,
                        domain: 0,
                        columns: vec![*attnum],
                        index: 0,
                        deferrable: false,
                        initially_deferred: false,
                        validated: true,
                        enforced: true,
                        is_local: false,
                        inh_count: *count,
                        exclusion_ops: Vec::new(),
                        detached: false,
                        referenced_side: false,
                        no_inherit: false,
                        period: false,
                        fk: None,
                        check: None,
                        parent: 0,
                        triggers: Vec::new(),
                    };
                    self.put(CatalogObject::Constraint(con))?;
                    let a = *attnum;
                    self.update_relation(table, |r| {
                        if let Some(c) = r.columns.iter_mut().find(|c| c.attnum == a) {
                            c.not_null = true;
                        }
                        Ok(())
                    })?;
                    self.record_created(ObjectAddress::constraint(oid));
                }
            }
        }
        Ok(())
    }

    /// Front matter shared by INHERIT and NO INHERIT: the relation is an owned table.
    fn inherit_target(&mut self, oid: Oid, action: &str) -> Result<Relation> {
        let snap = self.snapshot()?;
        let (name, kind) = match snap.class_identity(oid) {
            Some((_, n, k)) => (n.to_string(), k),
            None => return Err(errors::cache_lookup_failed("relation", oid)),
        };
        self.require_owner(&ObjectAddress::relation(oid))?;
        if self.is_system_class(oid) {
            return Err(errors::system_catalog_permission(&name));
        }
        match snap.relation(oid) {
            Some(r) if matches!(kind, RelKind::Table | RelKind::PartitionedTable | RelKind::ForeignTable) => Ok(r.clone()),
            _ => Err(errors::alter_action_not_supported(action, &name, kind_plural(kind))),
        }
    }

    /// `ALTER TABLE child INHERIT parent` (PG `ATExecAddInherit`, `MergeAttributesIntoExisting`,
    /// `MergeConstraintsIntoExisting`). The child must already have every column and inheritable
    /// constraint of the parent.
    pub fn add_inherit(&mut self, table: Oid, parent: Oid) -> Result<()> {
        let child = self.inherit_target(table, "INHERIT")?;
        let wrong = |m: &str| PgError::new(SqlState::WRONG_OBJECT_TYPE, m.to_string());
        if child.of_type.is_some() {
            return Err(wrong("cannot change inheritance of typed table"));
        }
        if child.partition_of.is_some() {
            return Err(wrong("cannot change inheritance of a partition"));
        }
        if child.kind == RelKind::PartitionedTable {
            return Err(wrong("cannot change inheritance of partitioned table"));
        }
        let par = self.inherit_target(parent, "INHERIT")?;
        if par.kind == RelKind::PartitionedTable {
            return Err(wrong(&format!("cannot inherit from partitioned table \"{}\"", par.name)));
        }
        if par.partition_of.is_some() {
            return Err(wrong("cannot inherit from a partition"));
        }
        if par.persistence == Persistence::Temp && child.persistence != Persistence::Temp {
            return Err(wrong(&format!("cannot inherit from temporary relation \"{}\"", par.name)));
        }
        if child.inherits.contains(&parent) {
            return Err(PgError::new(
                SqlState::DUPLICATE_TABLE,
                format!("relation \"{}\" would be inherited from more than once", par.name),
            ));
        }
        // The parent must be neither the child nor one of its descendants.
        let mut todo = vec![table];
        let mut seen: Vec<Oid> = Vec::new();
        while let Some(t) = todo.pop() {
            if t == parent {
                return Err(PgError::new(SqlState::DUPLICATE_TABLE, "circular inheritance not allowed")
                    .with_detail(format!("\"{}\" is already a child of \"{}\".", par.name, child.name)));
            }
            if !seen.contains(&t) {
                seen.push(t);
                todo.extend(self.snapshot()?.inheritance_children(t));
            }
        }
        // PG `ATExecAddInherit`: a child with row triggers that have transition tables cannot inherit.
        let snap = self.snapshot()?;
        if let Some(t) = snap.triggers_of(table).find(|t| t.row && (t.old_table.is_some() || t.new_table.is_some())) {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("trigger \"{}\" prevents table \"{}\" from becoming an inheritance child", t.name, child.name),
            )
            .with_detail("ROW triggers with transition tables are not supported in inheritance hierarchies."));
        }

        self.merge_into_existing(&child, &par, false)
    }

    /// PG `MergeAttributesIntoExisting` + `MergeConstraintsIntoExisting`, then record `parent`.
    /// A partition's merged columns and constraints stop being local.
    pub(crate) fn merge_into_existing(&mut self, child: &Relation, par: &Relation, partition: bool) -> Result<()> {
        let (table, parent) = (child.oid, par.oid);
        let constraints: Vec<Constraint> = self.snapshot()?.constraints_of(table).into_iter().cloned().collect();
        let mut parent_constraints: Vec<Constraint> =
            self.snapshot()?.constraints_of(parent).into_iter().cloned().collect();
        // PG reads them in name order, which decides the mismatch reported first.
        parent_constraints.sort_by(|a, b| a.name.cmp(&b.name));

        let mut columns: Vec<i16> = Vec::new();
        for (pi, pc) in par.columns.iter().enumerate().filter(|(_, c)| !c.dropped) {
            let Some((ci, cc)) = child.columns.iter().enumerate().find(|(_, c)| !c.dropped && c.name == pc.name) else {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("child table is missing column \"{}\"", pc.name),
                ));
            };
            let mismatch = |what: &str| {
                format!("child table \"{}\" has different {what} for column \"{}\"", child.name, pc.name)
            };
            if cc.type_id != pc.type_id {
                return Err(PgError::new(SqlState::DATATYPE_MISMATCH, mismatch("type")));
            }
            if cc.collation != pc.collation {
                return Err(PgError::new(SqlState::COLLATION_MISMATCH, mismatch("collation")));
            }
            let attnum = (ci + 1) as i16;
            let parent_attnum = (pi + 1) as i16;
            let parent_nn = parent_constraints
                .iter()
                .find(|k| k.kind == ConstraintKind::NotNull && k.columns.contains(&parent_attnum));
            if parent_nn.is_some_and(|k| !k.no_inherit) && !cc.not_null {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("column \"{}\" in child table \"{}\" must be marked NOT NULL", pc.name, child.name),
                ));
            }
            match (pc.generated, cc.generated) {
                (Some(_), None) => {
                    return Err(PgError::new(
                        SqlState::DATATYPE_MISMATCH,
                        format!("column \"{}\" in child table must be a generated column", pc.name),
                    ))
                }
                (None, Some(_)) => {
                    return Err(PgError::new(
                        SqlState::DATATYPE_MISMATCH,
                        format!("column \"{}\" in child table must not be a generated column", pc.name),
                    ))
                }
                (Some(a), Some(b)) if a != b => {
                    return Err(PgError::new(
                        SqlState::DATATYPE_MISMATCH,
                        format!("column \"{}\" inherits from generated column of different kind", pc.name),
                    )
                    .with_detail({
                        let word = |k| if k == GeneratedKind::Stored { "STORED" } else { "VIRTUAL" };
                        format!("Parent column is {}, child column is {}.", word(a), word(b))
                    }))
                }
                _ => {}
            }
            columns.push(attnum);
        }

        let mut merged: Vec<Oid> = Vec::new();
        for pk in parent_constraints.iter().filter(|k| !k.no_inherit) {
            let found = match pk.kind {
                ConstraintKind::Check => constraints
                    .iter()
                    .find(|k| k.kind == ConstraintKind::Check && k.name == pk.name),
                ConstraintKind::NotNull => {
                    let name = pk
                        .columns
                        .first()
                        .and_then(|a| par.columns.get((*a as usize).wrapping_sub(1)))
                        .map(|c| c.name.clone());
                    constraints.iter().find(|k| {
                        k.kind == ConstraintKind::NotNull
                            && k.columns
                                .first()
                                .and_then(|a| child.columns.get((*a as usize).wrapping_sub(1)))
                                .map(|c| c.name.clone())
                                == name
                    })
                }
                _ => continue,
            };
            let Some(ck) = found else {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("child table is missing constraint \"{}\"", pk.name),
                ));
            };
            if pk.kind == ConstraintKind::Check
                && !same_check(&self.env, ck, pk)?
            {
                return Err(PgError::new(
                    SqlState::DATATYPE_MISMATCH,
                    format!("child table \"{}\" has different definition for check constraint \"{}\"", child.name, ck.name),
                ));
            }
            let conflict = if ck.no_inherit {
                Some("non-inherited")
            } else if pk.validated && !ck.validated && ck.enforced {
                Some("NOT VALID")
            } else if pk.enforced && !ck.enforced {
                Some("NOT ENFORCED")
            } else {
                None
            };
            if let Some(what) = conflict {
                return Err(PgError::new(
                    SqlState::INVALID_OBJECT_DEFINITION,
                    format!("constraint \"{}\" conflicts with {what} constraint on child table \"{}\"", ck.name, child.name),
                ));
            }
            merged.push(ck.oid);
        }

        for oid in merged {
            self.update_constraint(oid, |k| {
                k.inh_count += 1;
                if partition {
                    k.is_local = false;
                }
                Ok(())
            })?;
        }
        self.update_relation(table, |r| {
            for (i, c) in r.columns.iter_mut().enumerate() {
                if columns.contains(&((i + 1) as i16)) {
                    c.inh_count += 1;
                    if partition {
                        c.is_local = false;
                    }
                }
            }
            r.inherits.push(parent);
            Ok(())
        })
    }

    /// `ALTER TABLE t OF type` (PG `ATExecAddOf`): the columns must be those of the type, in its order. `None` is
    /// `NOT OF` (`ATExecDropOf`).
    pub fn set_of_type(&mut self, table: Oid, of_type: Option<Oid>) -> Result<()> {
        let rel = self.inherit_target(table, if of_type.is_some() { "OF" } else { "NOT OF" })?;
        let wrong = |m: String| PgError::new(SqlState::WRONG_OBJECT_TYPE, m);
        let Some(ty) = of_type else {
            if rel.of_type.is_none() {
                return Err(wrong(format!("\"{}\" is not a typed table", rel.name)));
            }
            return self.update_relation(table, |r| {
                r.of_type = None;
                Ok(())
            });
        };
        let env = self.env()?;
        let snap = self.snapshot()?;
        let name = pgarbor_types::names::display_name(&env, ty);
        let row = snap.user_relations().find(|r| r.rowtype != 0 && r.rowtype == ty);
        let row = row.ok_or_else(|| wrong(format!("type {name} is not a composite type")))?;
        if row.kind != RelKind::CompositeType {
            return Err(wrong(format!("type {name} is the row type of another table"))
                .with_detail("A typed table must use a stand-alone composite type created with CREATE TYPE."));
        }
        self.require_type_usage(ty)?;
        if rel.partition_of.is_some() || !rel.inherits.is_empty() {
            return Err(wrong("typed tables cannot inherit".to_string()));
        }
        let mismatch = |m: String| PgError::new(SqlState::DATATYPE_MISMATCH, m);
        let mut columns = rel.columns.iter().filter(|c| !c.dropped);
        for want in row.columns.iter().filter(|c| !c.dropped) {
            let have = columns.next().ok_or_else(|| mismatch(format!("table is missing column \"{}\"", want.name)))?;
            if have.name != want.name {
                return Err(mismatch(format!("table has column \"{}\" where type requires \"{}\"", have.name, want.name)));
            }
            if have.type_id != want.type_id || have.collation != want.collation {
                return Err(mismatch(format!("table \"{}\" has different type for column \"{}\"", rel.name, want.name)));
            }
        }
        if let Some(extra) = columns.next() {
            return Err(mismatch(format!("table has extra column \"{}\"", extra.name)));
        }
        self.update_relation(table, |r| {
            r.of_type = Some(ty);
            Ok(())
        })
    }

    /// `ALTER TABLE child NO INHERIT parent` (PG `ATExecDropInherit`, `RemoveInheritance`): columns and
    /// constraints stay, and become local once no other parent supplies them.
    pub fn drop_inherit(&mut self, table: Oid, parent: Oid) -> Result<()> {
        let child = self.inherit_target(table, "NO INHERIT")?;
        if child.partition_of.is_some() {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, "cannot change inheritance of a partition"));
        }
        let par = self
            .snapshot()?
            .relation(parent)
            .cloned()
            .ok_or_else(|| errors::cache_lookup_failed("relation", parent))?;
        if !child.inherits.contains(&parent) {
            return Err(PgError::new(
                SqlState::UNDEFINED_TABLE,
                format!("relation \"{}\" is not a parent of relation \"{}\"", par.name, child.name),
            ));
        }
        let parent_constraints: Vec<Constraint> =
            self.snapshot()?.constraints_of(parent).into_iter().cloned().collect();
        let column_name = |r: &Relation, k: &Constraint| {
            k.columns.first().and_then(|a| r.columns.get((*a as usize).wrapping_sub(1))).map(|c| c.name.clone())
        };
        let inherited: Vec<Oid> = self
            .snapshot()?
            .constraints_of(table)
            .into_iter()
            .filter(|k| {
                k.inh_count > 0
                    && parent_constraints.iter().any(|pk| {
                        !pk.no_inherit
                            && pk.kind == k.kind
                            && match k.kind {
                                ConstraintKind::Check => pk.name == k.name,
                                ConstraintKind::NotNull => column_name(&par, pk) == column_name(&child, k),
                                _ => false,
                            }
                    })
            })
            .map(|k| k.oid)
            .collect();
        for oid in inherited {
            self.update_constraint(oid, |k| {
                k.inh_count -= 1;
                if k.inh_count == 0 {
                    k.is_local = true;
                }
                Ok(())
            })?;
        }
        self.update_relation(table, |r| {
            for c in r.columns.iter_mut() {
                if !c.dropped && c.inh_count > 0 && par.columns.iter().any(|p| !p.dropped && p.name == c.name) {
                    c.inh_count -= 1;
                    if c.inh_count == 0 {
                        c.is_local = true;
                    }
                }
            }
            r.inherits.retain(|p| *p != parent);
            Ok(())
        })
    }

    /// Direct inheritance children of `parent` (`pg_inherits.inhrelid`), ordered by OID, without a
    /// partition that is being detached.
    pub fn inheritance_children(&self, parent: Oid) -> Vec<Oid> {
        let children = self.data().relations.values().filter(|r| r.inherits.contains(&parent) && !r.detach_pending);
        let mut v: Vec<Oid> = children.map(|r| r.oid).collect();
        v.sort_unstable();
        v
    }

    /// Every descendant of `parent` (excluding itself), breadth-first, each once.
    pub fn inheritance_descendants(&self, parent: Oid) -> Vec<Oid> {
        let mut out: Vec<Oid> = Vec::new();
        let mut queue = vec![parent];
        while let Some(p) = queue.pop() {
            for c in self.inheritance_children(p) {
                if c != parent && !out.contains(&c) {
                    out.push(c);
                    queue.push(c);
                }
            }
        }
        out
    }
}
