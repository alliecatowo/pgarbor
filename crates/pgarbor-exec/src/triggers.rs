//! Which triggers a row change or statement fires, and when. PG: `commands/trigger.c`
//! (`ExecBR*Triggers`, `ExecBS*Triggers`, `AfterTriggerSaveEvent`, `TriggerEnabled`).
//! BEFORE triggers run at once; AFTER triggers join the statement's queue in [`crate::after`].
use pgarbor_catalog::model::{Trigger, TriggerEvent, TriggerTiming};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::context::{BindContext, BindSession, Binder};
use pgarbor_sql::binder::ddl_trigger::bind_trigger_condition;
use pgarbor_sql::source::SourceMap;
use pgarbor_types::Datum;

use crate::after::AfterEvent;
use crate::context::ExecContext;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{table_desc, TableDesc};

/// The enabled triggers of `relation` for one firing point, in name order. `updated` are the columns
/// an UPDATE assigns, which `UPDATE OF` triggers are matched against.
fn select(
    cx: &ExecContext,
    relation: Oid,
    timing: TriggerTiming,
    row: bool,
    event: TriggerEvent,
    updated: &[i16],
) -> Vec<Trigger> {
    let replica = cx.se.guc.get("session_replication_role").as_deref() == Some("replica");
    let mut found: Vec<Trigger> = cx
        .se
        .env
        .snapshot()
        .triggers_of(relation)
        .filter(|t| t.timing == timing && t.row == row && t.events.contains(&event) && t.enabled.fires(replica))
        .filter(|t| {
            event != TriggerEvent::Update || t.columns.is_empty() || t.columns.iter().any(|c| updated.contains(c))
        })
        .cloned()
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// Whether any trigger of the table is defined for row changes of this kind before they happen.
pub(crate) fn has_row_before(cx: &ExecContext, relation: Oid, event: TriggerEvent) -> bool {
    cx.se
        .env
        .snapshot()
        .triggers_of(relation)
        .any(|t| t.row && t.timing == TriggerTiming::Before && t.events.contains(&event))
}

/// Whether the table has any statement-level trigger.
pub(crate) fn has_statement_triggers(cx: &ExecContext, relation: Oid) -> bool {
    cx.se.env.snapshot().triggers_of(relation).any(|t| !t.row)
}

/// Evaluate the WHEN condition over the OLD row followed by the NEW row.
fn condition_holds(
    cx: &mut ExecContext,
    trigger: &Trigger,
    width: usize,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
) -> Result<bool> {
    let Some(stored) = &trigger.when else { return Ok(true) };
    let condition = {
        let env = cx.se.stored_text_env();
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: cx.se.services.database_name() },
            io_config: cx.se.io.clone(),
            statement_timestamp: cx.se.txn_ts,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = SourceMap::new(&stored.sql);
        let mut binder = Binder::new(&ctx, &src);
        bind_trigger_condition(&mut binder, stored, trigger.relation)?
    };
    let mut input = Vec::with_capacity(width * 2);
    for image in [old, new] {
        match image {
            Some(row) => input.extend_from_slice(row),
            None => input.resize(input.len() + width, Datum::Null),
        }
    }
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    crate::eval::eval_qual(&mut ex, &condition, &input)
}

/// `suppress_redundant_updates_trigger` (oid 1291), the builtin C trigger that skips an UPDATE
/// which changes nothing. PG: `commands/trigger.c`.
pub(crate) const SUPPRESS_REDUNDANT_UPDATES_TRIGGER: Oid = 1291;

/// Fire one trigger. Builtin C trigger functions run natively; every other trigger is plpgsql.
fn run_trigger(
    cx: &mut ExecContext,
    trigger: &Trigger,
    td: &TableDesc,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
    updated: &[i16],
) -> Result<Option<Vec<Datum>>> {
    if trigger.function == SUPPRESS_REDUNDANT_UPDATES_TRIGGER {
        return suppress_redundant_updates(trigger, td, event, old, new);
    }
    if let Some(config) = crate::tsvector_trigger::ConfigSource::of(trigger.function) {
        return crate::tsvector_trigger::run(cx, config, trigger, td, event, new, updated);
    }
    crate::plpgsql::call_trigger(cx, trigger, td, event, old, new)
}

