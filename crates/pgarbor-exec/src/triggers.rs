//! Which triggers a row change or statement fires, and when. PG: `commands/trigger.c`
//! (`ExecBR*Triggers`, `ExecBS*Triggers`, `AfterTriggerSaveEvent`, `TriggerEnabled`).
//! BEFORE triggers run at once; AFTER triggers join the statement's queue in [`crate::after`].
use pgarbor_catalog::model::{ObjClass, Trigger, TriggerEvent, TriggerTiming};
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
    let written = std::cell::OnceCell::new();
    let mut found: Vec<Trigger> = cx
        .se
        .env
        .snapshot()
        .triggers_of(relation)
        .filter(|t| t.timing == timing && t.row == row && t.events.contains(&event) && t.enabled.fires(replica))
        .filter(|t| {
            event != TriggerEvent::Update || t.columns.is_empty() || {
                let written = written.get_or_init(|| expanded_update_columns(cx, relation, updated));
                t.columns.iter().any(|c| written.contains(c))
            }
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

/// The columns an UPDATE that assigns `updated` writes: those and the generated columns computed from
/// them (PG `ExecGetAllUpdatedCols`).
fn expanded_update_columns(cx: &ExecContext, relation: Oid, updated: &[i16]) -> Vec<i16> {
    let mut all = updated.to_vec();
    // PG `ExecInitGenerated`: a BEFORE UPDATE row trigger, even a disabled one, may change any column,
    // so every generated column counts as updated.
    let every = has_row_before(cx, relation, TriggerEvent::Update);
    if let Some(rel) = cx.se.env.snapshot().relation(relation) {
        for col in &rel.columns {
            if col.dropped || col.generated.is_none() || all.contains(&col.attnum) {
                continue;
            }
            if every || col.default.as_ref().is_some_and(|d| d.expr.depends_on.iter().any(|dep| {
                dep.class == ObjClass::Relation && dep.oid == relation
                    && i16::try_from(dep.sub_id).is_ok_and(|attnum| updated.contains(&attnum))
            })) {
                all.push(col.attnum);
            }
        }
    }
    all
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
    let live = |row: &[Datum], generated: bool| -> Vec<Datum> {
        let kept = td.cols.iter().zip(row).filter(|(col, _)| !col.dropped && (generated || col.generated.is_none()));
        kept.map(|(_, v)| v.clone()).collect()
    };
    // The generated columns follow the others and are not computed yet in NEW.
    if pgarbor_types::record::values_image_eq(&live(old, false), &live(new, false))? {
        return Ok(None);
    }
    // Like every trigger result, the row has the live columns only.
    Ok(Some(live(new, true)))
}

/// NEW has no generated values while BEFORE triggers run.
fn clear_generated(td: &TableDesc, row: &mut [Datum]) {
    for (slot, col) in row.iter_mut().zip(&td.cols) {
        if col.generated.is_some() {
            *slot = Datum::Null;
        }
    }
}

/// Compute the stored generated columns of a row image with the expressions of `td`, the relation that
/// stores it (PG `ExecComputeStoredGenerated`).
pub(crate) fn recompute_stored(cx: &mut ExecContext, td: &TableDesc, row: &mut Vec<Datum>) -> Result<()> {
    if td.stored_generated.is_empty() {
        return Ok(());
    }
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    crate::dml_update::recompute_generated(&mut ex, &td.stored_generated, row)
}

/// Apply BEFORE ROW triggers to a row whose stored generated columns are computed, carrying the current
/// NEW image from one to the next; they are computed again from what the triggers leave. `None`: a
/// trigger returned NULL, so the row is skipped.
pub(crate) fn before_row(
    cx: &mut ExecContext,
    td: &TableDesc,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    row: Vec<Datum>,
    updated: &[i16],
) -> Result<Option<Vec<Datum>>> {
    let Some((mut row, ran)) = run_before_row(cx, td, event, old, row, updated)? else { return Ok(None) };
    if ran && event != TriggerEvent::Delete {
        recompute_stored(cx, td, &mut row)?;
    }
    Ok(Some(row))
}

/// [`before_row`] for a row whose stored generated columns are not computed yet: that happens once,
/// after the triggers, even when none of them fires.
pub(crate) fn before_row_computing(
    cx: &mut ExecContext,
    td: &TableDesc,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    row: Vec<Datum>,
    updated: &[i16],
) -> Result<Option<Vec<Datum>>> {
    let Some((mut row, _)) = run_before_row(cx, td, event, old, row, updated)? else { return Ok(None) };
    recompute_stored(cx, td, &mut row)?;
    Ok(Some(row))
}

/// The row the BEFORE ROW triggers leave, and whether there are any: then it has no generated values.
fn run_before_row(
    cx: &mut ExecContext,
    td: &TableDesc,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    mut row: Vec<Datum>,
    updated: &[i16],
) -> Result<Option<(Vec<Datum>, bool)>> {
    let triggers = select(cx, td.oid, TriggerTiming::Before, true, event, updated);
    if triggers.is_empty() {
        return Ok(Some((row, false)));
    }
    let updated = &expanded_update_columns(cx, td.oid, updated);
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
                // PL/pgSQL hands each BEFORE UPDATE trigger a NEW without generated values
                // (`plpgsql_exec_trigger`); an INSERT carries over what the previous one assigned.
                if event == TriggerEvent::Update {
                    clear_generated(td, &mut row);
                }
            }
            Some(_) => {}
        }
    }
    if event != TriggerEvent::Delete {
        // A value a trigger assigned to a generated column does not survive.
        clear_generated(td, &mut row);
    }
    Ok(Some((row, true)))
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

