//! Foreign-key propagation and `DETACH PARTITION` helpers for partitioned tables.
use super::FINALIZE_HINT;
use super::super::alter_column::kind_plural;
use super::super::spec::FollowUp;
use crate::errors;
use crate::model::*;
use crate::naming::choose_constraint_name;
use crate::partition;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::names::format_type;

impl<'a> CatalogTxn<'a> {
    /// Give `partition` (and everything below it) a derived copy of every foreign key of `parent`.
    pub(super) fn clone_parent_foreign_keys(&mut self, parent: Oid, partition: Oid, creating: bool) -> Result<()> {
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
    pub(super) fn partition_cmd_relation(&mut self, oid: Oid, action: &str, allowed: &[RelKind]) -> Result<Relation> {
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
