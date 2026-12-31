//! The `pg_constraint` rows of a foreign key that references a partitioned table. Besides the row
//! that declares it, PostgreSQL keeps one for every partition of the referenced table, at any depth
//! (`addFkRecurseReferenced`): same referencing table, `confrelid` the partition, `conparentid` the
//! row for the table above. Enforcement stays with the declaring row; the others name violations and
//! carry the triggers that act on their partition.

use crate::data::CatalogData;
use crate::model::{
    CatalogObject, Constraint, ConstraintKind, FkAction, RelKind, Trigger, TriggerEnabled, TriggerEvent, TriggerTiming,
};
use crate::naming::choose_constraint_name;
use crate::persist::CatalogVersion;
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result};

/// OIDs of rows made up for files written before the rows existed. The catalog's OID counter does
/// not reach this range, and [`CatalogData::max_oid`] leaves it out.
pub(crate) const UPGRADE_OIDS: Oid = 0xF000_0000;

/// What [`referenced_rows`] works with.
pub(crate) struct RowMaker<'a> {
    pub snap: &'a CatalogSnapshot,
    /// Names of the rows made so far, which `snap` does not list.
    pub taken: Vec<String>,
    pub alloc: &'a mut dyn FnMut() -> Result<Oid>,
    pub made: Vec<Constraint>,
}

impl RowMaker<'_> {
    /// Make the rows missing below `key` for the partitions of the table it references (only for
    /// `only`, if given), depth first in partition order. `base` is the name they are numbered from.
    pub fn referenced_rows(&mut self, key: &Constraint, base: &str, only: Option<Oid>) -> Result<()> {
        let Some(upper) = key.fk.as_ref() else { return Ok(()) };
        let snap = self.snap;
        let Some(from) = snap.relation(upper.ref_table).filter(|r| r.kind == RelKind::PartitionedTable) else {
            return Ok(());
        };
        let partitions = crate::partition::all_partitions_of(snap, upper.ref_table)?.into_iter().map(|(c, _)| c);
        for partition in crate::partition::order_partitions(snap, from, partitions.collect()) {
            if only.is_some_and(|o| o != partition) {
                continue;
            }
            let existing = snap.data().constraints.values().find(|c| {
                c.referenced_side && c.parent == key.oid && c.fk.as_ref().is_some_and(|f| f.ref_table == partition)
            });
            if let Some(row) = existing {
                self.referenced_rows(row, base, None)?;
                continue;
            }
            let Some(to) = snap.relation(partition) else { continue };
            let Some(index) = snap.indexes_of(partition).into_iter().find(|i| i.parent == upper.ref_index) else {
                continue;
            };
            let ref_columns = upper
                .ref_columns
                .iter()
                .map(|a| from.column(*a).and_then(|c| to.column_by_name(&c.name)).map(|c| c.attnum))
                .collect::<Option<Vec<i16>>>()
                .ok_or_else(|| PgError::internal(format!("partition {partition} lacks a referenced column")))?;
            let used = self.taken.iter().any(|n| n == base)
                || snap.data().constraints.values().any(|c| c.table == key.table && c.name == base);
            let name = if used {
                choose_constraint_name(snap, key.namespace, base, None, "", &self.taken)?
            } else {
                base.to_string()
            };
            self.taken.push(name.clone());
            let mut fk = upper.clone();
            fk.ref_table = partition;
            fk.ref_columns = ref_columns;
            fk.ref_index = index.oid;
            fk.check_triggers = TriggerEnabled::Origin;
            fk.action_triggers = TriggerEnabled::Origin;
            fk.partition_check_triggers.clear();
            fk.partition_action_triggers.clear();
            let mut row = Constraint {
                oid: (self.alloc)()?,
                name,
                index: index.oid,
                parent: key.oid,
                is_local: false,
                inh_count: 1,
                referenced_side: true,
                detached: false,
                fk: Some(fk),
                triggers: Vec::new(),
                ..key.clone()
            };
            row.triggers = std::iter::repeat_with(|| (self.alloc)()).take(row.trigger_count()).collect::<Result<_>>()?;
            self.made.push(row.clone());
            self.referenced_rows(&row, base, None)?;
        }
        Ok(())
    }
}

