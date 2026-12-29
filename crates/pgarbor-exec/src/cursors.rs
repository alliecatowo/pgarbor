//! The cursors of a session (PG portals), opened by SQL `DECLARE` or PL/pgSQL `OPEN` and by the PL/pgSQL loops over a
//! query. Both languages share them: SQL can `FETCH` from a refcursor a function returned.
//!
//! A cursor runs its query only as far as it has been read. It checked the rights of the role that opened it and took
//! the row security policies of that role, and it keeps the snapshot of that moment; but each FETCH evaluates the
//! query under the role and the settings of its own moment, so `current_user` in a policy means the role that
//! fetches. Going back evaluates the rows anew too. The movements follow PG `PortalRunFetch` and `PortalRunSelect`
//! (`atStart`, `atEnd`, `portalPos`), including the NO SCROLL rule (`cursor can only scan forward`, 55000).
//!
//! The registry is per session (`EngineServices::session_key`). A cursor belongs to the transaction that opened it,
//! unless it is held: then all its rows have been read, and it uses no table any more.
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_catalog::session::CursorRow;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::{ColumnDesc, Plan};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{Datum, TypeId};

use crate::context::{ExecContext, SessionKey};
use crate::runtime::{Executor, PlanStream, Row, RowPosition, Walk};

/// `FETCH_ALL`.
pub const ALL: i64 = i64::MAX;

/// Rows a MOVE reads at a time.
const MOVE_BATCH: usize = 1000;

#[derive(Debug)]
pub struct Portal {
    pub name: String,
    pub columns: Vec<ColumnDesc>,
    /// The cursor can go back: it was declared so, or its plan can and nothing was said.
    scroll: bool,
    /// Declared WITH HOLD.
    pub holdable: bool,
    pub binary: bool,
    /// Transaction that created the cursor.
    pub txn_id: u64,
    /// Which cursor this is, for a later one may take its name.
    serial: u64,
    /// A running FOR loop reads it (PG `PinPortal`): it is held when a procedure ends the transaction in the loop.
    pub pinned: bool,
    /// Its query is still being opened (PG `PORTAL_NEW`/`PORTAL_DEFINED`): it is listed, but cannot be closed.
    pub setting_up: bool,
    /// How many savepoints and exception blocks were open when it was created: rolling one back closes it.
    level: usize,
    /// Source text (`pg_cursors.statement`).
    pub statement: String,
    /// `pg_cursors.creation_time`.
    pub creation_ts: i64,
    /// All its rows have been read, and it outlives the transaction that opened it.
    held: bool,
    place: Place,
    /// Its query is a SELECT that changes nothing (PG `PORTAL_ONE_SELECT`).
    selects: bool,
    /// The table rows behind the current row, for `WHERE CURRENT OF`.
    under: Vec<RowPosition>,
    /// Apart from the rest, for the query may use this registry while it runs.
    source: Rc<RefCell<Source>>,
}

/// Where a cursor stands (PG `atStart`, `atEnd`, `portalPos`).
#[derive(Clone, Copy, Debug)]
struct Place {
    at_start: bool,
    at_end: bool,
    /// Rows up to the current one.
    pos: u64,
}

/// What a cursor reads its rows from.
#[derive(Debug)]
pub enum Source {
    Query(Box<Query>),
    /// A query that changes data. The first FETCH starts it and runs all of it (PG `PORTAL_ONE_RETURNING`,
    /// `PORTAL_ONE_MOD_WITH`).
    Unstarted { plan: Box<Plan>, params: Params },
    /// Rows that have all been read (PG `holdStore`). `masked_for` records `(role, branch)` when
    /// materialized under an active masking configuration with at least one non-`Keep` policy.
    Rows { rows: Vec<Row>, walk: Walk, masked_for: Option<(String, String)> },
    /// PG `PORTAL_ACTIVE`: a FETCH is running it.
    Running,
    /// PG `PORTAL_FAILED`.
    Failed,
}

/// The query of an open cursor. The rows of a locking clause are locked as they are fetched too: until then others
/// may lock, change or delete them, and a row its own transaction rewrites is passed over.
pub struct Query {
    stream: PlanStream,
    params: Params,
}

/// The parameter values a query was opened with.
#[derive(Clone, Debug)]
pub struct Params {
    values: Vec<Datum>,
    types: Vec<TypeId>,
}

impl std::fmt::Debug for Query {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Query").field("returned", &self.stream.rows_returned()).finish_non_exhaustive()
    }
}

impl Params {
    fn of(cx: &ExecContext) -> Params {
        Params { values: cx.se.params.clone(), types: cx.se.param_types.clone() }
    }

    /// Run `f` with these parameters.
    fn during<T>(&mut self, cx: &mut ExecContext, f: impl FnOnce(&mut ExecContext) -> Result<T>) -> Result<T> {
        std::mem::swap(&mut cx.se.params, &mut self.values);
        std::mem::swap(&mut cx.se.param_types, &mut self.types);
        let out = f(cx);
        std::mem::swap(&mut cx.se.params, &mut self.values);
        std::mem::swap(&mut cx.se.param_types, &mut self.types);
        out
    }
}

fn whole(max_rows: Option<u64>) -> Option<usize> {
    max_rows.map(|n| usize::try_from(n).unwrap_or(usize::MAX))
}

fn active_mask_key(cx: &ExecContext) -> Option<(String, String)> {
    let mask = cx.masking()?;
    let active = mask.registry.policies().iter().any(|p| {
        p.should_mask(&mask.role, &mask.branch)
            && p.rule != pgarbor_catalog::masking::MaskRule::Keep
    });
    active.then(|| (mask.role.clone(), mask.branch.clone()))
}

