//! Which triggers a row change or statement fires, and when. PG: `commands/trigger.c`
//! (`ExecBR*Triggers`, `ExecBS*Triggers`, `AfterTriggerSaveEvent`, `TriggerEnabled`).
//! BEFORE triggers run at once; AFTER triggers join the statement's queue in [`crate::after`].
use std::sync::Arc;
use pgarbor_common::time::Instant;

use pgarbor_catalog::model::{GeneratedKind, ObjClass, Trigger, TriggerEvent, TriggerTiming};
use pgarbor_common::{Oid, PgError, Result, RowHeader, SqlState};
use pgarbor_sql::binder::context::{BindContext, BindSession, Binder};
use pgarbor_sql::binder::ddl_trigger::{bind_trigger_condition, TRIGGER_SYS_COLS};
use pgarbor_sql::ir::TransitionTable;
use pgarbor_sql::source::SourceMap;
use pgarbor_types::Datum;

use crate::after::AfterEvent;
use crate::context::ExecContext;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{table_desc, TableDesc};
use crate::trigger_stats::{Fired, FiredFor};

/// Accumulates transition-table rows while open and freezes to an immutable `Arc<[Vec<Datum>]>` on first read.
#[derive(Clone, Debug)]
enum ChangeRows {
    Open(Vec<Vec<Datum>>),
    Frozen(Arc<[Vec<Datum>]>),
}

impl Default for ChangeRows {
    fn default() -> Self {
        Self::Open(Vec::new())
    }
}

impl ChangeRows {
    fn push(&mut self, row: Vec<Datum>) {
        match self {
            Self::Open(rows) => rows.push(row),
            Self::Frozen(rows) => {
                let mut next = rows.to_vec();
                next.push(row);
                *self = Self::Open(next);
            }
        }
    }

    fn freeze(&mut self) -> Arc<[Vec<Datum>]> {
        match self {
            Self::Open(rows) => {
                let frozen: Arc<[Vec<Datum>]> = Arc::from(std::mem::take(rows));
                *self = Self::Frozen(Arc::clone(&frozen));
                frozen
            }
            Self::Frozen(rows) => Arc::clone(rows),
        }
    }
}

/// What one query did to one table with one kind of statement (PG `AfterTriggersTableData`): the rows
/// its triggers' transition tables show, and whether its BEFORE STATEMENT triggers have run. Parts of
/// the query that write the same table share an entry until a trigger has read its rows.
#[derive(Clone, Debug)]
pub(crate) struct TableChange {
    table: Oid,
    event: TriggerEvent,
    before_fired: bool,
    /// A trigger has read the rows, so later changes go to a new entry.
    closed: bool,
    old: ChangeRows,
    new: ChangeRows,
}

/// The open entry of `StmtState::changes` for `table` and `event`, made on first use.
fn change_entry(cx: &mut ExecContext, table: Oid, event: TriggerEvent) -> usize {
    let changes = &mut cx.stmt.changes;
    changes.iter().position(|c| !c.closed && c.table == table && c.event == event).unwrap_or_else(|| {
        changes.push(TableChange {
            table,
            event,
            before_fired: false,
            closed: false,
            old: ChangeRows::default(),
            new: ChangeRows::default(),
        });
        changes.len() - 1
    })
}

/// Record one stored row change for the transition tables of the triggers of `td`, the table the
/// statement names. The images have its layout whichever partition or child table holds the row.
pub(crate) fn record_change(
    cx: &mut ExecContext,
    td: &TableDesc,
    event: TriggerEvent,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
) {
    let (mut keep_old, mut keep_new) = (false, false);
    for t in cx.se.env.snapshot().triggers_of(td.oid).filter(|t| t.events.contains(&event)) {
        keep_old |= t.old_table.is_some();
        keep_new |= t.new_table.is_some();
    }
    if !keep_old && !keep_new {
        return;
    }
    let image = |row: &[Datum]| -> Vec<Datum> {
        // Virtual generated columns are not computed for transition tables: they read as NULL.
        let stored = |c: &crate::tabledesc::ColDesc| c.generated != Some(GeneratedKind::Virtual);
        td.cols.iter().zip(row).map(|(c, v)| if stored(c) { v.clone() } else { Datum::Null }).collect()
    };
    let at = change_entry(cx, td.oid, event);
    let change = &mut cx.stmt.changes[at];
    if let Some(row) = old.filter(|_| keep_old) {
        change.old.push(image(row));
    }
    if let Some(row) = new.filter(|_| keep_new) {
        change.new.push(image(row));
    }
}