/// [`before_statement`] unless this query has already fired them: a CTE, the main plan and referential
/// actions writing the same table fire them once (PG `before_stmt_triggers_fired`).
pub(crate) fn before_statement_once(cx: &mut ExecContext, relation: Oid, event: TriggerEvent, updated: &[i16]) -> Result<()> {
    if cx.stmt.statement_triggers.fired_before.contains(&(relation, event)) {
        return Ok(());
    }
    cx.stmt.statement_triggers.fired_before.push((relation, event));
    before_statement(cx, relation, event, updated)
}

/// Whether `queued` is an AFTER STATEMENT call for this table and event.
pub(crate) fn is_after_statement(queued: &AfterEvent, relation: Oid, event: TriggerEvent) -> bool {
    matches!(queued, AfterEvent::Trigger { table, event: e, old: None, new: None, .. }
        if (*table, *e) == (relation, event))
}

/// Queue the AFTER STATEMENT triggers of one event behind the row events queued so far. A later part
/// of the statement that writes the same table with the same event replaces the earlier calls, also
/// with a different set of triggers or none (PG `cancel_prior_stmt_triggers`).
pub(crate) fn queue_after_statement(cx: &mut ExecContext, relation: Oid, event: TriggerEvent, updated: &[i16]) -> Result<()> {
    cx.stmt.after.retain(|queued| !is_after_statement(queued, relation, event));
    cx.stmt.statement_triggers.requeued_after.push((relation, event));
    let triggers = select(cx, relation, TriggerTiming::After, false, event, updated);
    for trigger in triggers {
        let width = table_desc(cx, relation)?.ncols();
        if condition_holds(cx, &trigger, width, None, None)? {
            let role = cx.se.env.current_user();
            cx.stmt.after.push(AfterEvent::Trigger { trigger: trigger.oid, table: relation, event, old: None, new: None, role });
        }
    }
    Ok(())
}

/// Queue the AFTER ROW user triggers of one row change. The caller orders them with internal events.
pub(crate) fn queue_after_row(
    cx: &mut ExecContext,
    td: &TableDesc,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
    updated: &[i16],
) -> Result<()> {
    let event = match (old, new) {
        (None, _) => TriggerEvent::Insert,
        (_, None) => TriggerEvent::Delete,
        _ => TriggerEvent::Update,
    };
    for trigger in select(cx, td.oid, TriggerTiming::After, true, event, updated) {
        if condition_holds(cx, &trigger, td.ncols(), old, new)? {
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
