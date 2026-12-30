//! Row events that fire AFTER the statement that caused them: foreign-key checks and actions and the
//! rechecks of deferrable unique constraints (amendment pgarbor-exec-deferred-constraints).
//! PG: `commands/trigger.c` (`AfterTriggerSaveEvent`, `AfterTriggerEndQuery`,
//! `AfterTriggerFireDeferred`, `AfterTriggerSetState`, `AfterTriggerPendingOnRel`).
//!
//! ## Two queues
//! * `StmtState::after`: events of the query that is running. [`finish_query`] empties it when the
//!   query has written everything: events that are due fire in the order they were queued (events they
//!   cause join the same queue), events of a constraint that is deferred right now move to the
//!   transaction's queue. A nested statement (`spi`) has its own queue.
//! * [`DeferredState`]: the transaction's queue plus the modes set by `SET CONSTRAINTS`. The session
//!   owns it between statements, `StmtState::deferred` holds it while one runs. [`fire_deferred`] runs
//!   at COMMIT (everything) and at `SET CONSTRAINTS ... IMMEDIATE` (what became due).
//!
//! ## Savepoints
//! A savepoint level records the queue length, the modes and the firing counter. Rolling back to it
//! drops newer events, restores the modes, and makes events that fired since then pending again, so an
//! event stays in the queue, marked, until no level can bring it back.
use std::collections::{HashMap, VecDeque};
use pgarbor_common::time::Instant;

use pgarbor_catalog::model::{Constraint, FkAction, TriggerEvent};
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::ConstraintsSet;
use pgarbor_sql::names::QualName;
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::TableDesc;
use crate::trigger_stats::{Fired, FiredFor};
use crate::{fk, index_maint};

/// One postponed row event.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub enum AfterEvent {
    /// Row `rowid` of the referencing table was stored with a new key: if the row still exists when
    /// the event fires, a referenced row must exist for the key it has then (`RI_FKey_check`). `update`: an UPDATE
    /// stored it.
    FkCheck { fk: Oid, table: Oid, rowid: u64, update: bool },
    /// The referenced key `old_key` was deleted (`new_key` None) or changed: run the referential
    /// action of `fk`.
    FkAction { fk: Oid, table: Oid, old_key: Vec<Datum>, new_key: Option<Vec<Datum>> },
    /// Row `rowid` was stored in unique index `index` of deferrable `constraint` although another row
    /// may have the same key (`unique_key_recheck`).
    UniqueRecheck { constraint: Oid, index: Oid, table: Oid, rowid: u64 },
    /// An AFTER trigger with the row images of the change that queued it. `tables`: the entry of
    /// `StmtState::changes` that holds its transition tables, if it has any.
    Trigger {
        trigger: Oid,
        table: Oid,
        event: TriggerEvent,
        old: Option<Vec<Datum>>,
        new: Option<Vec<Datum>>,
        tables: Option<usize>,
        /// The columns the UPDATE assigned (PG `ats_modifiedcols`).
        updated: Vec<i16>,
        /// Current when the event was queued; the trigger runs as it.
        role: Oid,
        /// The slots of the old and new row versions (PG `ate_ctid1`, `ate_ctid2`), whose pages stay
        /// pinned while the trigger runs.
        slots: [Option<u64>; 2],
    },
}

impl AfterEvent {
    /// The constraint the event enforces; 0 for a trigger, whose constraint is found by `is_deferred`.
    fn constraint(&self) -> Oid {
        match self {
            AfterEvent::Trigger { .. } => 0,
            AfterEvent::FkCheck { fk, .. } | AfterEvent::FkAction { fk, .. } => *fk,
            AfterEvent::UniqueRecheck { constraint, .. } => *constraint,
        }
    }

    /// The trigger of PostgreSQL behind the event.
    fn trigger(&self) -> Fired {
        match self {
            AfterEvent::Trigger { trigger, .. } => Fired::Trigger(*trigger),
            AfterEvent::FkCheck { fk, update, .. } => Fired::FkCheck { fk: *fk, update: *update },
            AfterEvent::FkAction { fk, new_key, .. } => Fired::FkAction { fk: *fk, update: new_key.is_some() },
            AfterEvent::UniqueRecheck { constraint, .. } => Fired::Unique(*constraint),
        }
    }

