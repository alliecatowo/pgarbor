//! Indexes and PRIMARY KEY / UNIQUE constraints of partitioned tables (PostgreSQL `DefineIndex`
//! recursion and `AttachPartitionEnsureIndexes`): the index on a partitioned table has no storage,
//! every partition carries a matching index linked to it by `Index::parent` (and, when a
//! constraint owns it, a matching constraint linked by `Constraint::parent`).

use pgarbor_common::{Oid, PgError, Result, SqlState};

use crate::ddl::spec::FollowUp;
use crate::errors;
use crate::index_am::{builtin_opclass, default_opclass, search_strategy};
use crate::model::{CatalogObject, Constraint, ConstraintKind, Index, IndexMethod, ObjClass, ObjectAddress, RelKind, Relation};
use crate::naming;
use crate::partition;
use crate::txn::CatalogTxn;

impl<'a> CatalogTxn<'a> {
    /// A unique index of a partitioned table must include every partition key column.
    pub(crate) fn check_partitioned_unique(&mut self, rel: &Relation, index: &Index) -> Result<()> {
        let Some(key) = &rel.partition_key else { return Ok(()) };
        if !index.unique {
            return Ok(());
        }
        let env = self.env()?;
        let partition_method = if key.strategy == b'h' { IndexMethod::Hash } else { IndexMethod::Btree };
        let partition_eq_strategy = if key.strategy == b'h' { 1 } else { 3 };
        let what = if index.primary { "PRIMARY KEY" } else { "UNIQUE" };
        let key_columns = index.keys.iter().take(usize::from(index.n_key_columns));
        for (i, attnum) in key.columns.iter().enumerate() {
            if *attnum == 0 {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("unsupported {what} constraint with partition key definition"),
                )
                .with_detail(format!("{what} constraints cannot be used when partition keys include expressions.")));
            }
            let column = rel.column(*attnum).ok_or_else(|| errors::cache_lookup_failed("relation", rel.oid))?;
            let opclass = default_opclass(&env, column.type_id.oid, partition_method).and_then(builtin_opclass);
            let equality = opclass.and_then(|opclass| {
                crate::builtin::ext_rows::AMOPS.iter().find(|r| {
                    r.1 == opclass.family && r.2 == opclass.input_type && r.3 == opclass.input_type
                        && r.4 == partition_eq_strategy && r.5 == b's'
                }).map(|r| r.6)
            });
            if !key_columns.clone().any(|k| {
                k.column == Some(*attnum) && k.collation == key.collations.get(i).copied().unwrap_or(column.collation)
                    && equality.is_some_and(|eq| search_strategy(k.opclass, eq) == Some(3))
            }) {
                let column = &column.name;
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
            if !snap.indexes_of(child).iter().any(|i| i.parent == index) {
                self.clone_index_to_partition(index, child, false)?;
            }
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

        // Columns are matched by name: the partition may number them differently.
        let attnum_of = |attnum: i16| -> Result<i16> {
            let name = prel.column(attnum).map(|c| c.name.as_str()).unwrap_or_default();
            crel.column_by_name(name).map(|c| c.attnum).ok_or_else(|| errors::column_does_not_exist(name))
        };
        let mut wanted = pidx.clone();
        wanted.table = child;
        let same_layout = prel
            .columns
            .iter()
            .filter(|c| !c.dropped)
            .all(|c| attnum_of(c.attnum).is_ok_and(|a| a == c.attnum));
        let retarget = |deps: &mut Vec<ObjectAddress>| {
            for d in deps.iter_mut().filter(|d| d.class == ObjClass::Relation && d.oid == pidx.table) {
                d.oid = child;
            }
        };
        for key in &mut wanted.keys {
            if let Some(a) = key.column {
                key.column = Some(attnum_of(a)?);
            }
            if let Some(e) = &mut key.expr {
                if !same_layout {
                    return Err(PgError::unimplemented("CAT-13", "expression index on a partition with reordered columns"));
                }
                retarget(&mut e.depends_on);
            }
        }
        if let Some(p) = &mut wanted.predicate {
            if !same_layout {
                return Err(PgError::unimplemented("CAT-13", "partial index on a partition with reordered columns"));
            }
            retarget(&mut p.depends_on);
        }

        let existing = self
            .data()
            .indexes
            .values()
            .filter(|i| i.table == child && i.parent == 0 && i.oid != parent_index)
            .filter(|i| {
                i.method == wanted.method
                    && i.keys.len() == wanted.keys.len()
                    && i.keys.iter().zip(&wanted.keys).all(|(a, b)| {
                        // PostgreSQL CompareIndexInfo ignores per-key ordering and NULLS placement.
                        a.column == b.column && a.expr == b.expr && a.type_id == b.type_id
                            && a.collation == b.collation && a.opclass == b.opclass
                    })
                    && i.n_key_columns == wanted.n_key_columns
                    && i.unique == wanted.unique
                    && i.nulls_not_distinct == wanted.nulls_not_distinct
                    && i.predicate == wanted.predicate
                    && i.immediate == wanted.immediate
                    && i.valid
            })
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