/// `suppress_redundant_updates_trigger`: only a row-level BEFORE UPDATE trigger may call it. It
/// returns NULL (skip the row) when the NEW image equals the OLD image column by column, and
/// otherwise passes the NEW row on unchanged.
fn suppress_redundant_updates(
    trigger: &Trigger,
    td: &TableDesc,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
) -> Result<Option<Vec<Datum>>> {
    const NAME: &str = "suppress_redundant_updates_trigger";
    let protocol = |msg: &str| PgError::new(SqlState(*b"39P01"), format!("{NAME}: {msg}"));
    if trigger.timing != TriggerTiming::Before {
        return Err(protocol("must be called before update"));
    }
    if !trigger.row {
        return Err(protocol("must be called for each row"));
    }
    if event != TriggerEvent::Update {
        return Err(protocol("must be called on update"));
    }
    let (Some(old), Some(new)) = (old, new) else {
        return Err(protocol("must be called on update"));
    };
    let live = |row: &[Datum]| -> Vec<Datum> {
        td.cols.iter().zip(row).filter(|(col, _)| !col.dropped).map(|(_, v)| v.clone()).collect()
    };
    let (old_live, new_live) = (live(old), live(new));
    if pgarbor_types::record::values_image_eq(&old_live, &new_live)? {
        return Ok(None);
    }
    // Like every trigger result, the row has the live columns only.
    Ok(Some(new_live))
}

/// NEW has no generated values while BEFORE triggers run.
fn clear_generated(td: &TableDesc, row: &mut [Datum]) {
    for (slot, col) in row.iter_mut().zip(&td.cols) {
        if col.generated.is_some() {
            *slot = Datum::Null;
        }
    }
}

/// Recompute the stored generated columns of a row image that the planner did not compute, or that a
/// BEFORE trigger may have changed (PG `ExecComputeStoredGenerated`).
pub(crate) fn recompute_stored(cx: &mut ExecContext, td: &TableDesc, row: &mut Vec<Datum>) -> Result<()> {
    if td.stored_generated.is_empty() {
        return Ok(());
    }
    let mut rt = crate::runtime::Runtime::default();
    let mut ex = crate::runtime::Executor::new(&mut rt, cx);
    crate::dml_update::recompute_generated(&mut ex, &td.stored_generated, row)
}

/// Apply BEFORE ROW triggers, carrying the current NEW image from one to the next, then compute the
/// stored generated columns from the result. `None`: a trigger returned NULL, so the row is skipped.
pub(crate) fn before_row(
    cx: &mut ExecContext,
    td: &TableDesc,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    mut row: Vec<Datum>,
    updated: &[i16],
) -> Result<Option<Vec<Datum>>> {
    let triggers = select(cx, td.oid, TriggerTiming::Before, true, event, updated);
    if triggers.is_empty() {
        return Ok(Some(row));
    }
    if event != TriggerEvent::Delete {
        clear_generated(td, &mut row);
    }
    for trigger in &triggers {
        let new = (event != TriggerEvent::Delete).then_some(row.as_slice());
        if !condition_holds(cx, trigger, td.ncols(), old, new)? {
            continue;
        }
        match run_trigger(cx, trigger, td, event, old, new, updated)? {
            None => return Ok(None),
            Some(values) if event != TriggerEvent::Delete => {
                let live_slots =
                    row.iter_mut().zip(&td.cols).filter_map(|(slot, col)| (!col.dropped).then_some(slot));
                for (slot, value) in live_slots.zip(values) {
                    *slot = value;
                }
            }
            Some(_) => {}
        }
    }
    if event != TriggerEvent::Delete {
        // A value a trigger assigned to a generated column does not survive.
        clear_generated(td, &mut row);
        recompute_stored(cx, td, &mut row)?;
    }
    Ok(Some(row))
}

/// Fire the INSTEAD OF INSERT triggers of a view, each receiving the row the previous one returned.
/// `None`: a trigger returned NULL, so the row does not count.
pub(crate) fn instead_of_insert(cx: &mut ExecContext, td: &TableDesc, mut row: Vec<Datum>) -> Result<Option<Vec<Datum>>> {
    let event = TriggerEvent::Insert;
    let triggers = select(cx, td.oid, TriggerTiming::InsteadOf, true, event, &[]);
    for trigger in &triggers {
        match run_trigger(cx, trigger, td, event, None, Some(&row), &[])? {
            None => return Ok(None),
            Some(values) => {
                for (slot, value) in row.iter_mut().zip(values) {
                    *slot = value;
                }
            }
        }
    }
    Ok(Some(row))
}