    /// The table whose modification caused the event.
    fn table(&self) -> Oid {
        match self {
            AfterEvent::FkCheck { table, .. }
            | AfterEvent::FkAction { table, .. }
            | AfterEvent::UniqueRecheck { table, .. }
            | AfterEvent::Trigger { table, .. } => *table,
        }
    }
}

/// Modes set by `SET CONSTRAINTS` in this transaction (`true` = DEFERRED).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Modes {
    all: Option<bool>,
    named: HashMap<Oid, bool>,
}

impl Modes {
    /// PG `afterTriggerCheckState`: a mode set by name wins over `ALL`, which wins over the declaration.
    fn is_deferred(&self, c: &Constraint) -> bool {
        c.deferrable && self.named.get(&c.oid).copied().or(self.all).unwrap_or(c.initially_deferred)
    }
}

#[derive(Clone, Debug)]
struct Queued {
    event: AfterEvent,
    /// The firing pass that ran the event.
    fired: Option<u64>,
}

#[derive(Clone, Debug)]
struct Level {
    /// The savepoint's name, `None` for a level opened with [`DeferredState::begin_level`].
    name: Option<String>,
    modes: Modes,
    len: usize,
    pass: u64,
}

/// The transaction's deferred events and constraint modes (module docs).
// CONTRACT
#[derive(Debug, Default)]
pub struct DeferredState {
    modes: Modes,
    events: Vec<Queued>,
    /// How many of `events` have fired.
    fired: usize,
    /// Number of the last firing pass.
    pass: u64,
    levels: Vec<Level>,
}

impl DeferredState {
    /// Some event still has to fire before the transaction can commit.
    pub fn has_pending(&self) -> bool {
        self.fired < self.events.len()
    }

    /// An unfired event was caused by a change to `table`.
    pub fn pending_on(&self, table: Oid) -> bool {
        self.events.iter().any(|q| q.fired.is_none() && q.event.table() == table)
    }

    /// The transaction ended while a statement goes on (procedure `COMMIT` / `ROLLBACK`): events
    /// and modes are gone; open levels stay, now empty.
    pub fn end_transaction(&mut self) {
        self.modes = Modes::default();
        self.events.clear();
        self.fired = 0;
        for level in &mut self.levels {
            level.modes = Modes::default();
            level.len = 0;
        }
    }

    /// `SAVEPOINT name`.
    pub fn savepoint(&mut self, name: &str) {
        self.push_level(Some(name.to_string()));
    }

    /// `RELEASE SAVEPOINT name`. The transaction layer has already checked that the savepoint exists.
    pub fn release_savepoint(&mut self, name: &str) {
        if let Some(i) = self.find_savepoint(name) {
            self.release_level(i);
        }
    }

    /// `ROLLBACK TO SAVEPOINT name`, which stays open.
    pub fn rollback_to_savepoint(&mut self, name: &str) {
        if let Some(i) = self.find_savepoint(name) {
            self.restore(i);
            self.levels.truncate(i + 1);
        }
    }

    /// Open an unnamed level (the subtransaction of a PL/pgSQL exception block, a statement that may
    /// be retried); the result identifies it for [`Self::release_level`] / [`Self::rollback_level`].
    pub fn begin_level(&mut self) -> usize {
        self.push_level(None);
        self.levels.len() - 1
    }

    /// Close `level` and everything inside it, keeping its events and modes.
    pub fn release_level(&mut self, level: usize) {
        self.levels.truncate(level);
        self.forget_fired();
    }

    /// Close `level` and everything inside it, undoing what happened to events and modes since.
    pub fn rollback_level(&mut self, level: usize) {
        self.restore(level);
        self.release_level(level);
    }

    fn push_level(&mut self, name: Option<String>) {
        self.levels.push(Level { name, modes: self.modes.clone(), len: self.events.len(), pass: self.pass });
    }

    fn find_savepoint(&self, name: &str) -> Option<usize> {
        self.levels.iter().rposition(|l| l.name.as_deref() == Some(name))
    }

    fn restore(&mut self, level: usize) {
        let Some(l) = self.levels.get(level) else { return };
        self.modes = l.modes.clone();
        self.events.truncate(l.len);
        let pass = l.pass;
        for q in self.events.iter_mut().filter(|q| q.fired.is_some_and(|p| p > pass)) {
            q.fired = None;
        }
        self.fired = self.events.iter().filter(|q| q.fired.is_some()).count();
    }