impl Source {
    /// The query `stream`, ready to run, as `cx` was about to run it.
    pub(crate) fn query(stream: PlanStream, cx: &ExecContext) -> Source {
        Source::Query(Box::new(Query { stream, params: Params::of(cx) }))
    }

    pub(crate) fn unstarted(plan: &Plan, cx: &ExecContext) -> Source {
        Source::Unstarted { plan: Box::new(plan.clone()), params: Params::of(cx) }
    }

    pub fn rows(rows: Vec<Row>) -> Source {
        Source::Rows { rows, walk: Walk::default(), masked_for: None }
    }

    /// Run a query that changes data, all of it, and keep its rows with the walk at their start. Any other source
    /// stays as it is.
    fn start(&mut self, cx: Option<&mut ExecContext>) -> Result<()> {
        if let Source::Unstarted { plan, params } = self {
            let cx = cx.ok_or_else(|| PgError::internal("a cursor's query was read outside a statement"))?;
            let masked_for = active_mask_key(cx);
            let rows = params.during(cx, |cx| crate::build::open_plan(plan, cx)?.fetch(cx, None))?;
            *self = Source::Rows { rows, walk: Walk::default(), masked_for };
        }
        Ok(())
    }

    /// The next `max_rows` rows in one direction (`None` = all). Fewer mean that there are no more.
    fn read(&mut self, cx: Option<&mut ExecContext>, forward: bool, max_rows: Option<u64>) -> Result<Vec<Row>> {
        let outside = || PgError::internal("a cursor's query was read outside a statement");
        match self {
            Source::Unstarted { .. } => {
                self.start(cx)?;
                self.read(None, forward, max_rows)
            }
            Source::Query(q) => q.params.during(cx.ok_or_else(outside)?, |cx| match forward {
                true => q.stream.fetch(cx, whole(max_rows)),
                false => q.stream.fetch_back(cx, whole(max_rows)),
            }),
            Source::Rows { rows, walk, .. } => {
                let mut out = Vec::new();
                while max_rows.is_none_or(|n| (out.len() as u64) < n) {
                    let Some(at) = (if forward { walk.next(rows.len()) } else { walk.prev() }) else {
                        if forward {
                            walk.end(rows.len());
                        }
                        break;
                    };
                    out.push(rows[at].clone());
                }
                Ok(out)
            }
            Source::Running | Source::Failed => {
                Err(PgError::internal("a cursor was read that is not ready"))
            }
        }
    }

