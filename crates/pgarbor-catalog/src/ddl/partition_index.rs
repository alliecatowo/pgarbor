//! Indexes and PRIMARY KEY / UNIQUE constraints of partitioned tables (PostgreSQL `DefineIndex`
//! recursion and `AttachPartitionEnsureIndexes`): the index on a partitioned table has no storage,
//! every partition carries a matching index linked to it by `Index::parent` (and, when a
//! constraint owns it, a matching constraint linked by `Constraint::parent`).

use pgarbor_common::{Oid, PgError, Result, SqlState};

use crate::ddl::inherit::remap_expr;
use crate::ddl::spec::FollowUp;
use crate::errors;
use crate::model::{CatalogObject, Constraint, ConstraintKind, Index, ObjectAddress, RelKind, Relation, StoredExpr};
use crate::naming;
use crate::partition;
use crate::txn::CatalogTxn;

/// The partition's attribute number of the parent column `attnum`.
fn partition_attnum(prel: &Relation, crel: &Relation, attnum: i16) -> Result<i16> {
    let name = prel.column(attnum).map(|c| c.name.as_str()).unwrap_or_default();
    crel.column_by_name(name).map(|c| c.attnum).ok_or_else(|| errors::column_does_not_exist(name))
}

/// `pidx` as it reads on the partition `crel`: the same definition over that table's columns.
fn index_for_partition(pidx: &Index, prel: &Relation, crel: &Relation) -> Result<Index> {
    // Columns are matched by name: the partition may number them differently.
    let attnum_of = |attnum: i16| partition_attnum(prel, crel, attnum);
    let mut wanted = pidx.clone();
    wanted.table = crel.oid;
    // Expressions name their columns; only the recorded dependencies carry attribute numbers.
    let remap = |e: &StoredExpr| -> StoredExpr {
        let mut out = remap_expr(e, pidx.table, crel.oid, &|a| attnum_of(a).ok());
        // A bound payload may hold attribute numbers: keep it only if none moved.
        if e.depends_on.iter().zip(&out.depends_on).all(|(a, b)| a.sub_id == b.sub_id) {
            out.bound = e.bound.clone();
        }
        out
    };
    for key in &mut wanted.keys {
        if let Some(a) = key.column {
            key.column = Some(attnum_of(a)?);
        }
        if let Some(e) = &mut key.expr {
            *e = remap(e);
        }
    }
    if let Some(p) = &mut wanted.predicate {
        *p = remap(p);
    }
    Ok(wanted)
}

/// PG `CompareIndexInfo`: two indexes of one table have the same definition.
fn same_definition(a: &Index, b: &Index) -> bool {
    a.method == b.method
        && a.keys == b.keys
        && a.n_key_columns == b.n_key_columns
        && a.unique == b.unique
        && a.nulls_not_distinct == b.nulls_not_distinct
        && a.predicate == b.predicate
        && a.immediate == b.immediate
}