    /// Drop events that fired once no level can make them pending again.
    fn forget_fired(&mut self) {
        if self.levels.is_empty() && self.fired > 0 {
            self.events.retain(|q| q.fired.is_none());
            self.fired = 0;
        }
    }

    fn defer(&mut self, event: AfterEvent) {
        self.events.push(Queued { event, fired: None });
    }

    /// PG `AfterTriggerSetState` without the firing: `constraints` None = ALL.
    fn set_modes(&mut self, constraints: Option<&[Oid]>, deferred: bool) {
        match constraints {
            None => self.modes = Modes { all: Some(deferred), named: HashMap::new() },
            Some(oids) => self.modes.named.extend(oids.iter().map(|o| (*o, deferred))),
        }
    }

    /// Mark the events selected by `due` as fired in a new pass and return them.
    fn take_due(&mut self, due: impl Fn(&AfterEvent) -> bool) -> Vec<AfterEvent> {
        let pass = self.pass + 1;
        let mut out = Vec::new();
        if !self.has_pending() {
            return out;
        }
        for q in &mut self.events {
            if q.fired.is_none() && due(&q.event) {
                q.fired = Some(pass);
                out.push(q.event.clone());
            }
        }
        if !out.is_empty() {
            self.pass = pass;
            self.fired += out.len();
        }
        out
    }
}

/// Queue the events of one stored row change (`old` None = INSERT, `new` None = DELETE), in the order
/// PostgreSQL fires the triggers behind them (by name: `PK_ConstraintTrigger_*`,
/// `RI_ConstraintTrigger_a_*`, `RI_ConstraintTrigger_c_*`, `Unique_ConstraintTrigger_*`).
/// `rechecks`: indexes that took the row although its key may be a duplicate.
pub fn queue_row_events(
    ex: &mut Executor,
    td: &TableDesc,
    rowid: u64,
    old: Option<&[Datum]>,
    new: Option<&[Datum]>,
    rechecks: &[Oid],
    updated: &[i16],
) -> Result<()> {
    let start = ex.cx.stmt.after.len();
    queue_rechecks(ex, td, rowid, rechecks);
    let slots = ex.rt.versions.changed_slots(td.oid, old.is_some(), new.is_some());
    let headers = ex.rt.versions.changed_headers(td.oid, old.is_some(), new.is_some());
    crate::triggers::queue_after_row(ex.cx, td, old, new, updated, slots, headers)?;
    fk::queue_events(ex, td, rowid, old, new)?;
    let snap = ex.cx.se.env.snapshot();
    // Only sort this row's events, leaving earlier rows and statements ordered.
    ex.cx.stmt.after[start..].sort_by_cached_key(|event| event.trigger().name(snap));
    Ok(())
}

fn queue_rechecks(ex: &mut Executor, td: &TableDesc, rowid: u64, rechecks: &[Oid]) {
    if rechecks.is_empty() {
        return;
    }
    for idx in td.indexes.iter().filter(|i| rechecks.contains(&i.oid)) {
        if let Some((constraint, _)) = &idx.constraint {
            ex.cx.stmt.after.push(AfterEvent::UniqueRecheck {
                constraint: *constraint,
                index: idx.oid,
                table: td.oid,
                rowid,
            });
        }
    }
}

/// Is `event` deferred under `modes`? Only checks can be: a referential action that changes rows, and
/// RESTRICT, always run with their statement.
fn is_deferred(snap: &CatalogSnapshot, modes: &Modes, event: &AfterEvent) -> bool {
    let constraint = match event {
        AfterEvent::Trigger { trigger, table, .. } => {
            snap.triggers_of(*table).find(|t| t.oid == *trigger).map_or(0, |t| t.constraint)
        }
        _ => event.constraint(),
    };
    let Some(c) = snap.constraint(constraint) else { return false };
    if let (AfterEvent::FkAction { new_key, .. }, Some(f)) = (event, &c.fk) {
        let action = if new_key.is_some() { f.on_update } else { f.on_delete };
        if action != FkAction::NoAction {
            return false;
        }
    }
    modes.is_deferred(c)
}

