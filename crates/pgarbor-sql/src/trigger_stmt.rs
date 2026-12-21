//! AST of the trigger and event-trigger statements parsed by `parser_trigger` (amendment
//! triggers-01). Names are kept as written so the binder folds and truncates them; positions are
//! 1-based character positions.
use pgarbor_catalog::model::{TriggerEnabled, TriggerEvent, TriggerTiming};
use sqlparser::ast::{Expr, Ident, ObjectName};

/// `CREATE [OR REPLACE] [CONSTRAINT] TRIGGER`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateTrigger {
    pub or_replace: bool,
    pub name: Ident,
    pub timing: TriggerTiming,
    pub events: Vec<TriggerEvent>,
    /// `UPDATE OF` columns.
    pub columns: Vec<Ident>,
    pub table: ObjectName,
    pub constraint: Option<ConstraintClause>,
    pub transitions: Vec<Transition>,
    pub row: bool,
    pub when: Option<Expr>,
    pub function: ObjectName,
    pub args: Vec<String>,
}

/// What only `CREATE CONSTRAINT TRIGGER` has.
#[derive(Clone, Debug, PartialEq)]
pub struct ConstraintClause {
    pub from: Option<ObjectName>,
    pub deferrable: bool,
    pub initially_deferred: bool,
}

/// One item of `REFERENCING`.
#[derive(Clone, Debug, PartialEq)]
pub struct Transition {
    pub new: bool,
    /// `TABLE` (false: the unsupported `ROW`).
    pub table: bool,
    pub name: Ident,
}

/// `WHEN variable IN (values)` of CREATE EVENT TRIGGER.
#[derive(Clone, Debug, PartialEq)]
pub struct EventFilter {
    pub variable: Ident,
    pub values: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TriggerStmt {
    Create(Box<CreateTrigger>),
    Rename { name: Ident, table: ObjectName, new_name: Ident },
    DependsOnExtension { name: Ident, table: ObjectName, remove: bool, extension: Ident },
    Drop { if_exists: bool, name: Ident, table: ObjectName, cascade: bool },
    Comment { name: Ident, table: ObjectName, comment: Option<String> },
    CreateEvent { name: Ident, event: Ident, filters: Vec<EventFilter>, function: ObjectName },
    EnableEvent { name: Ident, mode: TriggerEnabled },
    EventOwner { name: Ident, owner: Ident },
    RenameEvent { name: Ident, new_name: Ident },
    DropEvent { if_exists: bool, names: Vec<Ident>, cascade: bool },
    CommentEvent { name: Ident, comment: Option<String> },
}