    fn rewind(&mut self, cx: Option<&mut ExecContext>) -> Result<()> {
        match self {
            Source::Query(q) => {
                let cx = cx.ok_or_else(|| PgError::internal("a cursor's query was read outside a statement"))?;
                q.params.during(cx, |cx| q.stream.rewind(cx))
            }
            Source::Rows { walk, .. } => {
                *walk = Walk::default();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Read all that the cursor can still show, for it will outlive its query (PG `PersistHoldablePortal`). A
    /// cursor that can go back runs its query again from the start.
    fn persist(self, cx: &mut ExecContext, scroll: bool, place: Place) -> Result<Source> {
        let mut source = self;
        // A query that has not started yet has no place to keep: its whole result is the cursor's.
        source.start(Some(&mut *cx))?;
        if let Source::Rows { .. } = source {
            return Ok(source);
        }
        let mut walk = Walk::default();
        let mut rows = Vec::new();
        if scroll {
            source.rewind(Some(cx))?;
        }
        if scroll || !place.at_end {
            rows = source.read(Some(cx), true, None)?;
        }
        if place.at_end {
            walk.end(rows.len());
        } else if scroll {
            let at = usize::try_from(place.pos).ok().filter(|&at| at <= rows.len());
            walk = Walk::at(at.ok_or_else(|| PgError::internal("unexpected end of tuple stream"))?);
        }
        let masked_for = active_mask_key(cx);
        Ok(Source::Rows { rows, walk, masked_for })
    }
}

/// One FETCH or MOVE.
struct Motion<'c, 'a> {
    cx: Option<&'c mut ExecContext<'a>>,
    scroll: bool,
    place: Place,
    source: Source,
}

impl Motion<'_, '_> {
    /// Read `count` rows in one direction, to `out` if somebody wants them.
    fn read(&mut self, forward: bool, count: i64, mut out: Option<&mut Vec<Row>>) -> Result<u64> {
        let mut left = (count != ALL).then_some(count.max(0) as u64);
        let mut read = 0;
        while left != Some(0) {
            let batch = if out.is_some() { left } else { Some(left.unwrap_or(u64::MAX).min(MOVE_BATCH as u64)) };
            let rows = self.source.read(self.cx.as_deref_mut(), forward, batch)?;
            let got = rows.len() as u64;
            read += got;
            if let Some(out) = &mut out {
                out.extend(rows);
            }
            if batch.is_none_or(|wanted| got < wanted) {
                break;
            }
            left = left.map(|n| n - got);
        }
        Ok(read)
    }

    /// PG `PortalRunSelect`.
    fn run_select(&mut self, forward: bool, count: i64, out: Option<&mut Vec<Row>>) -> Result<u64> {
        if !forward && !self.scroll {
            return Err(only_forward());
        }
        let at_limit = if forward { self.place.at_end } else { self.place.at_start };
        if at_limit || count <= 0 {
            return Ok(0);
        }
        let n = self.read(forward, count, out)?;
        let ended = count == ALL || n < count as u64;
        let place = &mut self.place;
        if forward {
            place.at_start &= n == 0;
            place.at_end = ended;
            place.pos += n;
        } else {
            if n > 0 && place.at_end {
                place.at_end = false;
                place.pos += 1;
            }
            place.at_start = ended;
            place.pos = if ended { 0 } else { place.pos.saturating_sub(n) };
        }
        Ok(n)
    }

    /// PG `DoPortalRewind`.
    fn rewind(&mut self) -> Result<()> {
        if self.place.at_start && !self.place.at_end {
            return Ok(());
        }
        if !self.scroll {
            return Err(only_forward());
        }
        self.source.rewind(self.cx.as_deref_mut())?;
        self.place = Place::START;
        Ok(())
    }

    /// PG `DoPortalRunFetch`: the rows go to `out` (FETCH), or nowhere (MOVE). Returns the processed count.
    fn run(&mut self, dir: Direction, count: i64, mut out: Option<&mut Vec<Row>>) -> Result<u64> {
        // A query that changes data runs all of its rows at its first motion, even one that fetches none (PG
        // `PORTAL_ONE_RETURNING` materializes before the fetch count is applied). The rows then start at the beginning.
        self.source.start(self.cx.as_deref_mut())?;
        let (mut forward, mut count) = match dir {
            Direction::Forward if count < 0 => (false, count.saturating_neg()),
            Direction::Forward => (true, count),
            Direction::Backward if count < 0 => (true, count.saturating_neg()),
            Direction::Backward => (false, count),
            Direction::Absolute if count > 0 => {
                let pos = i64::try_from(self.place.pos).unwrap_or(i64::MAX);
                if count - 1 <= pos / 2 {
                    self.rewind()?;
                    self.run_select(true, count - 1, None)?;
                } else {
                    let pos = pos + i64::from(self.place.at_end);
                    if count <= pos {
                        self.run_select(false, pos - count + 1, None)?;
                    } else {
                        self.run_select(true, count - pos - 1, None)?;
                    }
                }
                return self.run_select(true, 1, out);
            }
            Direction::Absolute if count < 0 => {
                self.run_select(true, ALL, None)?;
                if count < -1 {
                    self.run_select(false, -(count + 1), None)?;
                }
                return self.run_select(false, 1, out);
            }
            Direction::Absolute => {
                self.rewind()?;
                return Ok(0);
            }
            Direction::Relative if count > 0 => {
                self.run_select(true, count - 1, None)?;
                return self.run_select(true, 1, out);
            }
            Direction::Relative if count < 0 => {
                if count < -1 {
                    self.run_select(false, -(count + 1), None)?;
                }
                return self.run_select(false, 1, out);
            }
            Direction::Relative => (true, 0),
        };
        if count == 0 {
            let on_row = !self.place.at_start && !self.place.at_end;
            if out.is_none() {
                return Ok(u64::from(on_row));
            }
            // Back up one row, to fetch it again.
            if on_row {
                self.run_select(false, 1, None)?;
                (forward, count) = (true, 1);
            }
        }
        if !forward && count == ALL && out.is_none() {
            let passed = self.place.pos.saturating_sub(u64::from(!self.place.at_end));
            self.rewind()?;
            return Ok(passed);
        }
        self.run_select(forward, count, out.take())
    }
}

fn only_forward() -> PgError {
    PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "cursor can only scan forward")
        .with_hint("Declare it with SCROLL option to enable backward scan.")
}

impl Place {
    const START: Place = Place { at_start: true, at_end: false, pos: 0 };
}

impl Portal {
    pub fn new(name: &str, columns: Vec<ColumnDesc>, source: Source, scroll: bool, txn_id: u64) -> Portal {
        let mut portal = Portal {
            name: name.to_string(),
            columns,
            scroll,
            holdable: false,
            binary: false,
            txn_id,
            serial: 0,
            pinned: false,
            setting_up: false,
            level: 0,
            statement: String::new(),
            creation_ts: 0,
            held: false,
            place: Place::START,
            selects: false,
            under: Vec::new(),
            source: Rc::new(RefCell::new(Source::Running)),
        };
        portal.fill(source);
        portal
    }

    /// Give the cursor its query.
    fn fill(&mut self, mut source: Source) {
        self.selects = matches!(source, Source::Query(_));
        if let Source::Query(query) = &mut source {
            if self.scroll {
                query.stream.read_both_ways();
            }
            self.under = query.stream.position();
        }
        self.source = Rc::new(RefCell::new(source));
    }

    /// PG `execCurrentOf`.
    fn row_of(&self, table: Oid, table_name: &str) -> Result<Option<u64>> {
        let name = &self.name;
        if self.held {
            return Err(cursor_state(format!("cursor \"{name}\" is held from a previous transaction")));
        }
        if !self.selects {
            return Err(cursor_state(format!("cursor \"{name}\" is not a SELECT query")));
        }
        // With a locking clause only the rows it locked count.
        let locking = self.under.iter().any(|p| p.locked);
        let mut of_table = self.under.iter().filter(|p| p.table == table && p.locked == locking);
        let row = match (of_table.next(), of_table.next(), locking) {
            (Some(row), None, _) => row,
            (None, _, true) => {
                return Err(cursor_state(format!("cursor \"{name}\" does not have a FOR UPDATE/SHARE reference to table \"{table_name}\"")));
            }
            (_, _, true) => {
                return Err(cursor_state(format!("cursor \"{name}\" has multiple FOR UPDATE/SHARE references to table \"{table_name}\"")));
            }
            (_, _, false) => {
                return Err(cursor_state(format!("cursor \"{name}\" is not a simply updatable scan of table \"{table_name}\"")));
            }
        };
        if self.place.at_start || self.place.at_end {
            return Err(cursor_state(format!("cursor \"{name}\" is not positioned on a row")));
        }
        Ok(row.rowid)
    }
}

/// The row id a `CURRENT OF` stands for (PG `execCurrentOf`): the row of the scanned table under the
/// cursor's current row, `None` when that table gave none. `args` are those of `ExprKind::CurrentOf`.
pub fn current_row(ex: &mut Executor, args: &[BoundExpr]) -> Result<Option<u64>> {
    let [cursor, table, _] = args else {
        return Err(PgError::internal("CURRENT OF without its arguments"));
    };
    let name = match crate::eval::eval(ex, cursor, &[])? {
        Datum::Text(name) => name.to_string(),
        _ => {
            let number = match &cursor.kind {
                ExprKind::Param(n) => *n,
                _ => 0,
            };
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("no value found for parameter {number}")));
        }
    };
    let Datum::Oid(table) = crate::eval::eval(ex, table, &[])? else {
        return Err(PgError::internal("CURRENT OF without a table"));
    };
    let table_name = ex.cx.se.env.snapshot().relation(table).map(|r| r.name.to_string()).unwrap_or_default();
    with_portal(ex.cx.se.services.session_key(), ex.cx.txn.txn_id(), &name, |p| p.row_of(table, &table_name))
}

