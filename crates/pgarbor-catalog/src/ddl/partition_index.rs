//! Indexes and PRIMARY KEY / UNIQUE / EXCLUDE constraints of partitioned tables (PostgreSQL `DefineIndex`
//! recursion and `AttachPartitionEnsureIndexes`): the index on a partitioned table has no storage,
//! every partition carries a matching index linked to it by `Index::parent` (and, when a
//! constraint owns it, a matching constraint linked by `Constraint::parent`).

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::builtin_operator;

use crate::ddl::inherit::remap_expr;
use crate::ddl::spec::FollowUp;
use crate::env::CatalogEnv;
use crate::errors;
use crate::index_am;
use crate::model::{
    CatalogObject, Constraint, ConstraintKind, Index, IndexMethod, ObjectAddress, RelKind, Relation, StoredExpr,
};
use crate::naming;
use crate::partition;
use crate::txn::CatalogTxn;

impl<'a> CatalogTxn<'a> {
    /// A unique or exclusion index of a partitioned table must compare every partition key column
    /// for equality, under the partition key's own collation and equality operator: only then can
    /// two conflicting rows never be in different partitions.
    pub(crate) fn check_partitioned_unique(&mut self, rel: &Relation, index: &Index) -> Result<()> {
        let Some(key) = &rel.partition_key else { return Ok(()) };
        if !index.unique && !index.exclusion {
            return Ok(());
        }
        let env = self.env()?;
        let what = match (index.primary, index.unique) {
            (true, _) => "PRIMARY KEY",
            (false, true) => "UNIQUE",
            (false, false) => "EXCLUDE",
        };
        let exclusion_ops = self.exclusion_operators(index);
        for (attnum, item) in key.columns.iter().zip(partition::key_items(&env, rel)) {
            if *attnum == 0 {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("unsupported {what} constraint with partition key definition"),
                )
                .with_detail(format!("{what} constraints cannot be used when partition keys include expressions.")));
            }
            let column = rel.column(*attnum).ok_or_else(|| errors::cache_lookup_failed("attribute", rel.oid))?;
            let key_equality = index_am::equality_operator(&env, item.opclass);
            let mut found = false;
            for (i, k) in index.key_columns().iter().enumerate() {
                if k.column != Some(*attnum) || k.collation != item.collation {
                    continue;
                }
                let operator = if index.exclusion {
                    exclusion_ops.get(i).copied()
                } else {
                    index_am::equality_operator(&env, k.opclass)
                };
                if operator.is_some() && operator == key_equality {
                    found = true;
                    break;
                }
                if index.exclusion {
                    let name = operator.and_then(builtin_operator).map(|o| o.name).unwrap_or("?");
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!(
                            "cannot match partition key to index on column \"{}\" using non-equal operator \"{name}\"",
                            column.name
                        ),
                    ));
                }
            }
            if !found {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "unique constraint on partitioned table must include all partitioning columns",
                )
                .with_detail(format!(
                    "{what} constraint on table \"{}\" lacks column \"{}\" which is part of the partition key.",
                    rel.name, column.name
                )));
            }
        }
        Ok(())
    }

    /// The operator of every key of an exclusion index; empty for any other index.
    fn exclusion_operators(&self, index: &Index) -> Vec<Oid> {
        let con = index.constraint.filter(|_| index.exclusion).and_then(|c| self.data().constraints.get(&c));
        con.map(|c| c.exclusion_ops.clone()).unwrap_or_default()
    }

    /// PG `CompareIndexInfo`: `a` and `b`, indexes of one table, enforce and answer the same thing.
    /// Key order (`DESC`, `NULLS FIRST`), storage parameters, deferrability and the names of index
    /// columns make no difference.
    fn same_index_definition(&self, env: &CatalogEnv, a: &Index, b: &Index) -> bool {
        let key_columns = usize::from(a.n_key_columns);
        a.method == b.method
            && a.unique == b.unique
            && a.nulls_not_distinct == b.nulls_not_distinct
            && a.n_key_columns == b.n_key_columns
            && a.keys.len() == b.keys.len()
            && a.keys.iter().zip(&b.keys).enumerate().all(|(i, (x, y))| {
                let compared = i < key_columns;
                x.column == y.column
                    && x.expr == y.expr
                    && (!compared
                        || x.collation == y.collation
                            && index_am::opclass_family(env, x.opclass) == index_am::opclass_family(env, y.opclass))
            })
            && a.predicate == b.predicate
            && a.exclusion == b.exclusion
            && self.exclusion_operators(a) == self.exclusion_operators(b)
    }

    /// After `index` was created on a table: if that table is partitioned, validate the index and
    /// create its counterpart on every existing partition.
    pub(crate) fn propagate_index(&mut self, index: Oid) -> Result<()> {
        self.propagate_index_to_partitions(index, true, false)
    }

    /// `propagate_index` for CREATE INDEX: PG `DefineIndex` names the table it was run on when a foreign
    /// partition is below it, not the table that holds the foreign partition.
    pub(crate) fn propagate_created_index(&mut self, index: Oid) -> Result<()> {
        self.propagate_index_to_partitions(index, true, true)
    }

    /// `check_rights`: a partition that gets a new index needs CREATE on its schema (PG `DefineIndex`
    /// recursion). ATTACH and CREATE TABLE .. PARTITION OF skip that check (PG `AttachPartitionEnsureIndexes`).
    fn propagate_index_to_partitions(&mut self, index: Oid, check_rights: bool, name_top: bool) -> Result<()> {
        let snap = self.snapshot()?;
        let Some(idx) = snap.index(index) else { return Err(errors::cache_lookup_failed("index", index)) };
        let table = idx.table;
        let rel = snap.relation(table).ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
        if rel.kind != RelKind::PartitionedTable {
            return Ok(());
        }
        self.check_partitioned_unique(rel, idx)?;
        // PG `DefineIndex`: a foreign table gets no index, so a unique or primary key index cannot
        // be made on a tree that holds one (any level below the table).
        if idx.unique || idx.primary {
            // PG reports the table that directly holds the foreign partition (recursion names it).
            let holder = if name_top {
                has_foreign_partition(&snap, table)?.then_some(table)
            } else {
                partition::all_partitions_of(&snap, table)?.iter().find_map(|(c, _)| {
                    let r = snap.relation(*c).filter(|r| r.kind == RelKind::ForeignTable)?;
                    r.partition_of.as_ref().map(|(p, _)| *p).or(Some(table))
                })
            };
            if let Some(holder) = holder {
                let name = snap.relation(holder).map_or_else(|| rel.name.clone(), |h| h.name.clone());
                return Err(PgError::new(
                    SqlState::WRONG_OBJECT_TYPE,
                    format!("cannot create unique index on partitioned table \"{name}\""),
                )
                .with_detail(format!("Table \"{name}\" contains partitions that are foreign tables.")));
            }
        }
        let mut valid = true;
        for (child, _) in partition::partitions_of(&snap, table)? {
            let attached = snap.indexes_of(child).iter().find(|i| i.parent == index).map(|i| i.valid);
            valid &= match attached {
                Some(valid) => valid,
                None => self.clone_index_to_partition(index, child, false, true, check_rights)?,
            };
        }
        if !valid {
            self.mark_index_invalid(index)?;
        }
        Ok(())
    }

    fn mark_index_invalid(&mut self, index: Oid) -> Result<()> {
        self.update_index(index, |i| {
            i.valid = false;
            Ok(())
        })
    }

    /// `ONLY` a partitioned table: no partition gets the index, so it is invalid if there are any.
    pub(crate) fn leave_index_unpropagated(&mut self, index: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let idx = snap.index(index).ok_or_else(|| errors::cache_lookup_failed("index", index))?;
        let rel = snap.relation(idx.table).ok_or_else(|| errors::cache_lookup_failed("relation", idx.table))?;
        self.check_partitioned_unique(rel, idx)?;
        if partition::partitions_of(&snap, idx.table)?.is_empty() {
            return Ok(());
        }
        self.mark_index_invalid(index)
    }

    /// Give a new or newly attached partition a counterpart of every index of its parent.
    /// `new_table` marks a partition created by this statement (empty: nothing to build).
    pub(crate) fn clone_parent_indexes(&mut self, parent: Oid, child: Oid, new_table: bool) -> Result<()> {
        let mut indexes: Vec<Oid> =
            self.data().indexes.values().filter(|i| i.table == parent).map(|i| i.oid).collect();
        indexes.sort_unstable();
        for index in indexes {
            // ATTACH PARTITION leaves an index that is not valid alone.
            self.clone_index_to_partition(index, child, new_table, false, false)?;
        }
        Ok(())
    }

    /// Adopt an equivalent index of `child` as the partition of `parent_index`, or create one.
    /// `new_table` marks a partition created by this statement (empty: nothing to build).
    /// `adopt_invalid`: an index that is not valid can be the equivalent one.
    /// Returns whether the partition's index is valid.
    fn clone_index_to_partition(
        &mut self,
        parent_index: Oid,
        child: Oid,
        new_table: bool,
        adopt_invalid: bool,
        check_rights: bool,
    ) -> Result<bool> {
        let snap = self.snapshot()?;
        let pidx = snap.index(parent_index).cloned().ok_or_else(|| errors::cache_lookup_failed("index", parent_index))?;
        let prel = snap.relation(pidx.table).ok_or_else(|| errors::cache_lookup_failed("relation", pidx.table))?;
        let crel = snap.relation(child).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", child))?;
        // PG `DefineIndex` and `AttachPartitionEnsureIndexes` pass over a foreign partition: it gets no index.
        // A tree with a unique index refuses one before this.
        if crel.kind == RelKind::ForeignTable {
            return Ok(true);
        }
        let pcon = pidx.constraint.and_then(|c| self.data().constraints.get(&c).cloned());

        let attnum_of = |attnum: i16| attnum_by_name(prel, &crel, attnum);
        let mut wanted = index_on_partition(&pidx, prel, &crel)?;

        let env = self.env()?;
        let existing = self
            .data()
            .indexes
            .values()
            .filter(|i| i.table == child && i.parent == 0 && i.oid != parent_index && (i.valid || adopt_invalid))
            .filter(|i| self.same_index_definition(&env, i, &wanted))
            .filter(|i| {
                let kind = i.constraint.and_then(|c| self.data().constraints.get(&c)).map(|c| c.kind);
                pcon.as_ref().is_none_or(|p| kind == Some(p.kind))
            })
            .map(|i| (i.oid, i.constraint, i.valid))
            .min();
        if let Some((oid, constraint, valid)) = existing {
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
            // An adopted index of a partitioned partition already has its own partitions, or is invalid.
            return Ok(valid);
        }

        // Only a new index needs CREATE on the partition's schema: an adopted one is never built.
        if check_rights {
            self.require_schema_create(crel.namespace)?;
        }
        let primary = wanted.primary;
        if primary && self.data().constraints.values().any(|c| c.table == child && c.kind == ConstraintKind::PrimaryKey) {
            return Err(errors::multiple_primary_keys(&crel.name));
        }
        // The index columns keep the parent's names, even if the table's column was renamed since.
        let names: Vec<String> = wanted.keys.iter().map(|k| k.name.clone()).collect();
        wanted.name = if wanted.exclusion && !wanted.unique {
            naming::choose_exclusion_name(&snap, crel.namespace, &crel.name, &names)
        } else {
            let unique_constraint = pcon.is_some() && !primary;
            naming::choose_index_name(&snap, crel.namespace, &crel.name, &names, primary, unique_constraint, &[])?
        };
        wanted.oid = self.new_oid()?;
        wanted.namespace = crel.namespace;
        wanted.owner = crel.owner;
        wanted.persistence = crel.persistence;
        wanted.parent = parent_index;
        // PG `generateClonedIndexStmt` names the parent's tablespace, unless it is the default one.
        let partitioned = crel.kind == RelKind::PartitionedTable;
        wanted.tablespace = self.place_relation(None, pidx.tablespace, crel.persistence, partitioned)?;
        wanted.valid = true;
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
                no_inherit: false,
                triggers: self.trigger_oids(p)?,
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
            self.propagate_index_to_partitions(index, check_rights, false)?;
            return Ok(self.data().indexes.get(&index).is_some_and(|i| i.valid));
        }
        if !new_table {
            self.follow_up(FollowUp::BuildIndex { index, table: child });
        }
        Ok(true)
    }

    /// ALTER INDEX `parent` ATTACH PARTITION `child` (PG `ATExecAttachPartitionIdx`).
    pub fn attach_index_partition(&mut self, parent: Oid, child: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let pidx = snap.index(parent).cloned().ok_or_else(|| errors::cache_lookup_failed("index", parent))?;
        let cidx = snap.index(child).cloned().ok_or_else(|| errors::cache_lookup_failed("index", child))?;
        self.require_owner(&ObjectAddress::relation(parent))?;
        if cidx.parent == parent {
            // The partition's index may have been rebuilt since.
            return if pidx.valid { Ok(()) } else { self.validate_partitioned_index(parent) };
        }
        let prel = snap.relation(pidx.table).ok_or_else(|| errors::cache_lookup_failed("relation", pidx.table))?;
        let crel = snap.relation(cidx.table).ok_or_else(|| errors::cache_lookup_failed("relation", cidx.table))?;
        let refuse = |state: SqlState, detail: String| {
            PgError::new(state, format!("cannot attach index \"{}\" as a partition of index \"{}\"", cidx.name, pidx.name))
                .with_detail(detail)
        };
        let state = SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE;
        if snap.indexes_of(cidx.table).iter().any(|i| i.parent == parent) {
            return Err(refuse(state, format!("Another index is already attached for partition \"{}\".", crel.name)));
        }
        if cidx.parent != 0 {
            return Err(refuse(state, format!("Index \"{}\" is already attached to another index.", cidx.name)));
        }
        if crel.partition_of.as_ref().is_none_or(|(p, _)| *p != prel.oid) {
            let detail = format!("Index \"{}\" is not an index on any partition of table \"{}\".", cidx.name, prel.name);
            return Err(refuse(state, detail));
        }
        let env = self.env()?;
        if !index_on_partition(&pidx, prel, crel).is_ok_and(|wanted| self.same_index_definition(&env, &cidx, &wanted)) {
            return Err(refuse(SqlState::INVALID_OBJECT_DEFINITION, "The index definitions do not match.".into()));
        }
        let constraints = match pidx.constraint {
            Some(p) => {
                let Some(c) = cidx.constraint else {
                    let detail = format!(
                        "The index \"{}\" belongs to a constraint in table \"{}\" but no constraint exists for index \"{}\".",
                        pidx.name, prel.name, cidx.name
                    );
                    return Err(refuse(SqlState::INVALID_OBJECT_DEFINITION, detail));
                };
                Some((p, c))
            }
            None => None,
        };
        self.update_index(child, |i| {
            i.parent = parent;
            Ok(())
        })?;
        if let Some((p, c)) = constraints {
            self.update_constraint(c, |c| {
                c.parent = p;
                c.is_local = false;
                c.inh_count = 1;
                Ok(())
            })?;
        }
        self.validate_partitioned_index(parent)
    }

    /// PG `validatePartitionedIndex`: an index of a partitioned table becomes valid once every
    /// partition has a valid index attached to it.
    fn validate_partitioned_index(&mut self, index: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let Some(idx) = snap.index(index) else { return Err(errors::cache_lookup_failed("index", index)) };
        let complete = partition::partitions_of(&snap, idx.table)?
            .iter()
            .all(|(child, _)| snap.indexes_of(*child).iter().any(|i| i.parent == index && i.valid));
        if idx.valid || !complete {
            return Ok(());
        }
        let parent = idx.parent;
        self.update_index(index, |i| {
            i.valid = true;
            Ok(())
        })?;
        if parent != 0 {
            return self.validate_partitioned_index(parent);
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

/// Columns are matched by name: a partition may number them differently.
fn attnum_by_name(prel: &Relation, crel: &Relation, attnum: i16) -> Result<i16> {
    let name = prel.column(attnum).map(|c| c.name.as_str()).unwrap_or_default();
    crel.column_by_name(name).map(|c| c.attnum).ok_or_else(|| errors::column_does_not_exist(name))
}

/// The definition `pidx` (of the partitioned table `prel`) has on the partition `crel`.
fn index_on_partition(pidx: &Index, prel: &Relation, crel: &Relation) -> Result<Index> {
    let child = crel.oid;
    // Columns are matched by name: the partition may number them differently.
    let attnum_of = |attnum: i16| attnum_by_name(prel, crel, attnum);
    let mut wanted = pidx.clone();
    wanted.table = child;
    // Expressions name their columns; only the recorded dependencies carry attribute numbers.
    let remap = |e: &StoredExpr| -> StoredExpr {
        let mut out = remap_expr(e, pidx.table, child, &|a| attnum_of(a).ok());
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

/// Whether a foreign table is a partition of `table` or of a partition below it, at any depth.
fn has_foreign_partition(snap: &crate::snapshot::CatalogSnapshot, table: Oid) -> Result<bool> {
    for (child, _) in partition::all_partitions_of(snap, table)? {
        if snap.relation(child).is_some_and(|r| r.kind == RelKind::ForeignTable) || has_foreign_partition(snap, child)? {
            return Ok(true);
        }
    }
    Ok(false)
}