/// The transition tables a firing trigger function can read, by name.
#[derive(Clone, Debug, Default)]
pub(crate) struct TransitionTables(Vec<(String, TransitionTable)>);

impl TransitionTables {
    pub(crate) fn get(&self, name: &str) -> Option<TransitionTable> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, t)| t.clone())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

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

/// Evaluate the WHEN condition over the OLD row followed by the NEW row, and each row's system columns.
fn condition_holds(
    cx: &mut ExecContext,
    trigger: &Trigger,
    width: usize,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
    headers: [Option<RowHeader>; 2],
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
    let mut input = Vec::with_capacity(width * 2 + TRIGGER_SYS_COLS.len() * 2);
    for image in [old, new] {
        match image {
            Some(row) => input.extend_from_slice(row),
            None => input.resize(input.len() + width, Datum::Null),
        }
    }
    for header in headers {
        match header {
            Some(h) => crate::rowver::push_sys_cols_from_header(&*cx.txn, &mut input, trigger.relation, &h, &TRIGGER_SYS_COLS)?,
            None => {
                for attr in TRIGGER_SYS_COLS {
                    input.push(if attr == crate::rowver::TABLEOID { Datum::Oid(trigger.relation) } else { Datum::Null });
                }
            }
        }
    }
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    crate::eval::eval_qual(&mut ex, &condition, &input)
}

/// `suppress_redundant_updates_trigger` (oid 1291), the builtin C trigger that skips an UPDATE
/// which changes nothing. PG: `commands/trigger.c`.
pub(crate) const SUPPRESS_REDUNDANT_UPDATES_TRIGGER: Oid = 1291;

/// Row event and changed-column data delivered to a trigger invocation.
struct TriggerCall<'a> {
    event: TriggerEvent,
    old: Option<&'a [Datum]>,
    new: Option<&'a [Datum]>,
    updated: &'a [i16],
}

/// Queued AFTER trigger invocation passed from [`crate::after`].
pub(crate) struct AfterTriggerCall<'a> {
    pub(crate) trigger: Oid,
    pub(crate) table: Oid,
    pub(crate) event: TriggerEvent,
    pub(crate) old: Option<&'a [Datum]>,
    pub(crate) new: Option<&'a [Datum]>,
    pub(crate) updated: &'a [i16],
    pub(crate) tables: Option<usize>,
}

/// Fire one trigger and count the call.
fn run_trigger(
    cx: &mut ExecContext,
    trigger: &Trigger,
    td: &TableDesc,
    call: TriggerCall<'_>,
    tables: TransitionTables,
) -> Result<Option<Vec<Datum>>> {
    let Some(mut stats) = cx.stmt.trigger_stats.take() else {
        return call_function(cx, trigger, td, call, tables);
    };
    let started = Instant::now();
    let done = call_function(cx, trigger, td, call, tables);
    let fired_for = match trigger.timing {
        TriggerTiming::After => FiredFor::After,
        TriggerTiming::Before | TriggerTiming::InsteadOf if trigger.row => FiredFor::Row,
        TriggerTiming::Before | TriggerTiming::InsteadOf => FiredFor::Statement,
    };
    stats.count(td.oid, Fired::Trigger(trigger.oid), fired_for, started.elapsed());
    cx.stmt.trigger_stats = Some(stats);
    done
}

