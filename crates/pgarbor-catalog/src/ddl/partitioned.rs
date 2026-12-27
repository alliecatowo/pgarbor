//! Partitioned tables: partition key validation and storage, partition bound checks
//! (`tablecmds.c` `ComputePartitionAttrs`, `partbounds.c` `check_new_partition_bound`,
//! `check_default_partition_contents`). Amendment pgarbor-catalog-09.
use super::alter_column::kind_plural;
use super::spec::*;
use crate::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::naming::choose_constraint_name;
use crate::partition::{self, PartitionBound, ResolvedBound, RowChange};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::names::format_type;

const FINALIZE_HINT: &str =
    "Use ALTER TABLE ... DETACH PARTITION ... FINALIZE to complete the pending detach operation.";

std::thread_local! {
    static PREVALIDATED_CUSTOM_BOUNDS: std::cell::RefCell<Vec<(Oid, Oid, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `f` with the given `(parent, namespace, partition_name)` bounds marked as already
/// validated by [`check_partition_bound_with`] using an executor callback for non-default
/// operator class comparison functions.
pub fn with_prevalidated_custom_bounds<T>(validated: &[(Oid, Oid, String)], f: impl FnOnce() -> T) -> T {
    if validated.is_empty() {
        return f();
    }
    struct Restore(Vec<(Oid, Oid, String)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PREVALIDATED_CUSTOM_BOUNDS.with(|cell| {
                *cell.borrow_mut() = std::mem::take(&mut self.0);
            });
        }
    }
    let prev = PREVALIDATED_CUSTOM_BOUNDS.with(|cell| {
        let mut guard = cell.borrow_mut();
        let prev = guard.clone();
        guard.extend_from_slice(validated);
        prev
    });
    let _restore = Restore(prev);
    f()
}

/// Whether `parent` is a partitioned table whose partition key uses a non-default operator class
/// comparison function (PG `RelationBuildPartitionKey`).
pub fn has_custom_partition_cmp(env: &CatalogEnv, parent: Oid) -> bool {
    env.snapshot()
        .relation(parent)
        .filter(|r| r.kind == RelKind::PartitionedTable && r.partition_key.is_some())
        .is_some_and(|prel| partition::key_orders(env, prel).iter().any(|k| k.cmp_proc != 0))
}

/// Validate `bound` of partition `name` (existing OID `table`, if any) under `parent` using `cmp`
/// for non-default operator class comparison functions, appending any `extra` sibling bounds from
/// earlier sub-commands in the same `ALTER TABLE`. Returns the resolved bound and any DEFAULT
/// partition whose rows must be rechecked.
pub fn check_partition_bound_with(
    env: &CatalogEnv,
    table: Option<Oid>,
    name: &str,
    parent: Oid,
    bound: &PartitionBound,
    positions: &partition::BoundPositions,
    extra: &[(String, ResolvedBound)],
    cmp: &mut partition::CmpFn<'_>,
) -> Result<(ResolvedBound, Option<Oid>)> {
    let snap = env.snapshot();
    let prel = snap.relation(parent).ok_or_else(|| errors::cache_lookup_failed("relation", parent))?;
    if prel.kind != RelKind::PartitionedTable || prel.partition_key.is_none() {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not partitioned", prel.name)));
    }
    let types = partition::key_types(prel);
    let new_bound = bound.resolve(env, &types)?;
    let mut existing: Vec<(String, ResolvedBound)> = Vec::new();
    let mut default_part: Option<Oid> = None;
    for (oid, b) in partition::all_partitions_of(snap, parent)? {
        if Some(oid) == table {
            continue;
        }
        let n = snap.relation(oid).map(|r| r.name.clone()).unwrap_or_default();
        if b.is_default() {
            default_part = Some(oid);
        }
        existing.push((n, b.resolve(env, &types)?));
    }
    existing.extend_from_slice(extra);
    partition::check_new_partition_bound_with(env, &partition::key_orders(env, prel), name, &new_bound, &existing, positions, cmp)?;
    Ok((new_bound, default_part.filter(|_| !bound.is_default())))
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
            let (am, am_name) =
                if key.strategy == b'h' { (IndexMethod::Hash, "hash") } else { (IndexMethod::Btree, "btree") };
            // The row type the statement is about to make sorts and hashes as any composite does.
            let sorted_as = if ty.oid == crate::pending::PENDING_ROWTYPE { pgarbor_types::oids::RECORD } else { ty.oid };
            if item.opclass.is_none() && crate::index_am::default_opclass(&env, sorted_as, am).is_none() {
                let t = pgarbor_types::names::display_name(&env, ty.oid);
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

    /// Stores the partition key of a new table (nothing when it has none). Storing it twice is
    /// harmless: `create_table` needs it early to check its indexes before the foreign keys.
    pub(crate) fn set_partition_key(&mut self, table: Oid, spec: &CreateTableSpec) -> Result<()> {
        if let Some(key) = &spec.extra.partition_key {
            let rel = self.data().relations.get(&table).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
            let mut columns = Vec::with_capacity(key.items.len());
            let mut exprs = Vec::new();
            let mut expr_types = Vec::new();
            let mut expr_collations = Vec::new();
            for item in &key.items {
                match (&item.column, &item.expr) {
                    (Some(name), _) => {
                        let col = rel.column_by_name(name).ok_or_else(|| errors::column_does_not_exist(name))?;
                        columns.push(col.attnum);
                    }
                    (None, Some(e)) => {
                        columns.push(0);
                        exprs.push(crate::pending::name_row_type(Self::bind_self_deps(e, table), rel.rowtype));
                        let ty = match item.expr_type {
                            Some(_) if item.self_row => pgarbor_types::TypeId::of(rel.rowtype),
                            Some(t) if t.oid == crate::pending::PENDING_ROWTYPE => pgarbor_types::TypeId::of(rel.rowtype),
                            ty => ty.unwrap_or(pgarbor_types::TypeId::TEXT),
                        };
                        expr_types.push(ty);
                        expr_collations.push(item.expr_collation);
                    }
                    (None, None) => return Err(PgError::internal("empty partition key item")),
                }
            }
            let pk = PartitionKey {
                strategy: key.strategy,
                columns,
                exprs,
                expr_types,
                expr_collations,
                collations: key.items.iter().map(|i| i.collation.unwrap_or(0)).collect(),
                opclasses: key.items.iter().map(|i| i.opclass.unwrap_or(0)).collect(),
                placed_by_collation: true,
            };
            self.update_relation(table, |r| {
                r.partition_key = Some(pk);
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Store the partition key and validate a new partition's bound against its siblings.
    pub(crate) fn finish_partitioning(&mut self, table: Oid, spec: &CreateTableSpec) -> Result<()> {
        self.set_partition_key(table, spec)?;
        if let Some(p) = &spec.extra.partition_of {
            if let Some(default) = self.check_partition_bound(table, &spec.name, p.parent, &p.bound, &p.positions)? {
                self.follow_up(FollowUp::ValidatePartitionRows { table: default, default_update: true, attaching: false });
            }
        }
        // Constraints written by this CREATE TABLE precede the partition key: check them now.
        self.check_partitioned_indexes(table)?;
        if let Some(p) = &spec.extra.partition_of {
            self.clone_parent_indexes(p.parent, table, true)?;
            self.clone_parent_foreign_keys(p.parent, table, true)?;
        }
        Ok(())
    }

    /// `check_partitioned_unique` for every index of `table`.
    pub(crate) fn check_partitioned_indexes(&mut self, table: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        if let Some(rel) = snap.relation(table) {
            for index in snap.indexes_of(table) {
                self.check_partitioned_unique(rel, index)?;
            }
        }
        Ok(())
    }

    /// Validate `bound` of new partition `name` (OID `table`) under `parent`: the parent must be
    /// partitioned, and the bound must not overlap a sibling. Returns the DEFAULT partition whose rows the
    /// new one may have a claim on.
    pub(crate) fn check_partition_bound(
        &mut self,
        table: Oid,
        name: &str,
        parent: Oid,
        bound: &PartitionBound,
        positions: &partition::BoundPositions,
    ) -> Result<Option<Oid>> {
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
        for (oid, b) in partition::all_partitions_of(&snap, parent)? {
            if oid == table {
                continue;
            }
            let n = snap.relation(oid).map(|r| r.name.clone()).unwrap_or_default();
            if b.is_default() {
                default_part = Some(oid);
            }
            existing.push((n, b.resolve(&env, &types)?));
        }
        let keys = partition::key_orders(&env, &prel);
        let ns = self.data().relations.get(&table).map(|r| r.namespace).unwrap_or(0);
        let prevalidated = keys.iter().any(|k| k.cmp_proc != 0)
            && PREVALIDATED_CUSTOM_BOUNDS.with(|cell| {
                cell.borrow().iter().any(|(p, n_oid, n)| *p == parent && *n_oid == ns && n == name)
            });
        if !prevalidated {
            partition::check_new_partition_bound(&env, &keys, name, &new_bound, &existing, positions)?;
        }
        Ok(default_part.filter(|_| !bound.is_default()))
    }

    /// A column was added to `table` or dropped from it. The bounds that hold rows of it (a partition key
    /// that is its whole row, or of its row type) follow.
    pub(crate) fn reshape_row_bounds(&mut self, table: Oid, change: RowChange) -> Result<()> {
        let Some(rel) = self.data.relations.get(&table) else { return Ok(()) };
        let live = rel.columns.iter().filter(|c| !c.dropped).count();
        let columns = match change {
            RowChange::Added => live.saturating_sub(1),
            RowChange::Dropped(_) => live + 1,
        };
        let rowtype = rel.rowtype;
        let mut bounds = Vec::new();
        for parent in self.data.relations.values().filter(|r| r.partition_key.is_some()) {
            let key_types = partition::key_types(parent);
            let rows: Vec<usize> = (0..key_types.len()).filter(|i| key_types.get(*i).is_some_and(|t| t.oid == rowtype)).collect();
            if rows.is_empty() {
                continue;
            }
            for child in self.data.relations.values() {
                let Some((_, text)) = child.partition_of.as_ref().filter(|(p, _)| *p == parent.oid) else { continue };
                let mut bound = PartitionBound::parse(text)?;
                bound.reshape_rows(&rows, columns, change)?;
                bounds.push((child.oid, parent.oid, bound.to_sql(&key_types)));
            }
        }
        for (child, parent, text) in bounds {
            self.update_relation(child, |r| {
                r.partition_of = Some((parent, text));
                Ok(())
            })?;
        }
        Ok(())
    }

    /// ALTER TABLE `parent` ATTACH PARTITION `child` (PG `ATExecAttachPartition`).
    pub fn attach_partition(&mut self, parent: Oid, child: Oid, of: &PartitionOfSpec) -> Result<()> {
        let snap = self.snapshot()?;
        let prel = self.partition_cmd_relation(parent, "ATTACH PARTITION", &[RelKind::PartitionedTable])?;
        let crel = snap.relation(child).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", child))?;
        if !matches!(crel.kind, RelKind::Table | RelKind::PartitionedTable | RelKind::ForeignTable) {
            return Err(errors::alter_action_not_supported("ATTACH PARTITION", &crel.name, kind_plural(crel.kind)));
        }
        self.require_owner(&ObjectAddress::relation(child))?;
        let wrong = |message: String| PgError::new(SqlState::WRONG_OBJECT_TYPE, message);
        if crel.partition_of.is_some() {
            return Err(wrong(format!("\"{}\" is already a partition", crel.name)));
        }
        if crel.of_type.is_some() {
            return Err(wrong("cannot attach a typed table as partition".into()));
        }
        if crel.kind == RelKind::ForeignTable {
            // PG: a foreign partition cannot take over a unique or primary key index of the parent.
            let unique = self.data().indexes.values().any(|i| i.table == parent && (i.unique || i.primary));
            if unique {
                return Err(wrong(format!(
                    "cannot attach foreign table \"{}\" as partition of partitioned table \"{}\"",
                    crel.name, prel.name
                ))
                .with_detail(format!("Partitioned table \"{}\" contains unique indexes.", prel.name)));
            }
        }
        if !crel.inherits.is_empty() {
            return Err(wrong("cannot attach inheritance child as partition".into()));
        }
        if child == parent || snap.inheritance_tree(child).contains(&parent) {
            return Err(PgError::new(SqlState::DUPLICATE_TABLE, "circular inheritance not allowed")
                .with_detail(format!("\"{}\" is already a child of \"{}\".", prel.name, crel.name)));
        }
        if crel.kind == RelKind::Table && !snap.inheritance_children(child).is_empty() {
            return Err(wrong("cannot attach inheritance parent as partition".into()));
        }
        match (prel.persistence == Persistence::Temp, crel.persistence == Persistence::Temp) {
            (false, true) => {
                return Err(wrong(format!(
                    "cannot attach a temporary relation as partition of permanent relation \"{}\"",
                    prel.name
                )))
            }
            (true, false) => {
                return Err(wrong(format!(
                    "cannot attach a permanent relation as partition of temporary relation \"{}\"",
                    prel.name
                )))
            }
            _ => {}
        }
        let mismatch = |message: String| PgError::new(SqlState::DATATYPE_MISMATCH, message);
        for c in crel.columns.iter().filter(|c| !c.dropped) {
            if c.identity.is_some() {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("table \"{}\" being attached contains an identity column \"{}\"", crel.name, c.name),
                )
                .with_detail("The new partition may not contain an identity column."));
            }
            if prel.column_by_name(&c.name).is_none() {
                return Err(mismatch(format!(
                    "table \"{}\" contains column \"{}\" not found in parent \"{}\"",
                    crel.name, c.name, prel.name
                ))
                .with_detail("The new partition may contain only the columns present in parent."));
            }
        }
        for p in prel.columns.iter().filter(|c| !c.dropped) {
            let Some(c) = crel.column_by_name(&p.name) else {
                return Err(mismatch(format!("child table is missing column \"{}\"", p.name)));
            };
            if c.type_id != p.type_id {
                return Err(mismatch(format!("child table \"{}\" has different type for column \"{}\"", crel.name, p.name)));
            }
            if c.collation != p.collation {
                return Err(PgError::new(
                    SqlState::COLLATION_MISMATCH,
                    format!("child table \"{}\" has different collation for column \"{}\"", crel.name, p.name),
                ));
            }
            if p.not_null && !c.not_null {
                return Err(mismatch(format!(
                    "column \"{}\" in child table \"{}\" must be marked NOT NULL",
                    p.name, crel.name
                )));
            }
            match (p.generated.is_some(), c.generated.is_some()) {
                (true, false) => {
                    return Err(mismatch(format!("column \"{}\" in child table must be a generated column", p.name)))
                }
                (false, true) => {
                    return Err(mismatch(format!("column \"{}\" in child table must not be a generated column", p.name)))
                }
                _ if p.generated != c.generated => {
                    let word = |g| if g == Some(crate::model::GeneratedKind::Stored) { "STORED" } else { "VIRTUAL" };
                    return Err(mismatch(format!("column \"{}\" inherits from generated column of different kind", p.name))
                        .with_detail(format!("Parent column is {}, child column is {}.", word(p.generated), word(c.generated))))
                }
                _ => {}
            }
        }
        if let Some(t) = snap.triggers_of(child).find(|t| t.row && (t.old_table.is_some() || t.new_table.is_some())) {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("trigger \"{}\" prevents table \"{}\" from becoming a partition", t.name, crel.name),
            )
            .with_detail("ROW triggers with transition tables are not supported on partitions."));
        }
        let default = self.check_partition_bound(child, &crel.name, parent, &of.bound, &of.positions)?;
        let text = of.bound.to_sql(&partition::key_types(&prel));
        // PG `CreateInheritance`: the child's columns and constraints must match the parent's.
        self.merge_into_existing(&crel, &prel, true)?;
        self.update_relation(child, |r| {
            for c in r.columns.iter_mut().filter(|c| !c.dropped) {
                if let Some(p) = prel.column_by_name(&c.name) {
                    c.identity = p.identity;
                }
            }
            r.partition_of = Some((parent, text.clone()));
            Ok(())
        })?;
        // A foreign table holds no rows to check and gets no index: PG skips both (tablecmds.c
        // `AttachPartitionEnsureIndexes`, the foreign branch of `ATExecAttachPartition`).
        let foreign = crel.kind == RelKind::ForeignTable;
        if !foreign {
            self.clone_parent_indexes(parent, child, false)?;
        }
        self.clone_row_triggers_to_partition(parent, child)?;
        self.clone_parent_foreign_keys(parent, child, false)?;
        if !foreign {
            self.follow_up(FollowUp::ValidatePartitionRows { table: child, default_update: false, attaching: true });
        }
        if let Some(default) = default {
            self.follow_up(FollowUp::ValidatePartitionRows { table: default, default_update: true, attaching: true });
        }
        Ok(())
    }

    /// Queue the reference check for every foreign key pointing at `parent` or above it, and for the
    /// keys of partitioned tables that point at `child` itself. They run in the order of the keys.
    fn check_partition_removal(&mut self, parent: Oid, child: Oid, child_name: &str) -> Result<()> {
        let snap = self.snapshot()?;
        let mut tables = vec![parent];
        tables.extend(snap.partition_ancestors(parent));
        // PostgreSQL names the key's row for a partition after the row for the partition above it,
        // numbered among its siblings: `fk_2`, then `fk_2_1` below that.
        let mut suffix = String::new();
        let mut below = child;
        let mut checks: Vec<(Oid, Oid, Oid, String, String)> = Vec::new();
        // A partitioned table's key on `child` is copied to its partitions, and PostgreSQL checks the
        // rows of each copy, naming that partition. A plain table's key is not checked.
        for key in snap.foreign_keys_referencing(child) {
            if key.kind != ConstraintKind::ForeignKey || !key.enforced || key.parent != 0 {
                continue;
            }
            let mut copies: Vec<_> = snap
                .data()
                .constraints
                .values()
                .filter(|c| c.parent == key.oid && c.table != key.table)
                .collect();
            copies.sort_unstable_by_key(|c| c.oid);
            for copy in copies {
                let referencing = snap.relation(copy.table).map(|r| r.name.clone()).unwrap_or_default();
                // The departing partition's own copy becomes a key of its own.
                let constraint = if copy.table == child { copy.oid } else { key.oid };
                checks.push((key.oid, copy.table, constraint, key.name.clone(), referencing));
            }
        }
        for table in tables {
            let mut siblings: Vec<Oid> = partition::all_partitions_of(&snap, table)?.into_iter().map(|(c, _)| c).collect();
            siblings.sort_unstable();
            let n = siblings.iter().position(|t| *t == below).map_or(1, |i| i + 1);
            suffix.insert_str(0, &format!("_{n}"));
            below = table;
            for key in snap.foreign_keys_referencing(table) {
                if key.kind != ConstraintKind::ForeignKey || !key.enforced || key.parent != 0 {
                    continue;
                }
                let name = snap.referenced_side_row(key.oid, child).map_or_else(|| key.name.clone(), |r| r.name.clone());
                let referencing = snap.relation(key.table).map(|r| r.name.clone()).unwrap_or_default();
                // The departing partition takes its derived copy of an ancestor's key with it, so
                // its rows have to be checked apart from the rows that stay. Below an intermediate
                // partition the copy derives from the key through that partition's copy.
                let derived = snap.constraints_of(child).into_iter().filter(|c| !c.referenced_side).find(|c| {
                    let mut above = c.parent;
                    while above != 0 && above != key.oid {
                        above = snap.constraint(above).map_or(0, |a| a.parent);
                    }
                    above == key.oid
                });
                if let Some(derived) = derived {
                    checks.push((key.oid, child, derived.oid, name.clone(), referencing.clone()));
                }
                checks.push((key.oid, key.table, key.oid, name, referencing));
            }
        }
        checks.sort_by_key(|check| check.0);
        for (_, table, constraint, name, referencing) in checks {
            let partition = child_name.to_string();
            self.follow_up(FollowUp::CheckPartitionRemoval { table, constraint, departed: child, partition, name, referencing });
        }
        Ok(())
    }

    /// Take the parent's identity off `column` throughout a departing subtree. PG
    /// `ATExecDropIdentity` recurses depth first and fails on a table that does not have it, as one
    /// does that already existed below `top` when `top` was attached.
    fn drop_partition_identity(&mut self, top: Oid, column: &str) -> Result<()> {
        let snap = self.snapshot()?;
        let mut pending = vec![top];
        while let Some(oid) = pending.pop() {
            let rel = snap.relation(oid).ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
            if rel.column_by_name(column).is_none_or(|c| c.identity.is_none()) {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("column \"{column}\" of relation \"{}\" is not an identity column", rel.name),
                ));
            }
            self.update_relation(oid, |r| {
                for c in r.columns.iter_mut().filter(|c| !c.dropped && c.name == column) {
                    c.identity = None;
                }
                Ok(())
            })?;
            pending.extend(partition::partitions_of(&snap, oid)?.into_iter().rev().map(|(c, _)| c));
        }
        Ok(())
    }

    /// Give `partition` (and everything below it) a derived copy of every foreign key of `parent`.
    fn clone_parent_foreign_keys(&mut self, parent: Oid, partition: Oid, creating: bool) -> Result<()> {
        // Keys that reference the parent get their rows for the new partition (PG `CloneFkReferenced`).
        let snap = self.snapshot()?;
        let mut referencing: Vec<Oid> = snap
            .foreign_keys_referencing(parent)
            .into_iter()
            .filter(|c| c.kind == ConstraintKind::ForeignKey && (c.parent == 0 || c.referenced_side))
            .map(|c| c.oid)
            .collect();
        referencing.sort_unstable();
        // PG names the copies on the referencing side first, so the rows added here avoid those names.
        let reserved = self.referencing_copy_names(parent, partition)?;
        for key in referencing {
            self.add_referenced_rows_avoiding(key, Some(partition), reserved.clone())?;
        }
        let mut keys: Vec<Constraint> = self
            .data()
            .constraints
            .values()
            .filter(|c| c.table == parent && c.kind == ConstraintKind::ForeignKey && !c.referenced_side)
            .cloned()
            .collect();
        keys.sort_by_key(|c| c.oid);
        for key in keys {
            // A new table is empty; an attached one has rows to check.
            self.clone_foreign_key(&key, partition, creating, !creating)?;
        }
        Ok(())
    }

    /// Give foreign key row `key` its rows for the partitions of the table it references.
    pub(crate) fn add_referenced_rows(&mut self, key: Oid, only: Option<Oid>) -> Result<()> {
        self.add_referenced_rows_avoiding(key, only, Vec::new())
    }

    /// The new names that the copies of `parent`'s foreign keys will need on `partition`, where the keys' own names are
    /// in use. A key the partition already has is adopted and keeps its name.
    fn referencing_copy_names(&mut self, parent: Oid, partition: Oid) -> Result<Vec<String>> {
        let snap = self.snapshot()?;
        let Some(to) = snap.relation(partition) else { return Ok(Vec::new()) };
        let constraints = &snap.data().constraints;
        let mut keys: Vec<&Constraint> = constraints
            .values()
            .filter(|c| c.table == parent && c.kind == ConstraintKind::ForeignKey && !c.referenced_side)
            .collect();
        keys.sort_by_key(|c| c.oid);
        let mut names: Vec<String> = Vec::new();
        for key in keys {
            let adopted = constraints.values().any(|c| {
                c.table == partition
                    && c.kind == ConstraintKind::ForeignKey
                    && c.fk.as_ref().map(|f| f.ref_table) == key.fk.as_ref().map(|f| f.ref_table)
            });
            if !adopted && constraints.values().any(|c| c.table == partition && c.name == key.name) {
                let name = crate::naming::choose_constraint_name(&snap, to.namespace, &key.name, None, "", &names)?;
                names.push(name);
            }
        }
        Ok(names)
    }

    fn add_referenced_rows_avoiding(&mut self, key: Oid, only: Option<Oid>, taken: Vec<String>) -> Result<()> {
        let Some(key) = self.data().constraints.get(&key).cloned() else { return Ok(()) };
        let snap = self.snapshot()?;
        let mut alloc = || self.new_oid();
        let mut maker = crate::ri_rows::RowMaker { snap: &snap, taken, alloc: &mut alloc, made: Vec::new() };
        maker.referenced_rows(&key, &key.name, only)?;
        for row in maker.made {
            let oid = row.oid;
            self.put(CatalogObject::Constraint(row))?;
            self.record_created(ObjectAddress::constraint(oid));
        }
        Ok(())
    }

    /// Remove the rows `key` has for the partitions of the table it references, or for `only`.
    fn drop_referenced_rows(&mut self, key: Oid, only: Option<Oid>) -> Result<()> {
        let below: Vec<Oid> = self
            .data()
            .constraints
            .values()
            .filter(|c| c.referenced_side && c.parent == key)
            .filter(|c| only.is_none_or(|t| c.fk.as_ref().is_some_and(|f| f.ref_table == t)))
            .map(|c| c.oid)
            .collect();
        for oid in below {
            self.drop_referenced_rows(oid, None)?;
            self.remove(ObjKind::Constraint, oid)?;
        }
        Ok(())
    }

    /// The partitions of `key.table` each get a row derived from `key` (`conparentid`). Enforcement
    /// stays with the topmost constraint; the derived one takes over when its table is detached.
    pub(crate) fn clone_foreign_key_to_partitions(&mut self, key: Oid) -> Result<()> {
        let Some(key) = self.data().constraints.get(&key).cloned() else { return Ok(()) };
        let snap = self.snapshot()?;
        for (partition, _) in partition::partitions_of(&snap, key.table)? {
            // PG: the referenced table is open while the key is added, so its partition is in use.
            if key.fk.as_ref().is_some_and(|fk| fk.ref_table == partition) {
                let name = snap.relation(partition).map(|r| r.name.clone()).unwrap_or_default();
                return Err(table_in_use(&name));
            }
            // The statement adding `key` already checks the rows of the whole tree.
            self.clone_foreign_key(&key, partition, false, false)?;
        }
        Ok(())
    }

    /// Derive `key` onto `partition`. Unless the partition is being created, an equivalent foreign
    /// key it already has becomes the derived one (PG `tryAttachPartitionForeignKey`).
    fn clone_foreign_key(&mut self, key: &Constraint, partition: Oid, creating: bool, validate: bool) -> Result<()> {
        let snap = self.snapshot()?;
        let from = snap.relation(key.table).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", key.table))?;
        let to = snap.relation(partition).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", partition))?;
        // PG `CloneFkReferencing`.
        if to.kind == RelKind::ForeignTable {
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, "foreign key constraints are not supported on foreign tables"));
        }
        let remap = |attnums: &[i16]| -> Result<Vec<i16>> {
            attnums
                .iter()
                .map(|a| {
                    from.column(*a)
                        .and_then(|c| to.column_by_name(&c.name))
                        .map(|c| c.attnum)
                        .ok_or_else(|| PgError::internal(format!("partition {partition} lacks a foreign key column")))
                })
                .collect()
        };
        let columns = remap(&key.columns)?;
        let Some(mut fk) = key.fk.clone() else { return Ok(()) };
        if fk.ref_table == partition && !creating {
            // PG only foresees this for the table being attached. Further down, the referenced table
            // fails its check for being in use.
            if key.parent != 0 {
                return Err(table_in_use(&to.name));
            }
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot attach table \"{}\" as a partition because it is referenced by foreign key \"{}\"", to.name, key.name),
            ));
        }
        fk.delete_set_columns = remap(&fk.delete_set_columns)?;
        // PG `tryAttachPartitionForeignKey`: a partition's key on the same columns of the same table
        // is the candidate. Its enforceability must match (an error otherwise, checked before the
        // rest), and then it is merged only when every other attribute matches too.
        let candidate = |c: &Constraint| {
            c.table == partition
                && c.kind == ConstraintKind::ForeignKey
                && !c.referenced_side
                && c.columns == columns
                && c.fk.as_ref().is_some_and(|f| f.ref_table == fk.ref_table && f.ref_columns == fk.ref_columns)
        };
        let same = |c: &Constraint| {
            candidate(c)
                && c.parent == 0
                && c.deferrable == key.deferrable
                && c.initially_deferred == key.initially_deferred
                && c.enforced == key.enforced
                && c.period == key.period
                && c.fk.as_ref().is_some_and(|f| {
                    f.ref_table == fk.ref_table
                        && f.ref_columns == fk.ref_columns
                        && f.on_update == fk.on_update
                        && f.on_delete == fk.on_delete
                        && f.match_type == fk.match_type
                        && f.delete_set_columns == fk.delete_set_columns
                })
        };
        // Below an adopted constraint the partitions already hold rows derived from it.
        let linked =
            self.data().constraints.values().find(|c| c.table == partition && c.parent == key.oid).cloned();
        let existing = match linked {
            Some(linked) => Some(linked),
            None if creating => None,
            None => {
                let mut found = None;
                for c in self.data().constraints.values().filter(|c| candidate(c)) {
                    if c.enforced != key.enforced {
                        return Err(PgError::new(
                            SqlState::INVALID_OBJECT_DEFINITION,
                            format!(
                                "constraint \"{}\" enforceability conflicts with constraint \"{}\" on relation \"{}\"",
                                key.name, c.name, to.name
                            ),
                        ));
                    }
                    if same(c) {
                        found = Some(c.clone());
                        break;
                    }
                }
                found
            }
        };
        let oid = match existing {
            Some(old) => {
                // A key that becomes derived leaves the referenced side to the one above it.
                self.drop_referenced_rows(old.oid, None)?;
                self.update_constraint(old.oid, |c| {
                    if c.triggers.len() == 4 {
                        c.triggers.drain(..2);
                    }
                    c.parent = key.oid;
                    c.is_local = false;
                    c.inh_count = 1;
                    Ok(())
                })?;
                if key.validated && !old.validated {
                    self.update_constraint(old.oid, |c| {
                        c.validated = true;
                        Ok(())
                    })?;
                    if validate {
                        self.follow_up(FollowUp::ValidateForeignKey { table: partition, constraint: old.oid });
                    }
                }
                old.oid
            }
            None => {
                let oid = self.new_oid()?;
                let mut name = key.name.clone();
                if self.data().constraints.values().any(|c| c.table == partition && c.name == name) {
                    name = choose_constraint_name(&self.snapshot()?, to.namespace, &key.name, None, "", &[])?;
                }
                let mut derived = key.clone();
                derived.oid = oid;
                derived.name = name;
                derived.namespace = to.namespace;
                derived.table = partition;
                derived.columns = columns;
                fk.check_triggers = TriggerEnabled::Origin;
                fk.action_triggers = TriggerEnabled::Origin;
                fk.partition_check_triggers.clear();
                fk.partition_action_triggers.clear();
                derived.fk = Some(fk);
                derived.parent = key.oid;
                derived.is_local = false;
                derived.inh_count = 1;
                derived.triggers = self.trigger_oids(&derived)?;
                self.put(CatalogObject::Constraint(derived))?;
                self.record_created(ObjectAddress::constraint(oid));
                if validate && key.validated {
                    self.follow_up(FollowUp::ValidateForeignKey { table: partition, constraint: oid });
                }
                oid
            }
        };
        let Some(derived) = self.data().constraints.get(&oid).cloned() else { return Ok(()) };
        for (below, _) in partition::partitions_of(&self.snapshot()?, partition)? {
            self.clone_foreign_key(&derived, below, creating, validate)?;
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

    /// The relations of a DETACH PARTITION command.
    fn detach_relations(&mut self, parent: Oid, child: Oid) -> Result<(Relation, Relation)> {
        let par = self.partition_cmd_relation(parent, "DETACH PARTITION", &[RelKind::PartitionedTable])?;
        let snap = self.snapshot()?;
        let rel = snap.relation(child).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", child))?;
        Ok((par, rel))
    }

    fn require_partition(par: &Relation, rel: &Relation) -> Result<()> {
        if rel.partition_of.as_ref().map(|(p, _)| *p) == Some(par.oid) {
            return Ok(());
        }
        Err(PgError::new(
            SqlState::UNDEFINED_TABLE,
            format!("relation \"{}\" is not a partition of relation \"{}\"", rel.name, par.name),
        ))
    }

    /// The first transaction of `DETACH PARTITION ... CONCURRENTLY` (PG `MarkInheritDetached`): queries no
    /// longer read the partition, whose detach [`Self::finalize_detach_partition`] completes.
    pub fn detach_partition_concurrently(&mut self, parent: Oid, child: Oid) -> Result<()> {
        let (par, rel) = self.detach_relations(parent, child)?;
        let snap = self.snapshot()?;
        let partitions = partition::all_partitions_of(&snap, parent)?;
        if partitions.iter().any(|(_, bound)| bound.is_default()) {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "cannot detach partitions concurrently when a default partition exists",
            ));
        }
        if let Some(pending) = partitions.iter().filter_map(|(p, _)| snap.relation(*p)).find(|r| r.detach_pending) {
            let schema = snap.namespace(par.namespace).map(|n| n.name.clone()).unwrap_or_default();
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!(
                    "partition \"{}\" already pending detach in partitioned table \"{schema}.{}\"",
                    pending.name, par.name
                ),
            )
            .with_hint(FINALIZE_HINT));
        }
        Self::require_partition(&par, &rel)?;
        self.check_partition_removal(parent, child, &rel.name)?;
        self.update_relation(child, |r| {
            r.detach_pending = true;
            Ok(())
        })
    }

    /// `DETACH PARTITION ... FINALIZE`, and the second transaction of a concurrent detach.
    pub fn finalize_detach_partition(&mut self, parent: Oid, child: Oid) -> Result<()> {
        let (par, rel) = self.detach_relations(parent, child)?;
        Self::require_partition(&par, &rel)?;
        if !rel.detach_pending {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot complete detaching partition \"{}\"", rel.name),
            )
            .with_detail("There's no pending concurrent detach."));
        }
        self.require_columns_of(&par, &rel)?;
        self.remove_partition(&par, child)
    }

    /// `ALTER TABLE parent DETACH PARTITION child` (PG `ATExecDetachPartition`).
    pub fn detach_partition(&mut self, parent: Oid, child: Oid) -> Result<()> {
        let (par, rel) = self.detach_relations(parent, child)?;
        Self::require_partition(&par, &rel)?;
        if rel.detach_pending {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot detach partition \"{}\"", rel.name),
            )
            .with_detail("The partition is being detached concurrently or has an unfinished detach.")
            .with_hint(FINALIZE_HINT));
        }
        self.check_partition_removal(parent, child, &rel.name)?;
        self.remove_partition(&par, child)
    }

    /// PG `ATPrepCmd`: a partition whose detach is pending can only be detached.
    pub fn require_no_pending_detach(&mut self, table: Oid) -> Result<()> {
        match self.data().relations.get(&table).filter(|r| r.detach_pending) {
            None => Ok(()),
            Some(rel) => Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot alter partition \"{}\" with an incomplete detach", rel.name),
            )
            .with_hint(FINALIZE_HINT)),
        }
    }

    /// The partition has every column of its parent, unless the parent got one while the detach was pending
    /// (PG `RemoveInheritance`, which maps the columns by name).
    fn require_columns_of(&mut self, par: &Relation, child: &Relation) -> Result<()> {
        let env = self.env()?;
        for column in par.columns.iter().filter(|c| !c.dropped) {
            let own = child.column_by_name(&column.name);
            let problem = match own {
                None => "does not exist in",
                Some(own) if own.type_id != column.type_id => {
                    "does not match corresponding attribute of"
                }
                Some(_) => continue,
            };
            let (outer, inner) = (format_type(&env, par.rowtype, -1)?, format_type(&env, child.rowtype, -1)?);
            return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "could not convert row type")
                .with_detail(format!("Attribute \"{}\" of type {outer} {problem} type {inner}.", column.name)));
        }
        Ok(())
    }

    /// Make partition `child` of `par` a table of its own (PG `DetachPartitionFinalize`).
    fn remove_partition(&mut self, par: &Relation, child: Oid) -> Result<()> {
        let constraints: Vec<Oid> = self
            .snapshot()?
            .constraints_of(child)
            .into_iter()
            .filter(|k| k.inh_count > 0 && !k.referenced_side)
            .map(|k| k.oid)
            .collect();
        let mut standalone_keys = Vec::new();
        for oid in constraints {
            let acts_again = self
                .data()
                .constraints
                .get(&oid)
                .is_some_and(|k| k.kind == ConstraintKind::ForeignKey && k.parent != 0 && k.enforced);
            // A key of its own acts on the referenced table with triggers of its own, too.
            let actions = if acts_again { vec![self.new_oid()?, self.new_oid()?] } else { Vec::new() };
            self.update_constraint(oid, |k| {
                k.inh_count = 0;
                k.is_local = true;
                k.detached |= k.parent != 0;
                k.parent = 0;
                if acts_again && k.triggers.len() == 2 {
                    k.triggers.splice(0..0, actions);
                }
                Ok(())
            })?;
            if self.data().constraints.get(&oid).is_some_and(|k| k.kind == ConstraintKind::ForeignKey) {
                standalone_keys.push(oid);
            }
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
        for column in &shared {
            self.drop_partition_identity(child, column)?;
        }
        self.update_relation(child, |r| {
            for c in r.columns.iter_mut().filter(|c| !c.dropped) {
                c.inh_count = 0;
                c.is_local = true;
            }
            r.inherits.retain(|p| *p != par.oid);
            r.partition_of = None;
            r.detach_pending = false;
            Ok(())
        })?;
        for key in standalone_keys {
            self.add_referenced_rows(key, None)?;
        }
        // PG `DetachPartitionFinalize`: the departed partition is no longer part of what keys on the
        // parent reference. Its rows go last, so that the names just chosen do not reuse theirs.
        let above: Vec<Oid> = self
            .snapshot()?
            .foreign_keys_referencing(child)
            .into_iter()
            .filter(|c| c.referenced_side)
            .map(|c| c.parent)
            .collect();
        for key in above {
            self.drop_referenced_rows(key, Some(child))?;
        }
        Ok(())
    }
}

