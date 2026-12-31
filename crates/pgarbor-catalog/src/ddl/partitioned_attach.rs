//! `ALTER TABLE ... ATTACH PARTITION` (PG `ATExecAttachPartition`).
use super::super::alter_column::kind_plural;
use super::super::spec::*;
use crate::errors;
use crate::model::*;
use crate::partition;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};

impl<'a> CatalogTxn<'a> {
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
}