fn cursor_state(message: String) -> PgError {
    PgError::new(SqlState::INVALID_CURSOR_STATE, message)
}

/// FETCH from cursor `name`, or MOVE it when the rows are not `wanted`. Returns the rows (none for MOVE) and the
/// processed count. A cursor whose query fails cannot be used any more, and neither can one while its query runs.
pub fn fetch(
    cx: &mut ExecContext,
    name: &str,
    dir: Direction,
    count: i64,
    wanted: bool,
) -> Result<(Vec<Row>, u64)> {
    let (session, txn_id) = (cx.se.services.session_key(), cx.txn.txn_id());
    run_motion(Some(cx), session, txn_id, name, dir, count, wanted)
}

/// [`fetch`] outside a statement, for a cursor whose rows have all been read ([`runs_query`]).
pub fn fetch_kept(session: SessionKey, txn_id: u64, name: &str, dir: Direction, count: i64, wanted: bool) -> Result<(Vec<Row>, u64)> {
    run_motion(None, session, txn_id, name, dir, count, wanted)
}

/// Whether reading cursor `name` takes a statement to run its query in.
pub fn runs_query(session: SessionKey, txn_id: u64, name: &str) -> Result<bool> {
    with_portal(session, txn_id, name, |p| Ok(matches!(&*p.source.borrow(), Source::Query(_) | Source::Unstarted { .. })))
}

/// Whether held cursor `name` holds rows materialized under an active masking role.
pub fn is_kept_masked(session: SessionKey, txn_id: u64, name: &str) -> Result<bool> {
    with_portal(session, txn_id, name, |p| {
        Ok(matches!(&*p.source.borrow(), Source::Rows { masked_for: Some(_), .. }))
    })
}

/// Whether cursor `name` has been held across a transaction boundary (`p.held`) or holds rows
/// materialized under an active masking role.
pub fn is_held_or_masked(session: SessionKey, txn_id: u64, name: &str) -> Result<bool> {
    with_portal(session, txn_id, name, |p| {
        Ok(p.held || matches!(&*p.source.borrow(), Source::Rows { masked_for: Some(_), .. }))
    })
}

fn run_motion(
    cx: Option<&mut ExecContext>,
    session: SessionKey,
    txn_id: u64,
    name: &str,
    dir: Direction,
    count: i64,
    wanted: bool,
) -> Result<(Vec<Row>, u64)> {
    let (source, scroll, place, columns) =
        with_portal(session, txn_id, name, |p| Ok((Rc::clone(&p.source), p.scroll, p.place, p.columns.clone())))?;
    let taken = take_ready(&source, name)?;
    let was_kept_rows = matches!(&taken, Source::Rows { .. });
    if was_kept_rows
        && let Source::Rows { masked_for: Some((mat_role, mat_branch)), .. } = &taken {
            let matches = cx.as_deref().and_then(ExecContext::masking).is_some_and(|m| {
                &m.role == mat_role && &m.branch == mat_branch
            });
            if !matches {
                let op = if wanted { "fetch" } else { "move" };
                let message = format!(
                    "permission denied: cannot {op} cursor \"{name}\" materialized under masking role \"{mat_role}\""
                );
                source.replace(taken);
                return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, message));
            }
        }
    let saved_walk = match &taken {
        Source::Rows { walk, .. } => Some(*walk),
        _ => None,
    };
    let mut motion = Motion { cx, scroll, place, source: taken };
    let mut out = Vec::new();
    let processed = motion.run(dir, count, wanted.then_some(&mut out));
    let Motion { cx, place, source: mut taken, .. } = motion;
    let mask_res = if wanted && was_kept_rows && processed.is_ok() {
        if let Source::Rows { masked_for: None, .. } = &taken {
            if let Some(cx) = cx.as_deref() {
                if let Some(mask) = cx.masking().cloned() {
                    crate::execute::apply_result_masking(&mask, &columns, &mut out, cx)
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            }
        } else {
            Ok(())
        }
    } else {
        Ok(())
    };
    if mask_res.is_err()
        && let (Some(prev), Source::Rows { walk, .. }) = (saved_walk, &mut taken)
    {
        *walk = prev;
    }
    let under = match &taken {
        Source::Query(query) => query.stream.position(),
        _ => Vec::new(),
    };
    source.replace(if processed.is_ok() { taken } else { Source::Failed });
    let processed = processed?;
    mask_res?;
    with_portal(session, txn_id, name, |p| {
        (p.place, p.under) = (place, under);
        Ok(())
    })?;
    Ok((out, processed))
}

/// Take the source of cursor `name` to run it, and leave it marked as running (PG `MarkPortalActive`).
fn take_ready(source: &RefCell<Source>, name: &str) -> Result<Source> {
    let taken = source.replace(Source::Running);
    if matches!(taken, Source::Running | Source::Failed) {
        source.replace(taken);
        return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("portal \"{name}\" cannot be run")));
    }
    Ok(taken)
}