impl<'a> CatalogTxn<'a> {
    /// A unique index of a partitioned table must include every partition key column.
    pub(crate) fn check_partitioned_unique(&self, rel: &Relation, index: &Index) -> Result<()> {
        let Some(key) = &rel.partition_key else { return Ok(()) };
        if !index.unique {
            return Ok(());
        }
        let what = if index.primary { "PRIMARY KEY" } else { "UNIQUE" };
        let key_columns = index.keys.iter().take(usize::from(index.n_key_columns));
        for attnum in &key.columns {
            if *attnum == 0 {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("unsupported {what} constraint with partition key definition"),
                )
                .with_detail(format!("{what} constraints cannot be used when partition keys include expressions.")));
            }
            if !key_columns.clone().any(|k| k.column == Some(*attnum)) {
                let column = rel.column(*attnum).map(|c| c.name.clone()).unwrap_or_default();
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "unique constraint on partitioned table must include all partitioning columns",
                )
                .with_detail(format!(
                    "{what} constraint on table \"{}\" lacks column \"{column}\" which is part of the partition key.",
                    rel.name
                )));
            }
        }
        Ok(())
    }

    /// After `index` was created on a table: if that table is partitioned, validate the index and
    /// create its counterpart on every existing partition.
    pub(crate) fn propagate_index(&mut self, index: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let Some(idx) = snap.index(index) else { return Err(errors::cache_lookup_failed("index", index)) };
        let table = idx.table;
        let rel = snap.relation(table).ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
        if rel.kind != RelKind::PartitionedTable {
            return Ok(());
        }
        self.check_partitioned_unique(rel, idx)?;
        for (child, _) in partition::partitions_of(&snap, table)? {
            self.clone_index_to_partition(index, child, false)?;
        }
        Ok(())
    }

    /// `CREATE INDEX ON ONLY` on a partitioned table: no partition gets the index, so it stays
    /// invalid while the table has partitions without one.
    pub(crate) fn leave_index_unpropagated(&mut self, index: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let Some(idx) = snap.index(index) else { return Err(errors::cache_lookup_failed("index", index)) };
        let rel = snap.relation(idx.table).ok_or_else(|| errors::cache_lookup_failed("relation", idx.table))?;
        self.check_partitioned_unique(rel, idx)?;
        if !partition::partitions_of(&snap, idx.table)?.is_empty() {
            self.update_index(index, |i| {
                i.valid = false;
                Ok(())
            })?;
        }
        Ok(())
    }

    /// `ALTER INDEX parent ATTACH PARTITION child` (PG `ATExecAttachPartitionIdx`).
    pub fn attach_partition_index(&mut self, parent: Oid, child: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let pidx = snap.index(parent).cloned().ok_or_else(|| errors::cache_lookup_failed("index", parent))?;
        let cidx = snap.index(child).cloned().ok_or_else(|| errors::cache_lookup_failed("index", child))?;
        let prel = snap.relation(pidx.table).ok_or_else(|| errors::cache_lookup_failed("relation", pidx.table))?;
        let crel = snap.relation(cidx.table).ok_or_else(|| errors::cache_lookup_failed("relation", cidx.table))?;
        if cidx.parent == parent {
            return self.validate_partitioned_index(parent);
        }
        let refuse = |detail: String| {
            PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot attach index \"{}\" as a partition of index \"{}\"", cidx.name, pidx.name),
            )
            .with_detail(detail)
        };
        let mismatch = |detail: String| {
            let mut e = refuse(detail);
            e.sqlstate = SqlState::INVALID_OBJECT_DEFINITION;
            e
        };
        if self.data().indexes.values().any(|i| i.parent == parent && i.table == cidx.table) {
            return Err(refuse(format!("Another index is already attached for partition \"{}\".", crel.name)));
        }
        if cidx.parent != 0 {
            return Err(refuse(format!("Index \"{}\" is already attached to another index.", cidx.name)));
        }
        if !partition::partitions_of(&snap, pidx.table)?.iter().any(|(oid, _)| *oid == cidx.table) {
            return Err(mismatch(format!("Index \"{}\" is not an index on any partition of table \"{}\".", cidx.name, prel.name)));
        }
        if !same_definition(&cidx, &index_for_partition(&pidx, prel, crel)?) {
            return Err(mismatch("The index definitions do not match.".to_string()));
        }
        let pcon = pidx.constraint;
        if pcon.is_some() && cidx.constraint.is_none() {
            return Err(mismatch(format!(
                "The index \"{}\" belongs to a constraint in table \"{}\" but no constraint exists for index \"{}\".",
                pidx.name, prel.name, cidx.name
            )));
        }
        self.update_index(child, |i| {
            i.parent = parent;
            Ok(())
        })?;
        if let (Some(c), Some(p)) = (cidx.constraint, pcon) {
            self.update_constraint(c, |c| {
                c.parent = p;
                c.is_local = false;
                c.inh_count = 1;
                Ok(())
            })?;
        }
        self.validate_partitioned_index(parent)
    }

    /// Mark a partitioned index valid once every partition has a valid index attached to it, then
    /// look at the index above it (PG `validatePartitionedIndex`).
    fn validate_partitioned_index(&mut self, index: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let Some(idx) = snap.index(index) else { return Err(errors::cache_lookup_failed("index", index)) };
        let complete = partition::partitions_of(&snap, idx.table)?
            .iter()
            .all(|(child, _)| self.data().indexes.values().any(|i| i.table == *child && i.parent == index && i.valid));
        if !complete {
            return Ok(());
        }
        let above = idx.parent;
        if !idx.valid {
            self.update_index(index, |i| {
                i.valid = true;
                Ok(())
            })?;
        }
        if above != 0 {
            self.validate_partitioned_index(above)?;
        }
        Ok(())
    }

    /// Give a newly created partition a counterpart of every index of its parent.
    pub(crate) fn clone_parent_indexes(&mut self, parent: Oid, child: Oid) -> Result<()> {
        let mut indexes: Vec<Oid> =
            self.data().indexes.values().filter(|i| i.table == parent).map(|i| i.oid).collect();
        indexes.sort_unstable();
        for index in indexes {
            self.clone_index_to_partition(index, child, true)?;
        }
        Ok(())
    }

    /// Adopt an equivalent index of `child` as the partition of `parent_index`, or create one.
    /// `new_table` marks a partition created by this statement (empty: nothing to build).
    fn clone_index_to_partition(&mut self, parent_index: Oid, child: Oid, new_table: bool) -> Result<()> {
        let snap = self.snapshot()?;
        let pidx = snap.index(parent_index).cloned().ok_or_else(|| errors::cache_lookup_failed("index", parent_index))?;
        let prel = snap.relation(pidx.table).ok_or_else(|| errors::cache_lookup_failed("relation", pidx.table))?;
        let crel = snap.relation(child).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", child))?;
        let pcon = pidx.constraint.and_then(|c| self.data().constraints.get(&c).cloned());

        let mut wanted = index_for_partition(&pidx, prel, &crel)?;
        let attnum_of = |attnum: i16| partition_attnum(prel, &crel, attnum);

        let existing = self
            .data()
            .indexes
            .values()
            .filter(|i| i.table == child && i.parent == 0 && i.oid != parent_index)
            .filter(|i| same_definition(i, &wanted) && i.valid)
            .filter(|i| {
                let kind = i.constraint.and_then(|c| self.data().constraints.get(&c)).map(|c| c.kind);
                pcon.as_ref().is_none_or(|p| kind == Some(p.kind))
            })
            .map(|i| (i.oid, i.constraint))
            .min();
        if let Some((oid, constraint)) = existing {
            self.update_index(oid, |i| {
                i.parent = parent_index;
                Ok(())
            })?;
            if let (Some(c), Some(p)) = (constraint, &pcon) {
                let parent = p.oid;
                self.update_constraint(c, |c| {
                    c.parent = parent;
                    c.is_local = false;
                    c.inh_count = 1;
                    Ok(())
                })?;
            }
            return self.propagate_index(oid);
        }

        let primary = wanted.primary;
        if primary && self.data().constraints.values().any(|c| c.table == child && c.kind == ConstraintKind::PrimaryKey) {
            return Err(errors::multiple_primary_keys(&crel.name));
        }
        let names: Vec<String> = wanted.keys.iter().map(|k| k.name.clone()).collect();
        wanted.name = naming::choose_index_name(
            &snap,
            crel.namespace,
            &crel.name,
            &names,
            primary,
            pcon.is_some() && !primary,
            &[],
        )?;
        wanted.oid = self.new_oid()?;
        wanted.namespace = crel.namespace;
        wanted.owner = crel.owner;
        wanted.persistence = crel.persistence;
        wanted.parent = parent_index;
        wanted.clustered = false;
        wanted.replident = false;

        let mut con: Option<Constraint> = None;
        if let Some(p) = &pcon {
            let columns = p.columns.iter().map(|a| attnum_of(*a)).collect::<Result<Vec<_>>>()?;
            if primary {
                for attnum in &columns {
                    self.ensure_inherited_not_null(pidx.table, child, *attnum, new_table)?;
                }
            }
            let oid = self.new_oid()?;
            wanted.constraint = Some(oid);
            con = Some(Constraint {
                oid,
                name: wanted.name.clone(),
                namespace: crel.namespace,
                table: child,
                columns,
                index: wanted.oid,
                parent: p.oid,
                is_local: false,
                inh_count: 1,
                ..p.clone()
            });
        }
        let index = wanted.oid;
        self.put(CatalogObject::Index(wanted))?;
        self.record_created(ObjectAddress::relation(index));
        if let Some(con) = con {
            let oid = con.oid;
            self.put(CatalogObject::Constraint(con))?;
            self.record_created(ObjectAddress::constraint(oid));
        }
        if crel.kind == RelKind::PartitionedTable {
            return self.propagate_index(index);
        }
        if !new_table {
            self.follow_up(FollowUp::BuildIndex { index, table: child });
        }
        Ok(())
    }

    /// The NOT NULL a primary key added to a partitioned table puts on a partition's column.
    fn ensure_inherited_not_null(&mut self, parent: Oid, child: Oid, attnum: i16, new_table: bool) -> Result<()> {
        let snap = self.snapshot()?;
        let column = snap.relation(child).and_then(|r| r.column(attnum)).map(|c| c.name.clone()).unwrap_or_default();
        let parent_attnum = snap.relation(parent).and_then(|r| r.column_by_name(&column)).map(|c| c.attnum);
        let name = self
            .data()
            .constraints
            .values()
            .find(|c| {
                c.table == parent && c.kind == ConstraintKind::NotNull && c.columns.first().copied() == parent_attnum
            })
            .map(|c| c.name.clone());
        let (oid, new) = self.ensure_not_null(child, attnum, name.as_deref(), !new_table)?;
        if new {
            self.update_constraint(oid, |c| {
                c.is_local = false;
                c.inh_count = 1;
                Ok(())
            })?;
            self.record_created(ObjectAddress::constraint(oid));
        }
        Ok(())
    }
}