fn table_in_use(table: &str) -> PgError {
    PgError::new(
        SqlState::OBJECT_IN_USE,
        format!("cannot ALTER TABLE \"{table}\" because it is being used by active queries in this session"),
    )
}

#[cfg(test)]
mod tests {
    use crate::ddl::spec::*;
    use crate::env::CatalogEnv;
    use crate::model::*;
    use crate::testing;
    use pgarbor_common::{MemKv, Oid, PgError};
    use pgarbor_types::TypeId;

    fn table(name: &str, kind: RelKind) -> CreateTableSpec {
        let key = PartitionKeyItemSpec::column("a".into());
        CreateTableSpec {
            namespace: 2200,
            name: name.into(),
            owner: 10,
            kind,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: CreateTableExtra {
                partition_key: (kind == RelKind::PartitionedTable)
                    .then(|| PartitionKeySpec { strategy: b'l', items: vec![key] }),
                ..Default::default()
            },
        }
    }

    /// A partitioned table `par`, a table `plain` and a view `v`, all of the bootstrap superuser.
    fn setup() -> (MemKv, CatalogEnv, [Oid; 3]) {
        let (mut kv, env) = testing::bootstrapped().unwrap();
        let view = ViewSpec {
            namespace: 2200,
            name: "v".into(),
            owner: 10,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            query: StoredExpr { sql: "SELECT 1 AS a".into(), ..Default::default() },
            or_replace: false,
            materialized: false,
            access_method: None,
            populated: true,
            check_option: None,
            if_not_exists: false,
            options: Vec::new(),
            tablespace: None,
        };
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.create_table(&table("par", RelKind::PartitionedTable))?;
            t.create_table(&table("plain", RelKind::Table))?;
            t.create_view(&view).map(|_| ())
        })
        .unwrap();
        let oid = |n: &str| env.snapshot().user_relations().find(|r| r.name == n).unwrap().oid;
        let oids = [oid("par"), oid("plain"), oid("v")];
        (kv, env, oids)
    }

    fn attach_error(kv: &mut MemKv, env: &CatalogEnv, parent: Oid, child: Oid) -> PgError {
        let bound = crate::partition::PartitionBound::List(vec![Some("1".into())]);
        let of = PartitionOfSpec { parent, bound, positions: Default::default() };
        testing::run(kv, env, |t| t.attach_partition(parent, child, &of)).map(|_| ()).unwrap_err()
    }

    #[test]
    fn attach_partition_takes_only_tables() {
        let (mut kv, env, [par, plain, view]) = setup();
        for (parent, child, name) in [(par, view, "v"), (plain, par, "plain")] {
            let err = attach_error(&mut kv, &env, parent, child);
            assert_eq!(err.sqlstate.code(), "42809");
            assert_eq!(err.message, format!("ALTER action ATTACH PARTITION cannot be performed on relation \"{name}\""));
        }
    }

    #[test]
    fn attach_partition_needs_ownership_of_the_parent() {
        let (mut kv, env, [par, plain, _]) = setup();
        let role = CreateRoleSpec {
            name: "u".into(),
            superuser: false,
            inherit: true,
            create_role: false,
            create_db: false,
            can_login: false,
            replication: false,
            bypass_rls: false,
            conn_limit: -1,
            password: None,
            valid_until: None,
            in_roles: Vec::new(),
            members: Vec::new(),
            admins: Vec::new(),
            self_grant: None,
        };
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let user = t.create_role(&role)?;
            let mut child = table("child", RelKind::Table);
            child.owner = user;
            t.create_table(&child).map(|_| ())
        })
        .unwrap();
        let child = env.snapshot().user_relations().find(|r| r.name == "child").unwrap();
        let (child, user) = (child.oid, child.owner);
        let env = env.with_current_user(user, &Default::default()).unwrap();
        for (parent, name) in [(par, "par"), (plain, "plain")] {
            let err = attach_error(&mut kv, &env, parent, child);
            assert_eq!(err.sqlstate.code(), "42501");
            assert_eq!(err.message, format!("must be owner of table {name}"));
        }
    }
}