/// Builtin C trigger functions run natively; every other trigger is plpgsql.
fn call_function(
    cx: &mut ExecContext,
    trigger: &Trigger,
    td: &TableDesc,
    call: TriggerCall<'_>,
    tables: TransitionTables,
) -> Result<Option<Vec<Datum>>> {
    let TriggerCall { event, old, new, updated } = call;
    if trigger.function == SUPPRESS_REDUNDANT_UPDATES_TRIGGER {
        return suppress_redundant_updates(trigger, td, event, old, new);
    }
    if let Some(config) = crate::tsvector_trigger::ConfigSource::of(trigger.function) {
        return crate::tsvector_trigger::run(cx, config, trigger, td, event, new, updated);
    }
    if let Some(function) = cx.se.env.snapshot().function(trigger.function).filter(|f| f.probin.is_some()).cloned() {
        return crate::native::call_trigger(cx, &function, trigger, td, event, old, new);
    }
    let contrib = cx.se.env.snapshot().function(trigger.function).filter(|f| crate::contrib_triggers::is_contrib(f)).cloned();
    if let Some(function) = contrib {
        return crate::stat_counts::call(cx, trigger.function, true, |cx| {
            crate::contrib_triggers::call(cx, &function, crate::contrib_triggers::Event { trigger, table: td, event, old, new }, updated)
        });
    }
    crate::stat_counts::call(cx, trigger.function, true, |cx| {
        crate::plpgsql::call_trigger(cx, trigger, td, event, old, new, tables)
    })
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
    old_rowid: Option<u64>,
) -> Result<Option<Vec<Datum>>> {
    let Some((mut row, ran)) = run_before_row(cx, td, event, old, row, updated, old_rowid)? else { return Ok(None) };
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
    old_rowid: Option<u64>,
) -> Result<Option<Vec<Datum>>> {
    let Some((mut row, _)) = run_before_row(cx, td, event, old, row, updated, old_rowid)? else { return Ok(None) };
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
    old_rowid: Option<u64>,
) -> Result<Option<(Vec<Datum>, bool)>> {
    let triggers = select(cx, td.oid, TriggerTiming::Before, true, event, updated);
    if triggers.is_empty() {
        return Ok(Some((row, false)));
    }
    let old_header = match (old_rowid, triggers.iter().any(|t| t.when.is_some())) {
        (Some(rid), true) => cx
            .txn
            .get(&crate::rowstore::row_key(td.oid, rid))?
            .map(|v| RowHeader::split(rid, &v).map(|(h, _)| h))
            .transpose()?,
        _ => None,
    };
    let updated = &expanded_update_columns(cx, td.oid, updated);
    if event != TriggerEvent::Delete {
        clear_generated(td, &mut row);
    }
    for trigger in &triggers {
        let new = (event != TriggerEvent::Delete).then_some(row.as_slice());
        if !condition_holds(cx, trigger, td.ncols(), old, new, [old_header, None])? {
            continue;
        }
        let call = TriggerCall { event, old, new, updated };
        match run_trigger(cx, trigger, td, call, TransitionTables::default())? {
            None => return Ok(None),
            Some(values) if event != TriggerEvent::Delete => {
                let mut changed = false;
                let live_slots =
                    row.iter_mut().zip(&td.cols).filter_map(|(slot, col)| (!col.dropped).then_some(slot));
                for (slot, value) in live_slots.zip(values) {
                    changed |= *slot != value;
                    *slot = value;
                }
                if changed && event == TriggerEvent::Insert && trigger.parent != Oid::default() {
                    check_stays_in_partition(cx, td, trigger, &row)?;
                }
                // PL/pgSQL hands each BEFORE UPDATE trigger a NEW without generated values
                // (`plpgsql_exec_trigger`); an INSERT carries over what the previous one assigned.
                // What a trigger assigned to a virtual column is dropped at once
                // (`check_modified_virtual_generated`).
                if event == TriggerEvent::Update {
                    clear_generated(td, &mut row);
                } else {
                    for (slot, col) in row.iter_mut().zip(&td.cols) {
                        if col.generated == Some(GeneratedKind::Virtual) {
                            *slot = Datum::Null;
                        }
                    }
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

/// A trigger cloned from a partitioned table may not move the row out of the partition it was routed to
/// (PG `ExecBRInsertTriggers`). Its own triggers only meet the partition constraint afterwards.
fn check_stays_in_partition(cx: &mut ExecContext, td: &TableDesc, trigger: &Trigger, row: &[Datum]) -> Result<()> {
    let mut rt = Runtime::default();
    if crate::partition::check_partition_constraint(&mut Executor::new(&mut rt, cx), td, row)? {
        return Ok(());
    }
    let mut e = PgError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        "moving row to another partition during a BEFORE FOR EACH ROW trigger is not supported",
    );
    e.detail = Some(format!(
        "Before executing trigger \"{}\", the row was to be in partition \"{}.{}\".",
        trigger.name, td.schema, td.name
    ));
    Err(e)
}

/// Fire the INSTEAD OF triggers of a view for one row (`old` None = INSERT, `new` None = DELETE), each
/// receiving the row the previous one returned. The result is the row RETURNING reports, the old one for
/// a DELETE; `None`: a trigger returned NULL, so the row does not count.
pub(crate) fn instead_of_row(
    cx: &mut ExecContext,
    td: &TableDesc,
    old: Option<&[Datum]>,
    mut new: Option<Vec<Datum>>,
) -> Result<Option<Vec<Datum>>> {
    let event = match (old, &new) {
        (None, _) => TriggerEvent::Insert,
        (_, None) => TriggerEvent::Delete,
        _ => TriggerEvent::Update,
    };
    for trigger in &select(cx, td.oid, TriggerTiming::InsteadOf, true, event, &[]) {
        let call = TriggerCall { event, old, new: new.as_deref(), updated: &[] };
        let returned = run_trigger(cx, trigger, td, call, TransitionTables::default())?;
        let Some(values) = returned else { return Ok(None) };
        if let Some(row) = &mut new {
            for (slot, value) in row.iter_mut().zip(values) {
                *slot = value;
            }
        }
    }
    Ok(new.or_else(|| old.map(<[Datum]>::to_vec)))
}

/// Fire the BEFORE STATEMENT triggers of one event.
pub(crate) fn before_statement(cx: &mut ExecContext, relation: Oid, event: TriggerEvent, updated: &[i16]) -> Result<()> {
    let triggers = select(cx, relation, TriggerTiming::Before, false, event, updated);
    if triggers.is_empty() {
        return Ok(());
    }
    let td = table_desc(cx, relation)?;
    for trigger in &triggers {
        if !condition_holds(cx, trigger, td.ncols(), None, None, [None, None])? {
            continue;
        }
        let call = TriggerCall { event, old: None, new: None, updated: &[] };
        if run_trigger(cx, trigger, &td, call, TransitionTables::default())?.is_some() {
            return Err(PgError::new(SqlState(*b"39P01"), "BEFORE STATEMENT trigger cannot return a value"));
        }
    }
    Ok(())
}

/// [`before_statement`] unless this query has already fired them: a CTE, the main plan and referential
/// actions writing the same table fire them once (PG `before_stmt_triggers_fired`).
pub(crate) fn before_statement_once(cx: &mut ExecContext, relation: Oid, event: TriggerEvent, updated: &[i16]) -> Result<()> {
    let at = change_entry(cx, relation, event);
    if std::mem::replace(&mut cx.stmt.changes[at].before_fired, true) {
        return Ok(());
    }
    before_statement(cx, relation, event, updated)
}

/// Whether `queued` is an AFTER STATEMENT call for this table and event.
pub(crate) fn is_after_statement(queued: &AfterEvent, relation: Oid, event: TriggerEvent, entry: usize) -> bool {
    matches!(queued, AfterEvent::Trigger { table, event: e, old: None, new: None, tables, .. }
        if (*table, *e, *tables) == (relation, event, Some(entry)))
}

/// Queue the AFTER STATEMENT triggers of one event behind the row events queued so far. A later part
/// of the statement that writes the same table with the same event replaces the earlier calls, also
/// with a different set of triggers or none (PG `cancel_prior_stmt_triggers`).
pub(crate) fn queue_after_statement(cx: &mut ExecContext, relation: Oid, event: TriggerEvent, updated: &[i16]) -> Result<()> {
    // Only calls made for the same transition tables are replaced: once a trigger has read them, a later
    // part collects its rows afresh and has calls of its own.
    let entry = change_entry(cx, relation, event);
    cx.stmt.after.retain(|queued| !is_after_statement(queued, relation, event, entry));
    cx.stmt.requeued_after.push((relation, event, entry));
    let triggers = select(cx, relation, TriggerTiming::After, false, event, updated);
    for trigger in triggers {
        let width = table_desc(cx, relation)?.ncols();
        if condition_holds(cx, &trigger, width, None, None, [None, None])? {
            let tables = Some(entry);
            let role = cx.se.env.current_user();
            cx.stmt.after.push(AfterEvent::Trigger {
                trigger: trigger.oid,
                table: relation,
                event,
                old: None,
                new: None,
                tables,
                updated: Vec::new(),
                role,
                slots: [None; 2],
            });
        }
    }
    Ok(())
}

fn has_transition_tables(trigger: &Trigger) -> bool {
    trigger.old_table.is_some() || trigger.new_table.is_some()
}

/// Queue the AFTER ROW user triggers of one row change. The caller orders them with internal events.
pub(crate) fn queue_after_row(
    cx: &mut ExecContext,
    td: &TableDesc,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
    updated: &[i16],
    slots: [Option<u64>; 2],
    headers: [Option<RowHeader>; 2],
) -> Result<()> {
    let event = match (old, new) {
        (None, _) => TriggerEvent::Insert,
        (_, None) => TriggerEvent::Delete,
        _ => TriggerEvent::Update,
    };
    for trigger in select(cx, td.oid, TriggerTiming::After, true, event, updated) {
        if condition_holds(cx, &trigger, td.ncols(), old, new, headers)? {
            let tables = has_transition_tables(&trigger).then(|| change_entry(cx, td.oid, event));
            cx.stmt.after.push(AfterEvent::Trigger {
                trigger: trigger.oid,
                table: td.oid,
                event,
                tables,
                old: old.map(<[Datum]>::to_vec),
                new: new.map(<[Datum]>::to_vec),
                updated: updated.to_vec(),
                role: cx.se.env.current_user(),
                slots,
            });
        }
    }
    Ok(())
}

/// Run one queued AFTER trigger. Its return value is ignored.
pub(crate) fn fire_after(cx: &mut ExecContext, call: AfterTriggerCall<'_>) -> Result<()> {
    let AfterTriggerCall { trigger, table, event, old, new, updated, tables } = call;
    let found = cx.se.env.snapshot().triggers_of(table).find(|t| t.oid == trigger).cloned();
    let Some(trigger) = found else { return Ok(()) };
    let td = table_desc(cx, table)?;
    let mut readable = TransitionTables::default();
    if let Some(change) = tables.and_then(|i| cx.stmt.changes.get_mut(i)).filter(|_| has_transition_tables(&trigger)) {
        change.closed = true;
        for (name, rows) in [(&trigger.old_table, &mut change.old), (&trigger.new_table, &mut change.new)] {
            if let Some(name) = name {
                readable.0.push((name.clone(), TransitionTable { relation: table, rows: rows.freeze() }));
            }
        }
    }
    run_trigger(cx, &trigger, &td, TriggerCall { event, old, new, updated }, readable)?;
    Ok(())
}

#[cfg(test)]
#[path = "triggers_when_tests.rs"]
mod when_tests;
