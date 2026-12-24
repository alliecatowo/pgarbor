//! Order of the sub-commands of one `ALTER TABLE` (PG `ATController` passes).
//!
//! PG sets NOT NULL in the column pass, before keys and CHECK or FOREIGN KEY constraints are added.
//! A PRIMARY KEY therefore finds a NOT NULL that the same statement names, and reuses it instead of
//! creating an auto-named one. This module moves such NOT NULL commands to the front of their run of
//! `ADD CONSTRAINT` commands; nothing else changes its place.

use pgarbor_catalog::ddl::spec::ConstraintSpecKind;
use pgarbor_common::Oid;
use pgarbor_sql::ir::AlterTableCmd;

fn is_add_constraint(cmd: &AlterTableCmd) -> bool {
    matches!(cmd, AlterTableCmd::AddConstraint(_))
}

fn is_add_not_null(cmd: &AlterTableCmd) -> bool {
    matches!(cmd, AlterTableCmd::AddConstraint(spec) if matches!(spec.kind, ConstraintSpecKind::NotNull { .. }))
}

/// Moves each `ADD CONSTRAINT ... NOT NULL` to the start of the run of `ADD CONSTRAINT` commands it is
/// in. The run is never crossed in the other direction, so a column added earlier in the statement
/// still exists when its NOT NULL is applied.
pub(crate) fn not_null_first(commands: &mut [(Oid, &AlterTableCmd)]) {
    for i in 0..commands.len() {
        if !is_add_not_null(commands[i].1) {
            continue;
        }
        let mut start = i;
        while start > 0 && is_add_constraint(commands[start - 1].1) && !is_add_not_null(commands[start - 1].1) {
            start -= 1;
        }
        if start < i {
            commands[start..=i].rotate_right(1);
        }
    }
}