/// `snap` with the rows and trigger OIDs an older file does not store.
pub(crate) fn upgrade(version: CatalogVersion, snap: CatalogSnapshot) -> Result<CatalogSnapshot> {
    let constraints = &snap.data().constraints;
    let mut keys: Vec<&Constraint> = constraints.values().filter(|c| c.kind == ConstraintKind::ForeignKey).collect();
    keys.sort_by_key(|c| c.oid);
    let mut next = UPGRADE_OIDS;
    let mut alloc = || {
        while snap.data().oid_in_use(next) {
            next += 1;
        }
        next += 1;
        Ok(next - 1)
    };
    let mut maker = RowMaker { snap: &snap, taken: Vec::new(), alloc: &mut alloc, made: Vec::new() };
    for key in &keys {
        if key.parent == 0 {
            maker.referenced_rows(key, &key.name, None)?;
        }
    }
    let mut changed = maker.made;
    for key in keys {
        if key.triggers.is_empty() && key.trigger_count() > 0 {
            let triggers = std::iter::repeat_with(&mut alloc).take(key.trigger_count()).collect::<Result<_>>()?;
            changed.push(Constraint { triggers, ..key.clone() });
        }
    }
    if changed.is_empty() {
        return Ok(snap);
    }
    let mut data: CatalogData = snap.data().clone();
    for row in changed {
        data.insert(CatalogObject::Constraint(row));
    }
    CatalogSnapshot::build(version, data)
}

/// The triggers PostgreSQL has to enforce `c`: the RI triggers of a foreign key
/// (`createForeignKeyActionTriggers`, `createForeignKeyCheckTriggers`) and the recheck trigger of a
/// deferrable unique constraint. PGArbor enforces both without trigger objects.
pub(crate) fn internal_triggers(snap: &CatalogSnapshot, c: &Constraint) -> Vec<Trigger> {
    let base = |nth: usize, relation: Oid, function: Oid, events: Vec<TriggerEvent>| Trigger {
        oid: c.trigger_oid(nth),
        relation,
        function,
        name: c.trigger_name(nth),
        events,
        timing: TriggerTiming::After,
        row: true,
        columns: Vec::new(),
        args: Vec::new(),
        when: None,
        old_table: None,
        new_table: None,
        constraint: c.oid,
        constraint_relation: 0,
        deferrable: c.deferrable,
        initially_deferred: c.initially_deferred,
        enabled: TriggerEnabled::Origin,
        parent: 0,
    };
    let Some(fk) = c.fk.as_ref().filter(|_| c.kind == ConstraintKind::ForeignKey) else {
        return match c.kind {
            // `unique_key_recheck`. PG gives the trigger of a partition no `tgparentid`.
            ConstraintKind::PrimaryKey | ConstraintKind::Unique | ConstraintKind::Exclusion if c.deferrable => {
                vec![base(0, c.table, 1250, vec![TriggerEvent::Insert, TriggerEvent::Update])]
            }
            _ => Vec::new(),
        };
    };
    c.ri_triggers()
        .map(|nth| {
            // 0 and 1 act on the referenced table for DELETE and UPDATE; 2 and 3 check INSERT and UPDATE.
            let check = nth >= 2;
            let update = nth % 2 == 1;
            let action = if nth == 0 { fk.on_delete } else { fk.on_update };
            // `RI_FKey_*`, each followed by its UPDATE variant.
            let function: Oid = if check {
                1644
            } else {
                match action {
                    FkAction::Cascade => 1646,
                    FkAction::Restrict => 1648,
                    FkAction::SetNull => 1650,
                    FkAction::SetDefault => 1652,
                    FkAction::NoAction => 1654,
                }
            } + Oid::from(update);
            let event = match (update, check) {
                (true, _) => TriggerEvent::Update,
                (false, true) => TriggerEvent::Insert,
                (false, false) => TriggerEvent::Delete,
            };
            // Only checking may wait for the end of the transaction, not acting.
            let waits = check || action == FkAction::NoAction;
            let parent = snap.constraint(c.parent).filter(|p| p.ri_triggers().contains(&nth));
            Trigger {
                constraint_relation: if check { fk.ref_table } else { c.table },
                deferrable: waits && c.deferrable,
                initially_deferred: waits && c.initially_deferred,
                enabled: if check { fk.check_triggers } else { fk.action_triggers },
                parent: parent.map_or(0, |p| p.trigger_oid(nth)),
                ..base(nth, if check { c.table } else { fk.ref_table }, function, vec![event])
            }
        })
        .collect()
}

/// The trigger of `CREATE TRIGGER` or of a constraint that has OID `oid`.
pub(crate) fn any_trigger(snap: &CatalogSnapshot, oid: Oid) -> Option<Trigger> {
    snap.trigger(oid).cloned().or_else(|| {
        let mut constraints = snap.data().constraints.values().filter(|c| c.triggers.contains(&oid));
        constraints.find_map(|c| internal_triggers(snap, c).into_iter().find(|t| t.oid == oid))
    })
}
