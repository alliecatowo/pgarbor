//! Firing event triggers around DDL (PG `commands/event_trigger.c`): `ddl_command_start` before the
//! command, `table_rewrite` before a rewrite, then `sql_drop` and `ddl_command_end` after it.

use std::cell::{Cell, RefCell};

use pgarbor_catalog::ddl::event_trigger::tag_fires_event_triggers;
use pgarbor_catalog::ddl::ext_spec::{ExtDdl, ExtObjRef};
use pgarbor_catalog::ddl::spec::GrantTarget;
use pgarbor_catalog::model::{ObjClass, ObjectAddress};
use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::stmt::BoundStatement;

use crate::context::ExecContext;
use crate::result::ExecResult;

thread_local! {
    /// Commands that dropped something so far on this thread; `sql_drop` fires when it advances.
    static DROPS: Cell<u64> = const { Cell::new(0) };
    /// Tag of the innermost DDL command running under event triggers, for `table_rewrite`.
    static COMMAND: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub(crate) fn note_drop() {
    DROPS.with(|d| d.set(d.get().wrapping_add(1)));
}

/// Roles, databases, tablespaces and event triggers themselves never fire event triggers.
fn excluded(addr: &ObjectAddress) -> bool {
    matches!(addr.class, ObjClass::Role | ObjClass::Database | ObjClass::Tablespace | ObjClass::EventTrigger)
}

/// The tag `stmt` fires event triggers under, if it does.
fn event_tag(stmt: &BoundStatement) -> Option<String> {
    use BoundStatement as S;
    let tag = match stmt {
        S::CreateTableAs(c) if c.select_into => "SELECT INTO".to_string(),
        S::CreateTableAs(_) => "CREATE TABLE AS".to_string(),
        S::Comment { addr, .. } if excluded(addr) => return None,
        S::Grant { specs, .. }
            if specs.iter().any(|s| matches!(&s.target, GrantTarget::Object(a) if excluded(a))) =>
        {
            return None
        }
        S::Ext(e) if matches!(&**e, ExtDdl::Comment { object: ExtObjRef::EventTrigger(_), .. }) => return None,
        other => other.tag(),
    };
    tag_fires_event_triggers(&tag).then_some(tag)
}

fn fire(cx: &mut ExecContext, event: &str, tag: &str) -> Result<()> {
    let setting = |name: &str| cx.se.guc.get(name);
    if setting("event_triggers").is_some_and(|v| v == "off") {
        return Ok(());
    }
    let replica = setting("session_replication_role").is_some_and(|v| v == "replica");
    // The list is fixed before the first function runs, as in PG.
    let functions: Vec<_> = cx
        .se
        .env
        .snapshot()
        .event_triggers()
        .filter(|t| t.event == event)
        .filter(|t| match t.enabled {
            b'A' => true,
            b'R' => replica,
            b'O' => !replica,
            _ => false,
        })
        .filter(|t| t.tags.is_empty() || t.tags.iter().any(|x| x == tag))
        .map(|t| t.func)
        .collect();
    for oid in functions {
        let function = cx
            .se
            .env
            .snapshot()
            .function(oid)
            .cloned()
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for function {oid}")))?;
        crate::plpgsql::call_event_trigger(cx, &function, event, tag)?;
    }
    Ok(())
}

/// Run `command`, firing the event triggers that apply to `stmt`.
pub(crate) fn around(
    cx: &mut ExecContext,
    stmt: &BoundStatement,
    command: impl FnOnce(&mut ExecContext) -> Result<ExecResult>,
) -> Result<ExecResult> {
    if cx.se.env.snapshot().event_triggers().next().is_none() {
        return command(cx);
    }
    let Some(tag) = event_tag(stmt) else { return command(cx) };
    fire(cx, "ddl_command_start", &tag)?;
    let drops = DROPS.with(Cell::get);
    let outer = COMMAND.with(|c| c.replace(Some(tag.clone())));
    let result = command(cx);
    COMMAND.with(|c| c.replace(outer));
    let result = result?;
    if DROPS.with(Cell::get) != drops {
        fire(cx, "sql_drop", &tag)?;
    }
    fire(cx, "ddl_command_end", &tag)?;
    Ok(result)
}

/// A command is about to rewrite a table.
pub(crate) fn table_rewrite(cx: &mut ExecContext) -> Result<()> {
    match COMMAND.with(|c| c.borrow().clone()) {
        Some(tag) => fire(cx, "table_rewrite", &tag),
        None => Ok(()),
    }
}