/// Fire the INSTEAD OF UPDATE or DELETE triggers of a view for its row `old`. For an UPDATE `new` is the
/// proposed row and each trigger receives the row the previous one returned. `None`: a trigger returned
/// NULL, so the row does not count. A DELETE returns the old row.
pub(crate) fn instead_of_change(
    cx: &mut ExecContext,
    td: &TableDesc,
    old: &[Datum],
    mut new: Option<Vec<Datum>>,
) -> Result<Option<Vec<Datum>>> {
    let event = if new.is_some() { TriggerEvent::Update } else { TriggerEvent::Delete };
    let triggers = select(cx, td.oid, TriggerTiming::InsteadOf, true, event, &[]);
    for trigger in &triggers {
        match run_trigger(cx, trigger, td, event, Some(old), new.as_deref(), &[])? {
            None => return Ok(None),
            Some(values) => {
                if let Some(row) = new.as_mut() {
                    for (slot, value) in row.iter_mut().zip(values) {
                        *slot = value;
                    }
                }
            }
        }
    }
    Ok(Some(new.unwrap_or_else(|| old.to_vec())))
}

/// Fire the BEFORE STATEMENT triggers of one event.
pub(crate) fn before_statement(cx: &mut ExecContext, relation: Oid, event: TriggerEvent, updated: &[i16]) -> Result<()> {
    let triggers = select(cx, relation, TriggerTiming::Before, false, event, updated);
    if triggers.is_empty() {
        return Ok(());
    }
    let td = table_desc(cx, relation)?;
    for trigger in &triggers {
        if !condition_holds(cx, trigger, td.ncols(), None, None)? {
            continue;
        }
        if run_trigger(cx, trigger, &td, event, None, None, &[])?.is_some() {
            return Err(PgError::new(SqlState(*b"39P01"), "BEFORE STATEMENT trigger cannot return a value"));
        }
    }
    Ok(())
}

/// Queue the AFTER STATEMENT triggers of one event behind the row events queued so far. A trigger
/// already queued for the same table and event moves here, so it fires once however many parts of the
/// statement wrote the table (PG `cancel_prior_stmt_triggers`).
pub(crate) fn queue_after_statement(cx: &mut ExecContext, relation: Oid, event: TriggerEvent, updated: &[i16]) -> Result<()> {
    let triggers = select(cx, relation, TriggerTiming::After, false, event, updated);
    for trigger in triggers {
        let width = table_desc(cx, relation)?.ncols();
        if condition_holds(cx, &trigger, width, None, None)? {
            cx.stmt.after.retain(|queued| {
                !matches!(queued, AfterEvent::Trigger { trigger: t, table, event: e, old: None, new: None, .. }
                    if (*t, *table, *e) == (trigger.oid, relation, event))
            });
            let role = cx.se.env.current_user();
            cx.stmt.after.push(AfterEvent::Trigger { trigger: trigger.oid, table: relation, event, old: None, new: None, role });
        }
    }
    Ok(())
}

/// Queue the AFTER ROW triggers of one row change. PostgreSQL fires all triggers of a row in name
/// order, its internal referential triggers (`RI_ConstraintTrigger_*`) included: `early` picks the
/// triggers whose names sort before those.
pub(crate) fn queue_after_row(
    cx: &mut ExecContext,
    td: &TableDesc,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
    updated: &[i16],
    early: bool,
) -> Result<()> {
    let event = match (old, new) {
        (None, _) => TriggerEvent::Insert,
        (_, None) => TriggerEvent::Delete,
        _ => TriggerEvent::Update,
    };
    for trigger in select(cx, td.oid, TriggerTiming::After, true, event, updated) {
        if (trigger.name.as_str() < "RI_") == early && condition_holds(cx, &trigger, td.ncols(), old, new)? {
            cx.stmt.after.push(AfterEvent::Trigger {
                trigger: trigger.oid,
                table: td.oid,
                event,
                old: old.map(<[Datum]>::to_vec),
                new: new.map(<[Datum]>::to_vec),
                role: cx.se.env.current_user(),
            });
        }
    }
    Ok(())
}

/// Run one queued AFTER trigger. Its return value is ignored.
pub(crate) fn fire_after(
    cx: &mut ExecContext,
    trigger: Oid,
    table: Oid,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
) -> Result<()> {
    let found = cx.se.env.snapshot().triggers_of(table).find(|t| t.oid == trigger).cloned();
    let Some(trigger) = found else { return Ok(()) };
    let td = table_desc(cx, table)?;
    run_trigger(cx, &trigger, &td, event, old, new, &[])?;
    Ok(())
}