/// Read the rest of cursor `name`, which goes on in later transactions (PG `HoldPortal`).
fn hold(cx: &mut ExecContext, name: &str) -> Result<()> {
    let (session, txn_id) = (cx.se.services.session_key(), cx.txn.txn_id());
    let (source, scroll, place) = with_portal(session, txn_id, name, |p| Ok((Rc::clone(&p.source), p.scroll, p.place)))?;
    let kept = match take_ready(&source, name)?.persist(cx, scroll, place) {
        Ok(kept) => kept,
        Err(e) => {
            source.replace(Source::Failed);
            return Err(e);
        }
    };
    source.replace(kept);
    with_portal(session, txn_id, name, |p| {
        p.held = true;
        p.under.clear();
        Ok(())
    })
}

/// Hold the cursors of this session that `which` picks, and return whether there were any.
fn hold_those(cx: &mut ExecContext, which: impl Fn(&Portal) -> bool) -> Result<bool> {
    let session = cx.se.services.session_key();
    prune(session, cx.txn.txn_id());
    let mut names: Vec<String> = REGISTRY.with(|r| {
        let registry = r.borrow();
        registry.iter().filter(|((s, _), portal)| *s == session && !portal.held && which(portal)).map(|((_, name), _)| name.clone()).collect()
    });
    names.sort_unstable();
    for name in &names {
        hold(cx, name)?;
    }
    Ok(!names.is_empty())
}

/// Before a procedure ends its transaction: the cursors its loops are reading go on in the next one (PG
/// `HoldPinnedPortals`).
pub(crate) fn hold_pinned(cx: &mut ExecContext) -> Result<()> {
    hold_those(cx, |p| p.pinned).map(drop)
}

/// Before a commit: read the rest of the cursors WITH HOLD of the transaction, as nothing can run their queries
/// afterwards (PG `PreCommit_Portals`). One whose query failed is not held. Returns whether there were any.
pub fn hold_declared(cx: &mut ExecContext) -> Result<bool> {
    hold_those(cx, Portal::to_be_held)
}

impl Portal {
    fn to_be_held(&self) -> bool {
        self.holdable && !matches!(&*self.source.borrow(), Source::Failed)
    }
}