fn fire(ex: &mut Executor, event: AfterEvent) -> Result<()> {
    if !matches!(event, AfterEvent::Trigger { .. }) && ex.cx.se.env.snapshot().constraint(event.constraint()).is_none() {
        // Dropped since (with the other table of a foreign key): there is nothing left to enforce.
        return Ok(());
    }
    if matches!(event, AfterEvent::Trigger { .. }) {
        return fire_uncounted(ex, event);
    }
    // The BEFORE triggers an action fires are those of a query of its own. The events it queues are this one's.
    let Some(mut stats) = ex.cx.stmt.trigger_stats.take() else { return fire_uncounted(ex, event) };
    let (table, trigger, started) = (event.table(), event.trigger(), Instant::now());
    let done = fire_uncounted(ex, event);
    stats.count(table, trigger, FiredFor::After, started.elapsed());
    ex.cx.stmt.trigger_stats = Some(stats);
    done
}

/// Fire `event`; only an AFTER trigger counts its own call.
fn fire_uncounted(ex: &mut Executor, event: AfterEvent) -> Result<()> {
    match event {
        AfterEvent::Trigger { trigger, table, event, old, new, tables, updated, role, slots } => {
            let pins = ex.cx.txn.pin_pages(table, slots);
            let run = |cx: &mut ExecContext| {
                let call = crate::triggers::AfterTriggerCall {
                    trigger,
                    table,
                    event,
                    old: old.as_deref(),
                    new: new.as_deref(),
                    updated: &updated,
                    tables,
                };
                crate::triggers::fire_after(cx, call)
            };
            // PG `AfterTriggerExecute` switches roles only when the current one differs.
            let done = if ex.cx.se.env.current_user() == role {
                run(ex.cx)
            } else {
                crate::plfunc::as_user(ex.cx, role, run)
            };
            ex.cx.txn.unpin_pages(pins);
            done
        }
        AfterEvent::FkCheck { fk, table, rowid, .. } => fk::fire_check(ex, table, fk, rowid),
        AfterEvent::FkAction { fk, table, old_key, new_key } => fk::fire_action(ex, table, fk, &old_key, new_key.as_deref()),
        AfterEvent::UniqueRecheck { index, table, rowid, .. } => index_maint::fire_unique_recheck(ex, table, index, rowid),
    }
}

/// End of a query (module docs): fire what is due and hand the rest to the transaction.
pub fn finish_query(cx: &mut ExecContext) -> Result<()> {
    if cx.stmt.after.is_empty() {
        return Ok(());
    }
    // The events read the latest rows, not the snapshot the query ran on.
    let view = cx.stmt.view.take();
    let done = drain_query(cx);
    cx.stmt.view = view;
    done
}

fn drain_query(cx: &mut ExecContext) -> Result<()> {
    let mut rt = Runtime::default();
    let mut ticks = 0;
    while !cx.stmt.after.is_empty() {
        let batch = std::mem::take(&mut cx.stmt.after);
        let mut due = VecDeque::with_capacity(batch.len());
        for event in batch {
            if is_deferred(cx.se.env.snapshot(), &cx.stmt.deferred.modes, &event) {
                // PG `afterTriggerMarkEvents`: what is deferred would run with the rights of whoever commits.
                if cx.stmt.security_restricted {
                    return Err(PgError::new(
                        SqlState::INSUFFICIENT_PRIVILEGE,
                        "cannot fire deferred trigger within security-restricted operation",
                    ));
                }
                cx.stmt.deferred.defer(event);
            } else {
                due.push_back(event);
            }
        }
        // What the query itself queued is all in `due`.
        cx.stmt.requeued_after.clear();
        while let Some(event) = due.pop_front() {
            let mut ex = Executor::new(&mut rt, &mut *cx);
            ex.tick(&mut ticks)?;
            fire(&mut ex, event)?;
            // A referential action writing the same table again cancels the calls not yet fired.
            for (table, kind, entry) in std::mem::take(&mut cx.stmt.requeued_after) {
                due.retain(|queued| !crate::triggers::is_after_statement(queued, table, kind, entry));
            }
        }
    }
    Ok(())
}

