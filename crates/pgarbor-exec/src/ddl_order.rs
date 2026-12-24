//! Order of the sub-commands of one `ALTER TABLE` (PG `ATController` passes).
//!
//! PostgreSQL does not run the actions as written: drops come first, then type changes, then new columns,
//! then what is set on columns (NOT NULL among it, so that a PRIMARY KEY of the same statement finds it),
//! then indexes, then the other constraints and defaults, then the rest. Within a pass the written order
//! holds.

use std::collections::HashSet;

use pgarbor_catalog::ddl::spec::ConstraintSpecKind;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::AlterTableCmd;

/// PG `AlterTablePass`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pass {
    Drop,
    AlterType,
    AddColumn,
    SetExpression,
    ColumnAttributes,
    AddIndexConstraint,
    AddIndex,
    AddOtherConstraint,
    Misc,
}

fn pass(cmd: &AlterTableCmd) -> Pass {
    use AlterTableCmd as C;
    match cmd {
        C::OnTypedTable { cmd, .. } => pass(cmd),
        C::DropColumn { .. }
        | C::DropConstraint { .. }
        | C::DropNotNull { .. }
        | C::DropExpression { .. }
        | C::DropIdentity { .. }
        | C::SetDefault { expr: None, .. } => Pass::Drop,
        C::AlterColumnType { .. } => Pass::AlterType,
        C::AddColumn { .. } => Pass::AddColumn,
        C::SetExpression { .. } => Pass::SetExpression,
        C::SetNotNull { .. } => Pass::ColumnAttributes,
        C::AddConstraint(spec) => match spec.kind {
            ConstraintSpecKind::NotNull { .. } => Pass::ColumnAttributes,
            ConstraintSpecKind::UsingIndex { .. } => Pass::AddIndexConstraint,
            ConstraintSpecKind::PrimaryKey { .. }
            | ConstraintSpecKind::Unique { .. }
            | ConstraintSpecKind::Exclusion { .. } => Pass::AddIndex,
            _ => Pass::AddOtherConstraint,
        },
        C::SetDefault { .. } | C::AddIdentity { .. } | C::SetIdentity { .. } => Pass::AddOtherConstraint,
        _ => Pass::Misc,
    }
}

/// Puts `commands` in the order they run in, and refuses two type changes of one column.
pub(crate) fn in_pass_order(commands: &mut [(Oid, &AlterTableCmd)]) -> Result<()> {
    let mut retyped = HashSet::new();
    for &(table, cmd) in commands.iter() {
        let cmd = match cmd {
            AlterTableCmd::OnTypedTable { cmd, .. } => cmd,
            other => other,
        };
        if let AlterTableCmd::AlterColumnType { column, .. } = cmd {
            if !retyped.insert((table, column.as_str())) {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("cannot alter type of column \"{column}\" twice"),
                ));
            }
        }
    }
    commands.sort_by_key(|(_, cmd)| pass(cmd));
    Ok(())
}