/// Whether the open transaction declared a cursor WITH HOLD that can still be read.
pub fn has_new_holdable(session: SessionKey) -> bool {
    REGISTRY.with(|r| r.borrow().iter().any(|((s, _), portal)| *s == session && !portal.held && portal.to_be_held()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
    Absolute,
    Relative,
}

impl Direction {
    /// The direction and count of a SQL `FETCH`.
    pub fn of(written: pgarbor_sql::parser::cursor::Direction) -> (Direction, i64) {
        use pgarbor_sql::parser::cursor::Direction as Written;
        match written {
            Written::Scan(n) => (Direction::Forward, n),
            Written::Relative(n) => (Direction::Relative, n),
            Written::Absolute(n) => (Direction::Absolute, n),
        }
    }
}

thread_local! {
    static REGISTRY: RefCell<HashMap<(SessionKey, String), Portal>> = RefCell::new(HashMap::new());
    /// The open savepoints (named) and exception blocks of each session.
    static LEVELS: RefCell<HashMap<SessionKey, Vec<Option<String>>>> = RefCell::new(HashMap::new());
    static UNNAMED: RefCell<HashMap<SessionKey, u32>> = RefCell::new(HashMap::new());
}

/// Drop the cursors of `session` that do not survive into transaction `txn_id`.
fn prune(session: SessionKey, txn_id: u64) {
    discard(|(s, _), portal| *s == session && !portal.held && portal.txn_id != txn_id);
}

/// Take out the cursors that `gone` picks. What they still hold is let go afterwards, for that may use the registry.
fn discard(mut gone: impl FnMut(&(SessionKey, String), &mut Portal) -> bool) {
    // A session may be dropped as its thread ends, after the registry itself: then there is nothing left.
    let dropped = REGISTRY.try_with(|r| r.borrow_mut().extract_if(|key, portal| gone(key, portal)).collect::<Vec<_>>());
    drop(dropped);
}

/// Is cursor `name` open?
pub fn exists(session: SessionKey, txn_id: u64, name: &str) -> bool {
    prune(session, txn_id);
    REGISTRY.with(|r| r.borrow().contains_key(&(session, name.to_string())))
}

pub fn already_exists(name: &str) -> PgError {
    PgError::new(SqlState(*b"42P03"), format!("cursor \"{name}\" already exists"))
}

/// The same in the words of PL/pgSQL.
pub(crate) fn already_in_use(name: &str) -> PgError {
    PgError::new(SqlState(*b"42P03"), format!("cursor \"{name}\" already in use"))
}

/// Register a new cursor, and say which one it is (see [`drop_portal`]).
pub fn open(session: SessionKey, mut portal: Portal) -> Result<u64> {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    portal.serial = serial;
    prune(session, portal.txn_id);
    portal.level = LEVELS.with(|l| l.borrow().get(&session).map_or(0, Vec::len));
    REGISTRY.with(|r| {
        let mut registry = r.borrow_mut();
        let key = (session, portal.name.clone());
        if registry.contains_key(&key) {
            return Err(already_exists(&portal.name));
        }
        registry.insert(key, portal);
        Ok(serial)
    })
}

/// PG `PortalDefineQuery`: list cursor `name` while its query is opened, so that a command run by that query sees
/// it and cannot close it yet. [`complete`] puts the opened cursor in its place; [`drop_portal`] removes it after an
/// error. Returns the serial that identifies it.
pub(crate) fn reserve(session: SessionKey, txn_id: u64, name: &str) -> Result<u64> {
    let mut portal = Portal::new(name, Vec::new(), Source::rows(Vec::new()), false, txn_id);
    portal.setting_up = true;
    open(session, portal)
}

/// Replace the cursor that [`reserve`] made, keeping its serial and savepoint level.
pub(crate) fn complete(session: SessionKey, name: &str, serial: u64, mut portal: Portal) -> Result<()> {
    REGISTRY.with(|r| {
        let mut registry = r.borrow_mut();
        let key = (session, name.to_string());
        let level = match registry.get(&key) {
            Some(p) if p.serial == serial => p.level,
            _ => return Err(missing(name)),
        };
        portal.serial = serial;
        portal.level = level;
        registry.insert(key, portal);
        Ok(())
    })
}

/// Give cursor `name`, opened without a query, what it reads.
pub(crate) fn start(session: SessionKey, txn_id: u64, name: &str, columns: Vec<ColumnDesc>, source: Source) -> Result<()> {
    with_portal(session, txn_id, name, |p| {
        p.columns = columns;
        p.fill(source);
        Ok(())
    })
}

pub fn missing(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_CURSOR_NAME, format!("cursor \"{name}\" does not exist"))
}

/// Run `f` on cursor `name` (34000 when it does not exist).
pub fn with_portal<T>(session: SessionKey, txn_id: u64, name: &str, f: impl FnOnce(&mut Portal) -> Result<T>) -> Result<T> {
    prune(session, txn_id);
    REGISTRY.with(|r| {
        let mut m = r.borrow_mut();
        match m.get_mut(&(session, name.to_string())) {
            Some(p) => f(p),
            None => Err(missing(name)),
        }
    })
}

/// Why `portal` cannot be closed now (PG `PortalDrop`).
fn busy(portal: &Portal) -> Option<PgError> {
    let state = if portal.pinned {
        "pinned"
    } else if portal.setting_up {
        return Some(cursor_state(format!("cannot drop portal \"{}\" while it is being set up", portal.name)));
    } else if matches!(&*portal.source.borrow(), Source::Running) {
        "active"
    } else {
        return None;
    };
    Some(cursor_state(format!("cannot drop {state} portal \"{}\"", portal.name)))
}

/// Close cursor `name`.
pub fn close(session: SessionKey, txn_id: u64, name: &str) -> Result<()> {
    with_portal(session, txn_id, name, |p| busy(p).map_or(Ok(()), Err))?;
    end_loop(session, name);
    Ok(())
}

/// End the cursor `serial`, unless it has ended already.
pub(crate) fn drop_portal(session: SessionKey, name: &str, serial: u64) {
    let portal = REGISTRY.with(|r| {
        let mut registry = r.borrow_mut();
        let key = (session, name.to_string());
        let same = registry.get(&key).is_some_and(|p| p.serial == serial);
        same.then(|| registry.remove(&key)).flatten()
    });
    drop(portal);
}

/// Close the cursor of a loop that ends.
pub(crate) fn end_loop(session: SessionKey, name: &str) {
    let portal = REGISTRY.with(|r| r.borrow_mut().remove(&(session, name.to_string())));
    drop(portal);
}

/// `CLOSE ALL`. The one whose query runs the command stays (PG `PortalHashTableDeleteAll`).
pub fn close_all(session: SessionKey) -> Result<()> {
    let mut pinned = None;
    discard(|(s, _), portal| {
        if *s != session {
            return false;
        }
        if portal.pinned && pinned.is_none() {
            pinned = busy(portal);
        }
        busy(portal).is_none()
    });
    pinned.map_or(Ok(()), Err)
}

/// Close every cursor of a session that ends.
pub fn forget(session: SessionKey) {
    let _ = LEVELS.try_with(|l| l.borrow_mut().remove(&session));
    discard(|(s, _), _| *s == session);
}

/// Transaction end: only the cursors that are held stay open.
pub fn end_transaction(session: SessionKey) {
    let _ = LEVELS.try_with(|l| l.borrow_mut().remove(&session));
    discard(|(s, _), portal| {
        if *s == session {
            portal.level = 0;
        }
        *s == session && !portal.held
    });
}

/// `SAVEPOINT name`, or an exception block (without a name).
pub fn begin_level(session: SessionKey, name: Option<&str>) {
    LEVELS.with(|l| l.borrow_mut().entry(session).or_default().push(name.map(str::to_owned)));
}

/// The end of the innermost exception block.
pub fn end_block(session: SessionKey, failed: bool) {
    let level = LEVELS.with(|l| {
        let mut levels = l.borrow_mut();
        let open = levels.get_mut(&session)?;
        open.pop();
        Some(open.len())
    });
    if let Some(level) = level {
        leave_levels(session, level, failed);
    }
}

/// `RELEASE name`, or `ROLLBACK TO name`, which closes what was opened since and leaves the savepoint open.
pub fn end_savepoint(session: SessionKey, name: &str, rollback: bool) {
    let level = LEVELS.with(|l| {
        let mut levels = l.borrow_mut();
        let open = levels.get_mut(&session)?;
        let at = open.iter().rposition(|n| n.as_deref() == Some(name))?;
        open.truncate(at + usize::from(rollback));
        Some(at)
    });
    if let Some(level) = level {
        leave_levels(session, level, rollback);
    }
}

/// The cursors opened above `level` are closed, or belong to it from now on.
fn leave_levels(session: SessionKey, level: usize, close: bool) {
    discard(|(s, _), portal| {
        if *s != session || portal.level <= level {
            return false;
        }
        portal.level = level;
        close
    });
}

/// The `pg_cursors` rows of a session.
pub fn listed(session: SessionKey) -> Vec<CursorRow> {
    let row = |p: &Portal| CursorRow {
        name: p.name.clone(),
        statement: p.statement.clone(),
        is_holdable: p.holdable,
        is_binary: p.binary,
        is_scrollable: p.scroll,
        creation_time: p.creation_ts,
    };
    REGISTRY.with(|r| r.borrow().iter().filter(|((s, _), _)| *s == session).map(|(_, p)| row(p)).collect())
}

/// Active in-memory sort tuple buffers held by open cursors of `session`:
/// `(cursor_name, total_bytes, total_nblocks, free_bytes)`.
pub fn active_sort_memory(session: SessionKey) -> Vec<(String, u64, u64, u64)> {
    let mut out = Vec::new();
    REGISTRY.with(|r| {
        for (_, p) in r.borrow().iter().filter(|((s, _), _)| *s == session) {
            if let Ok(src) = p.source.try_borrow()
                && let Source::Query(q) = &*src {
                    let mut bufs = Vec::new();
                    q.stream.root.sort_memory(&mut bufs);
                    for (total, blocks, free) in bufs {
                        out.push((p.name.clone(), total, blocks, free));
                    }
                }
        }
    });
    out
}

/// Next `<unnamed portal N>` name of this session.
pub fn unnamed_name(session: SessionKey, txn_id: u64) -> String {
    loop {
        let n = UNNAMED.with(|u| {
            let mut m = u.borrow_mut();
            let e = m.entry(session).or_insert(0);
            *e += 1;
            *e
        });
        let name = format!("<unnamed portal {n}>");
        if !exists(session, txn_id, &name) {
            return name;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PID: SessionKey = 77;

    fn portal(name: &str, n: i32, scroll: bool) {
        end_loop(PID, name);
        let source = Source::rows((1..=n).map(|i| vec![Datum::Int4(i)]).collect());
        open(PID, Portal::new(name, Vec::new(), source, scroll, 1)).expect("open");
    }

    fn fetched(name: &str, dir: Direction, count: i64) -> Vec<i32> {
        let (rows, _) = fetch_kept(PID, 1, name, dir, count, true).expect("fetch");
        rows.iter().map(|r| r[0].as_i32().unwrap_or(-1)).collect()
    }

    #[test]
    fn forward_backward_and_absolute() {
        portal("s", 5, true);
        assert_eq!(fetched("s", Direction::Forward, 2), [1, 2]);
        assert_eq!(fetched("s", Direction::Backward, 1), [1]);
        assert_eq!(fetched("s", Direction::Absolute, -1), [5]);
        assert_eq!(fetched("s", Direction::Forward, 1), [0; 0]);
        assert_eq!(fetched("s", Direction::Backward, 1), [5]);
        assert_eq!(fetched("s", Direction::Relative, 0), [5]);
        assert_eq!(fetched("s", Direction::Absolute, 2), [2]);
        assert_eq!(fetched("s", Direction::Absolute, 4), [4]);
        assert_eq!(fetched("s", Direction::Backward, ALL), [3, 2, 1]);
        assert_eq!(fetched("s", Direction::Forward, ALL), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_cursor_that_was_misused_has_failed() {
        portal("n", 3, false);
        assert_eq!(fetched("n", Direction::Forward, 1), [1]);
        let error = |dir| fetch_kept(PID, 1, "n", dir, 1, true).expect_err("no rows").into_inner().message;
        assert_eq!(error(Direction::Backward), "cursor can only scan forward");
        assert_eq!(error(Direction::Forward), "portal \"n\" cannot be run");
    }

    #[test]
    fn move_counts() {
        portal("m", 3, true);
        let moved = |dir| fetch_kept(PID, 1, "m", dir, ALL, false).expect("move").1;
        assert_eq!((moved(Direction::Forward), moved(Direction::Backward)), (3, 3));
    }

    #[test]
    fn dml_returning_cursor_respects_masking_across_set_role() -> Result<()> {
        use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
        use pgarbor_plan::context::{PlanContext, PlanOptions};
        use pgarbor_plan::inline::FunctionInlining;
        use pgarbor_sql::binder::{BindContext, BindSession};

        let guc = crate::context::NoGuc;
        let services = crate::context::NoServices;
        let rng = std::cell::Cell::new(12345u128);
        let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut txn = crate::memtxn::MemTxn::new();
        txn.kv = kv;
        let se = crate::context::SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let session = cx.se.services.session_key();
        let txn_id = cx.txn.txn_id();

        let bind_plan = |cx: &mut ExecContext, sql: &str| -> Result<(pgarbor_sql::ir::BoundStatement, Option<Plan>)> {
            let raw = pgarbor_sql::parse_one(sql)?;
            let bctx = BindContext {
                env: &cx.se.env,
                session: BindSession { database: "postgres".to_string() },
                io_config: cx.se.io.clone(),
                statement_timestamp: cx.se.txn_ts,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx)?;
            let pctx = PlanContext {
                env: &cx.se.env,
                param_types: bound.param_types.clone(),
                param_values: None,
                options: PlanOptions::default(),
                rows_written: None,
                notices: Default::default(),
                functions: FunctionInlining::new(|| Ok(crate::spi::bind_context(cx, &cx.se.env, &[], false).into())),
            };
            let plan = pgarbor_plan::plan(&bound.statement, &pctx).ok();
            Ok((bound.statement, plan))
        };

        let (stmt, plan) = bind_plan(&mut cx, "CREATE TABLE ret_pii (id int, email text)")?;
        crate::execute::execute(&stmt, plan.as_ref(), &mut cx)?;
        let (stmt, plan) = bind_plan(&mut cx, "INSERT INTO ret_pii VALUES (1, 'alice@example.com')")?;
        crate::execute::execute(&stmt, plan.as_ref(), &mut cx)?;

        let mut reg = MaskRegistry::new();
        reg.register(
            MaskPolicy::new("public", "ret_pii", "email", MaskRule::Redact)
                .with_exempt_role("auditor"),
        );
        let set_role = |cx: &mut ExecContext, role: &str| {
            cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
                registry: reg.clone(),
                role: role.to_owned(),
                branch: "main".to_owned(),
                salt: b"salt".to_vec(),
            }));
        };

        let (_, ret_plan) = bind_plan(&mut cx, "UPDATE ret_pii SET id = id WHERE id = 1 RETURNING email")?;
        let ret_plan = ret_plan.expect("update returning plan");

        // 1. Exempt role materializes unmasked DML RETURNING cursor; masked role fetches redacted value.
        set_role(&mut cx, "auditor");
        let name_a = "c_ret_audit_exec";
        end_loop(session, name_a);
        open(session, Portal::new(name_a, ret_plan.output.clone(), Source::unstarted(&ret_plan, &cx), true, txn_id))?;
        let (rows, _) = fetch(&mut cx, name_a, Direction::Forward, 1, true)?;
        assert_eq!(rows, vec![vec![Datum::Text("alice@example.com".into())]]);
        set_role(&mut cx, "viewer");
        let (rows, _) = fetch(&mut cx, name_a, Direction::Absolute, 1, true)?;
        assert_eq!(rows, vec![vec![Datum::Text("[REDACTED]".into())]]);
        close(session, txn_id, name_a)?;

        // 2. Masked role materializes DML RETURNING cursor; exempt role and fetch_kept are refused (42501).
        set_role(&mut cx, "viewer");
        let name_v = "c_ret_view_exec";
        end_loop(session, name_v);
        open(session, Portal::new(name_v, ret_plan.output.clone(), Source::unstarted(&ret_plan, &cx), true, txn_id))?;
        let (rows, _) = fetch(&mut cx, name_v, Direction::Forward, 1, true)?;
        assert_eq!(rows, vec![vec![Datum::Text("[REDACTED]".into())]]);
        set_role(&mut cx, "auditor");
        let err = fetch(&mut cx, name_v, Direction::Absolute, 1, true).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
        let err = fetch_kept(session, txn_id, name_v, Direction::Absolute, 1, true).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
        close(session, txn_id, name_v)?;
        Ok(())
    }

    #[test]
    fn masking_error_restores_walk_to_match_portal_place() -> Result<()> {
        use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
        use pgarbor_plan::context::{PlanContext, PlanOptions};
        use pgarbor_plan::inline::FunctionInlining;
        use pgarbor_sql::binder::{BindContext, BindSession};

        let guc = crate::context::NoGuc;
        let services = crate::context::NoServices;
        let rng = std::cell::Cell::new(7u128);
        let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut txn = crate::memtxn::MemTxn::new();
        txn.kv = kv;
        let se = crate::context::SessionEnv::new(env, pgarbor_types::IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let session = cx.se.services.session_key();
        let txn_id = cx.txn.txn_id();

        let bind_plan = |cx: &mut ExecContext, sql: &str| -> Result<(pgarbor_sql::ir::BoundStatement, Option<Plan>)> {
            let raw = pgarbor_sql::parse_one(sql)?;
            let bctx = BindContext {
                env: &cx.se.env,
                session: BindSession { database: "postgres".to_string() },
                io_config: cx.se.io.clone(),
                statement_timestamp: cx.se.txn_ts,
                declared_params: Vec::new(),
                transform_null_equals: false,
            };
            let bound = pgarbor_sql::bind(&raw, &bctx)?;
            let pctx = PlanContext {
                env: &cx.se.env,
                param_types: bound.param_types.clone(),
                param_values: None,
                options: PlanOptions::default(),
                rows_written: None,
                notices: Default::default(),
                functions: FunctionInlining::new(|| Ok(crate::spi::bind_context(cx, &cx.se.env, &[], false).into())),
            };
            let plan = pgarbor_plan::plan(&bound.statement, &pctx).ok();
            Ok((bound.statement, plan))
        };

        let (stmt, plan) = bind_plan(&mut cx, "CREATE TABLE walk_sync (id int, email text)")?;
        crate::execute::execute(&stmt, plan.as_ref(), &mut cx)?;
        let (stmt, plan) = bind_plan(&mut cx, "INSERT INTO walk_sync VALUES (1, 'a@x'), (2, 'b@x')")?;
        crate::execute::execute(&stmt, plan.as_ref(), &mut cx)?;

        let (_, sel_plan) = bind_plan(&mut cx, "SELECT email FROM walk_sync ORDER BY id")?;
        let sel_plan = sel_plan.expect("select plan");
        let name = "c_walk_sync";
        end_loop(session, name);
        let mut p = Portal::new(
            name,
            sel_plan.output.clone(),
            Source::rows(vec![vec![Datum::Text("a@x".into())], vec![Datum::Text("b@x".into())]]),
            true,
            txn_id,
        );
        p.held = true;
        open(session, p)?;

        // SaltedHash with empty salt forces `apply_result_masking` to return Err.
        let mut reg = MaskRegistry::new();
        reg.register(MaskPolicy::new("public", "walk_sync", "email", MaskRule::SaltedHash));
        cx.stmt.masking = Some(Rc::new(crate::context::MaskConfig {
            registry: reg,
            role: "viewer".into(),
            branch: "main".into(),
            salt: Vec::new(),
        }));
        assert!(fetch(&mut cx, name, Direction::Forward, 1, true).is_err());

        // Clear masking and fetch 1 row: must still return the FIRST row ('a@x'), not 'b@x'.
        cx.stmt.masking = None;
        let (rows, n) = fetch(&mut cx, name, Direction::Forward, 1, true)?;
        assert_eq!(n, 1);
        assert_eq!(rows, vec![vec![Datum::Text("a@x".into())]]);
        close(session, txn_id, name)?;
        Ok(())
    }
}
