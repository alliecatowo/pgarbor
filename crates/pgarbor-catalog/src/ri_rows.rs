//! The `pg_constraint` rows of a foreign key that references a partitioned table. Besides the row
//! that declares it, PostgreSQL keeps one for every partition of the referenced table, at any depth
//! (`addFkRecurseReferenced`): same referencing table, `confrelid` the partition, `conparentid` the
//! row for the table above. Enforcement stays with the declaring row; the others name violations and
//! carry the triggers that act on their partition.

use crate::data::CatalogData;
use crate::model::{CatalogObject, Constraint, ConstraintKind, RelKind, TriggerEnabled};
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
            row.triggers = (0..row.trigger_count()).map(|_| (self.alloc)()).collect::<Result<_>>()?;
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
            let triggers = (0..key.trigger_count()).map(|_| alloc()).collect::<Result<_>>()?;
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