/// Fire the transaction's deferred events: all of them (COMMIT), or those whose constraint is no
/// longer deferred (`SET CONSTRAINTS ... IMMEDIATE`). After an error they are all pending again.
pub fn fire_deferred(cx: &mut ExecContext, all: bool) -> Result<()> {
    let level = cx.stmt.deferred.begin_level();
    let done = fire_rounds(cx, all);
    match done {
        Ok(()) => cx.stmt.deferred.release_level(level),
        Err(_) => cx.stmt.deferred.rollback_level(level),
    }
    done
}

fn fire_rounds(cx: &mut ExecContext, all: bool) -> Result<()> {
    let mut rt = Runtime::default();
    let mut ticks = 0;
    loop {
        let snap = cx.se.env.snapshot().clone();
        let modes = cx.stmt.deferred.modes.clone();
        let due = cx.stmt.deferred.take_due(|e| all || !is_deferred(&snap, &modes, e));
        if due.is_empty() {
            return Ok(());
        }
        for event in due {
            let mut ex = Executor::new(&mut rt, &mut *cx);
            ex.tick(&mut ticks)?;
            fire(&mut ex, event)?;
        }
        finish_query(cx)?;
    }
}

/// `SET CONSTRAINTS { ALL | name, ... } { DEFERRED | IMMEDIATE }` (PG `AfterTriggerSetState`).
pub fn set_constraints(cx: &mut ExecContext, set: &ConstraintsSet) -> Result<()> {
    let oids = match &set.names {
        None => None,
        Some(names) => {
            let mut oids = Vec::new();
            for name in names {
                find_constraints(cx, name, set.deferred, &mut oids)?;
            }
            // Constraints of partitions follow the one they were cloned from.
            let mut i = 0;
            while i < oids.len() {
                let parent = oids[i];
                oids.extend(cx.se.env.snapshot().data().constraints.values().filter(|c| c.parent == parent).map(|c| c.oid));
                i += 1;
            }
            Some(oids)
        }
    };
    cx.stmt.deferred.set_modes(oids.as_deref(), set.deferred);
    if set.deferred {
        return Ok(());
    }
    fire_deferred(cx, false)
}

/// Deferrable constraints called `qual`: those in the schema it names, else those in the first schema
/// of the search path that has a constraint of that name.
fn find_constraints(cx: &ExecContext, qual: &QualName, deferred: bool, out: &mut Vec<Oid>) -> Result<()> {
    let env = &cx.se.env;
    let name = &qual.name;
    if let Some(db) = qual.catalog.as_ref().filter(|db| **db != cx.se.services.database_name()) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("cross-database references are not implemented: \"{db}.{}\"", qual.display()),
        ));
    }
    let namespaces: Vec<Oid> = match qual.schema_str() {
        Some(s) => vec![env.namespace_for_use(s)?],
        None => env.search_path().to_vec(),
    };
    for ns in namespaces {
        let mut found = false;
        for c in env.snapshot().data().constraints.values() {
            if c.namespace != ns || c.name != *name {
                continue;
            }
            if c.deferrable {
                out.push(c.oid);
            } else if deferred {
                return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("constraint \"{name}\" is not deferrable")));
            }
            found = true;
        }
        if found {
            return Ok(());
        }
    }
    Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("constraint \"{name}\" does not exist")))
}

/// 55006 when a running query or an open cursor uses `table` (described by `snap`; or an index to drop), or when it has events
/// that have not fired yet: DDL would change what they refer to (PG `CheckTableNotInUse`).
pub fn check_not_in_use(cx: &ExecContext, snap: &CatalogSnapshot, table: Oid, command: &str) -> Result<()> {
    let why = if crate::in_use::is_used(cx.se.services.session_key(), table) {
        "it is being used by active queries in this session"
    } else if cx.stmt.deferred.pending_on(table) {
        "it has pending trigger events"
    } else {
        return Ok(());
    };
    let (command, name) = match (snap.relation(table), snap.index(table)) {
        (Some(relation), _) => (command, relation.name.as_str()),
        (None, Some(index)) => (if command == "DROP TABLE" { "DROP INDEX" } else { command }, index.name.as_str()),
        (None, None) => (command, snap.sequence(table).map_or("", |s| s.name.as_str())),
    };
    Err(PgError::new(SqlState::OBJECT_IN_USE, format!("cannot {command} \"{name}\" because {why}")))
}
