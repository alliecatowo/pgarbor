//! Cursors (portals opened by SQL `DECLARE` or PL/pgSQL `OPEN`), shared by both so a refcursor returned
//! from a function can be fetched with SQL `FETCH`. A query runs only as far as its cursor has been read
//! ([`Unfetched`]), and the rows read so far are kept for going back; positioning follows PG `PortalRunFetch` / `PortalRunSelect` exactly (`atStart` / `atEnd` / current
//! row), including the NO SCROLL rule (`cursor can only scan forward`, 55000).
//!
//! The registry is per backend (`EngineServices::backend_pid`). A cursor belongs to the transaction
//! that opened it: a non-holdable cursor is invisible (and dropped) once another transaction is
//! current; the session additionally calls [`end_transaction`] so an aborted transaction drops the
//! holdable cursors it created.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_plan::plan::ColumnDesc;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::runtime::{Executor, PlanStream, Row, RowPosition};

/// `FETCH_ALL`.
pub const ALL: i64 = i64::MAX;

#[derive(Clone, Debug)]
pub struct Portal {
    pub name: String,
    pub columns: Vec<ColumnDesc>,
    pub rows: Vec<Vec<Datum>>,
    /// Current row, 1-based; 0 = before the first row, `rows.len() + 1` = after the last.
    pub cur: usize,
    pub no_scroll: bool,
    pub scroll: bool,
    /// All its rows have been read, and it outlives the transaction that opened it.
    pub held: bool,
    /// A PL/pgSQL loop reads it: it is held when a procedure ends the transaction inside the loop.
    pub pinned: bool,
    pub binary: bool,
    /// Transaction that created the cursor.
    pub txn_id: u64,
    /// Position in the order of opening ([`mark`]).
    serial: u64,
    /// Source text (`pg_cursors.statement`).
    pub statement: String,
    pub creation_ms: i64,
    pub positions: Rc<CursorPositions>,
    /// What follows `rows`, shared by the copies of the portal.
    pub rest: Rc<RefCell<Rest>>,
}

/// The query of an open cursor, which runs only as far as the cursor has been read. It keeps the snapshot
/// it was opened with, but each FETCH runs it under the role and the settings of that moment, so a row
/// security policy that names `current_user` means the role that fetches. The rows of a locking clause are
/// locked as they are fetched too: until then others may lock, change or delete them, and a row its own
/// transaction rewrites is passed over.
pub struct Unfetched {
    stream: PlanStream,
    params: Vec<Datum>,
    param_types: Vec<TypeId>,
}

impl std::fmt::Debug for Unfetched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Unfetched").field("returned", &self.stream.rows_returned()).finish_non_exhaustive()
    }
}

impl Unfetched {
    /// The query as `cx` was about to run it.
    pub(crate) fn new(stream: PlanStream, cx: &ExecContext) -> Unfetched {
        Unfetched { stream, params: cx.se.params.clone(), param_types: cx.se.param_types.clone() }
    }

    /// The next `n` rows (`usize::MAX` = all) and their positions.
    fn next(&mut self, cx: &mut ExecContext, n: usize) -> Result<Fetched> {
        std::mem::swap(&mut cx.se.params, &mut self.params);
        std::mem::swap(&mut cx.se.param_types, &mut self.param_types);
        let rows = self.stream.fetch(cx, (n != usize::MAX).then_some(n));
        std::mem::swap(&mut cx.se.params, &mut self.params);
        std::mem::swap(&mut cx.se.param_types, &mut self.param_types);
        // The first entry stays: it stands for the state before the first row.
        let positions = self.stream.positions.as_mut().map(|p| p.split_off(p.len().min(1))).unwrap_or_default();
        Ok(Fetched { rows: rows?, positions })
    }
}

/// Rows a cursor's query gave, and the table rows behind each.
#[derive(Debug, Default)]
pub struct Fetched {
    pub rows: Vec<Row>,
    pub positions: Vec<Vec<RowPosition>>,
}

/// What a cursor has still to read.
#[derive(Debug, Default)]
pub enum Rest {
    #[default]
    Nothing,
    /// Kept when it has ended too: until the cursor is closed, its tables are in use ([`crate::in_use`]).
    Query(Unfetched),
    /// The query failed, or is running (PG `PORTAL_FAILED`, `PORTAL_ACTIVE`).
    Unusable,
}

impl Rest {
    pub fn new(query: Option<Unfetched>) -> Rest {
        query.map_or(Rest::Nothing, Rest::Query)
    }

    /// All rows have been read.
    pub fn has_ended(&self) -> bool {
        match self {
            Rest::Nothing => true,
            Rest::Query(query) => query.stream.is_done(),
            Rest::Unusable => false,
        }
    }

    /// Read the next `n` rows of cursor `name`. While its query runs, and for good if it fails, the cursor
    /// cannot be used, not even to read nothing.
    pub fn read(rest: &RefCell<Rest>, cx: &mut ExecContext, name: &str, n: usize) -> Result<Fetched> {
        match rest.replace(Rest::Unusable) {
            Rest::Nothing => {
                rest.replace(Rest::Nothing);
                Ok(Fetched::default())
            }
            Rest::Unusable => {
                Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("portal \"{name}\" cannot be run")))
            }
            Rest::Query(mut query) => {
                let fetched = if n == 0 { Fetched::default() } else { query.next(cx, n)? };
                rest.replace(Rest::Query(query));
                Ok(fetched)
            }
        }
    }
}

/// Run the query of cursor `name` as far as `fetch(dir, count)` reads it. Call before [`Portal::fetch`].
pub fn advance(cx: &mut ExecContext, name: &str, dir: Direction, count: i64) -> Result<()> {
    let (pid, txn_id) = (cx.se.services.backend_pid(), cx.txn.txn_id());
    // The query may use other cursors, so it runs outside the registry.
    let (rest, n) = with_portal(pid, txn_id, name, |p| Ok((Rc::clone(&p.rest), p.reach(dir, count).saturating_sub(p.rows.len()))))?;
    let fetched = Rest::read(&rest, cx, name, n)?;
    if fetched.rows.is_empty() {
        return Ok(());
    }
    with_portal(pid, txn_id, name, |p| {
        p.rows.extend(fetched.rows);
        Rc::make_mut(&mut p.positions).0.extend(fetched.positions);
        Ok(())
    })
}

/// Before a procedure ends its transaction: read the rest of the cursors its loops are reading, which go on
/// in the next one (PG `HoldPinnedPortals`).
pub(crate) fn hold_pinned(cx: &mut ExecContext) -> Result<()> {
    let (pid, txn_id) = (cx.se.services.backend_pid(), cx.txn.txn_id());
    prune(pid, txn_id);
    let pinned = |(at, name): &(i32, String), p: &Portal| (*at == pid && p.pinned && !p.held).then(|| name.clone());
    let mut names: Vec<String> = REGISTRY.with(|r| r.borrow().iter().filter_map(|(key, p)| pinned(key, p)).collect());
    names.sort_unstable();
    for name in names {
        advance(cx, &name, Direction::Forward, ALL)?;
        with_portal(pid, txn_id, &name, |p| {
            p.held = true;
            p.rest.replace(Rest::Nothing);
            Ok(())
        })?;
    }
    Ok(())
}

/// The table rows behind each row of a cursor, for `WHERE CURRENT OF`: entry 0 is the state before
/// the first row and names the tables alone. Empty when the cursor's query is not a plain SELECT.
#[derive(Clone, Debug, Default)]
pub struct CursorPositions(pub Vec<Vec<RowPosition>>);

/// Where a cursor kept by the session (SQL `DECLARE`) stands.
#[derive(Debug, Default)]
pub struct CursorPlace {
    pub positions: RefCell<CursorPositions>,
    /// As [`Portal::cur`].
    pub cur: Cell<usize>,
    /// WITH HOLD, and its transaction has committed.
    pub held: Cell<bool>,
}

thread_local! {
    static PLACES: RefCell<HashMap<(i32, String), Weak<CursorPlace>>> = RefCell::new(HashMap::new());
}

/// Let `WHERE CURRENT OF name` find a cursor the session keeps, for as long as `place` lives.
pub fn share_place(pid: i32, name: &str, place: &Rc<CursorPlace>) {
    PLACES.with(|p| {
        let mut places = p.borrow_mut();
        places.retain(|_, place| place.strong_count() > 0);
        places.insert((pid, name.to_string()), Rc::downgrade(place));
    });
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
    let (pid, txn_id) = (ex.cx.se.services.backend_pid(), ex.cx.txn.txn_id());
    if exists(pid, txn_id, &name) {
        return with_portal(pid, txn_id, &name, |p| match p.held {
            true => Err(held_over(&name)),
            false => p.positions.row_of(&name, p.cur, table, &table_name),
        });
    }
    let place = PLACES.with(|p| p.borrow().get(&(pid, name.clone())).and_then(Weak::upgrade));
    let place = place.ok_or_else(|| missing(&name))?;
    if place.held.get() {
        return Err(held_over(&name));
    }
    place.positions.borrow().row_of(&name, place.cur.get(), table, &table_name)
}

fn held_over(name: &str) -> PgError {
    cursor_state(format!("cursor \"{name}\" is held from a previous transaction"))
}

fn cursor_state(message: String) -> PgError {
    PgError::new(SqlState::INVALID_CURSOR_STATE, message)
}

impl CursorPositions {
    fn row_of(&self, name: &str, cur: usize, table: Oid, table_name: &str) -> Result<Option<u64>> {
        let Some(tables) = self.0.first() else {
            return Err(cursor_state(format!("cursor \"{name}\" is not a SELECT query")));
        };
        // With a locking clause only the rows it locked count.
        let locking = tables.iter().any(|p| p.locked);
        let of_table = |p: &&RowPosition| p.table == table && p.locked == locking;
        match (tables.iter().filter(of_table).count(), locking) {
            (1, _) => {}
            (0, true) => {
                return Err(cursor_state(format!("cursor \"{name}\" does not have a FOR UPDATE/SHARE reference to table \"{table_name}\"")));
            }
            (_, true) => {
                return Err(cursor_state(format!("cursor \"{name}\" has multiple FOR UPDATE/SHARE references to table \"{table_name}\"")));
            }
            (_, false) => {
                return Err(cursor_state(format!("cursor \"{name}\" is not a simply updatable scan of table \"{table_name}\"")));
            }
        }
        match self.0.get(cur) {
            Some(row) if cur > 0 => Ok(row.iter().find(of_table).and_then(|p| p.rowid)),
            _ => Err(cursor_state(format!("cursor \"{name}\" is not positioned on a row"))),
        }
    }
}

impl Portal {
    pub fn new(name: &str, columns: Vec<ColumnDesc>, rows: Vec<Vec<Datum>>, txn_id: u64) -> Portal {
        Portal {
            name: name.to_string(),
            columns,
            rows,
            cur: 0,
            no_scroll: false,
            scroll: false,
            held: false,
            pinned: false,
            binary: false,
            txn_id,
            serial: 0,
            statement: String::new(),
            creation_ms: 0,
            positions: Rc::default(),
            rest: Rc::default(),
        }
    }

    fn len(&self) -> usize {
        self.rows.len()
    }
    fn at_start(&self) -> bool {
        self.cur == 0
    }
    fn at_end(&self) -> bool {
        self.cur > self.len()
    }
    /// PG `portalPos`: rows fetched up to the current position.
    fn portal_pos(&self) -> usize {
        self.cur.min(self.len())
    }

    /// The last row `fetch(dir, count)` looks at.
    fn reach(&self, dir: Direction, count: i64) -> usize {
        let rows = |n: i64| usize::try_from(n).unwrap_or(usize::MAX);
        match dir {
            Direction::Forward | Direction::Relative if count > 0 => rows(count).saturating_add(self.cur),
            Direction::Backward if count < 0 => rows(count.saturating_neg()).saturating_add(self.cur),
            Direction::Absolute if count > 0 => rows(count),
            // From the end.
            Direction::Absolute if count < 0 => usize::MAX,
            _ => 0,
        }
    }

    /// PG `PortalRunSelect`.
    fn run_select(&mut self, forward: bool, count: i64, out: &mut Option<Vec<Vec<Datum>>>) -> Result<u64> {
        if forward {
            if self.at_end() || count <= 0 {
                return Ok(0);
            }
            let avail = self.len() - self.cur;
            let n = if count == ALL { avail } else { (count as usize).min(avail) };
            if let Some(o) = out.as_mut() {
                o.extend(self.rows[self.cur..self.cur + n].iter().cloned());
            }
            self.cur += n;
            if count == ALL || (n as i64) < count {
                self.cur = self.len() + 1;
            }
            Ok(n as u64)
        } else {
            if self.no_scroll {
                return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "cursor can only scan forward")
                    .with_hint("Declare it with SCROLL option to enable backward scan."));
            }
            if self.at_start() || count <= 0 {
                return Ok(0);
            }
            let avail = self.cur - 1;
            let n = if count == ALL { avail } else { (count as usize).min(avail) };
            for i in 0..n {
                let row_idx = self.cur - 1 - i; // 1-based row
                if let Some(o) = out.as_mut() {
                    o.push(self.rows[row_idx - 1].clone());
                }
            }
            self.cur -= n;
            if count == ALL || (n as i64) < count {
                self.cur = 0;
            }
            Ok(n as u64)
        }
    }

    fn rewind(&mut self) -> Result<()> {
        if self.at_start() && !self.at_end() {
            return Ok(());
        }
        if self.no_scroll {
            return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "cursor can only scan forward")
                .with_hint("Declare it with SCROLL option to enable backward scan."));
        }
        self.cur = 0;
        Ok(())
    }

    /// PG `DoPortalRunFetch`. `fetch_rows` = the rows are wanted (FETCH) or not (MOVE). Returns the rows
    /// (empty for MOVE) and the processed count.
    pub fn fetch(&mut self, dir: Direction, count: i64, fetch_rows: bool) -> Result<(Vec<Vec<Datum>>, u64)> {
        let mut out: Option<Vec<Vec<Datum>>> = if fetch_rows { Some(Vec::new()) } else { None };
        let mut none: Option<Vec<Vec<Datum>>> = None;
        let mut dir = dir;
        let mut count = count;
        match dir {
            Direction::Forward => {
                if count < 0 {
                    dir = Direction::Backward;
                    count = -count;
                }
            }
            Direction::Backward => {
                if count < 0 {
                    dir = Direction::Forward;
                    count = -count;
                }
            }
            Direction::Absolute => {
                if count > 0 {
                    let pos = self.portal_pos() as i64;
                    if count - 1 <= pos / 2 {
                        self.rewind()?;
                        if count > 1 {
                            self.run_select(true, count - 1, &mut none)?;
                        }
                    } else {
                        let mut p = pos;
                        if self.at_end() {
                            p += 1;
                        }
                        if count <= p {
                            self.run_select(false, p - count + 1, &mut none)?;
                        } else if count > p + 1 {
                            self.run_select(true, count - p - 1, &mut none)?;
                        }
                    }
                    let n = self.run_select(true, 1, &mut out)?;
                    return Ok((out.unwrap_or_default(), n));
                } else if count < 0 {
                    self.run_select(true, ALL, &mut none)?;
                    if count < -1 {
                        self.run_select(false, -count - 1, &mut none)?;
                    }
                    let n = self.run_select(false, 1, &mut out)?;
                    return Ok((out.unwrap_or_default(), n));
                } else {
                    self.rewind()?;
                    return Ok((Vec::new(), 0));
                }
            }
            Direction::Relative => {
                if count > 0 {
                    if count > 1 {
                        self.run_select(true, count - 1, &mut none)?;
                    }
                    let n = self.run_select(true, 1, &mut out)?;
                    return Ok((out.unwrap_or_default(), n));
                } else if count < 0 {
                    if count < -1 {
                        self.run_select(false, -count - 1, &mut none)?;
                    }
                    let n = self.run_select(false, 1, &mut out)?;
                    return Ok((out.unwrap_or_default(), n));
                }
                dir = Direction::Forward;
            }
        }
        let mut forward = dir == Direction::Forward;
        if count == 0 {
            let on_row = !self.at_start() && !self.at_end();
            if !fetch_rows {
                return Ok((Vec::new(), on_row as u64));
            }
            if on_row {
                self.run_select(false, 1, &mut none)?;
                count = 1;
                forward = true;
            }
        }
        if !forward && count == ALL && !fetch_rows {
            let mut result = self.portal_pos() as u64;
            if result > 0 && !self.at_end() {
                result -= 1;
            }
            self.rewind()?;
            return Ok((Vec::new(), result));
        }
        let n = self.run_select(forward, count, &mut out)?;
        Ok((out.unwrap_or_default(), n))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
    Absolute,
    Relative,
}

thread_local! {
    static REGISTRY: RefCell<HashMap<(i32, String), Portal>> = RefCell::new(HashMap::new());
    static OPENED: Cell<u64> = const { Cell::new(0) };
    static UNNAMED: RefCell<HashMap<i32, u32>> = RefCell::new(HashMap::new());
}

/// Drop the cursors of `pid` that do not survive into transaction `txn_id`.
fn prune(pid: i32, txn_id: u64) {
    REGISTRY.with(|r| {
        r.borrow_mut().retain(|(p, _), portal| *p != pid || portal.held || portal.txn_id == txn_id);
    });
}

/// Is cursor `name` open?
pub fn exists(pid: i32, txn_id: u64, name: &str) -> bool {
    prune(pid, txn_id);
    REGISTRY.with(|r| r.borrow().contains_key(&(pid, name.to_string())))
}

/// Register a new cursor; `in_use_msg` = PL/pgSQL wording (`already in use`) else SQL (`already exists`).
pub fn open(pid: i32, txn_id: u64, mut portal: Portal, in_use_msg: bool) -> Result<()> {
    prune(pid, txn_id);
    REGISTRY.with(|r| {
        let mut m = r.borrow_mut();
        let key = (pid, portal.name.clone());
        if m.contains_key(&key) {
            let msg = if in_use_msg {
                format!("cursor \"{}\" already in use", portal.name)
            } else {
                format!("cursor \"{}\" already exists", portal.name)
            };
            return Err(PgError::new(SqlState::from_code("42P03").unwrap_or(SqlState::DUPLICATE_OBJECT), msg));
        }
        portal.serial = OPENED.with(|n| {
            n.set(n.get() + 1);
            n.get()
        });
        m.insert(key, portal);
        Ok(())
    })
}

pub fn missing(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_CURSOR_NAME, format!("cursor \"{name}\" does not exist"))
}

/// Run `f` on cursor `name` (34000 when it does not exist).
pub fn with_portal<T>(pid: i32, txn_id: u64, name: &str, f: impl FnOnce(&mut Portal) -> Result<T>) -> Result<T> {
    prune(pid, txn_id);
    REGISTRY.with(|r| {
        let mut m = r.borrow_mut();
        match m.get_mut(&(pid, name.to_string())) {
            Some(p) => f(p),
            None => Err(missing(name)),
        }
    })
}

/// Close cursor `name`; false when it does not exist.
pub fn close(pid: i32, txn_id: u64, name: &str) -> bool {
    prune(pid, txn_id);
    REGISTRY.with(|r| r.borrow_mut().remove(&(pid, name.to_string())).is_some())
}

/// `CLOSE ALL`.
pub fn close_all(pid: i32) {
    REGISTRY.with(|r| r.borrow_mut().retain(|(p, _), _| *p != pid));
}

/// The transaction of `pid` ends: only cursors that are held stay open.
pub fn end_transaction(pid: i32) {
    REGISTRY.with(|r| r.borrow_mut().retain(|(p, _), portal| *p != pid || portal.held));
}

/// The last cursor opened so far, for [`unwind`].
pub fn mark() -> u64 {
    OPENED.with(Cell::get)
}

/// A subtransaction that began at `mark` has rolled back: the cursors opened in it are gone.
pub fn unwind(pid: i32, mark: u64) {
    REGISTRY.with(|r| r.borrow_mut().retain(|(p, _), portal| *p != pid || portal.serial <= mark));
}

/// Next `<unnamed portal N>` name of this backend.
pub fn unnamed_name(pid: i32, txn_id: u64) -> String {
    loop {
        let n = UNNAMED.with(|u| {
            let mut m = u.borrow_mut();
            let e = m.entry(pid).or_insert(0);
            *e += 1;
            *e
        });
        let name = format!("<unnamed portal {n}>");
        if !exists(pid, txn_id, &name) {
            return name;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn portal(n: usize) -> Portal {
        Portal::new("c", Vec::new(), (1..=n as i32).map(|i| vec![Datum::Int4(i)]).collect(), 1)
    }

    fn vals(rows: &[Vec<Datum>]) -> Vec<i32> {
        rows.iter().map(|r| r[0].as_i32().unwrap_or(-1)).collect()
    }

    #[test]
    fn forward_backward_and_absolute() {
        let mut p = portal(5);
        let (r, _) = p.fetch(Direction::Forward, 2, true).expect("fetch 2");
        assert_eq!(vals(&r), vec![1, 2]);
        let (r, _) = p.fetch(Direction::Backward, 1, true).expect("prior");
        assert_eq!(vals(&r), vec![1]);
        let (r, _) = p.fetch(Direction::Absolute, -1, true).expect("last");
        assert_eq!(vals(&r), vec![5]);
        let (r, _) = p.fetch(Direction::Forward, 1, true).expect("next at end");
        assert!(r.is_empty());
        let (r, _) = p.fetch(Direction::Backward, 1, true).expect("prior from end");
        assert_eq!(vals(&r), vec![5]);
        let (r, _) = p.fetch(Direction::Relative, 0, true).expect("relative 0");
        assert_eq!(vals(&r), vec![5]);
        let (r, _) = p.fetch(Direction::Absolute, 2, true).expect("absolute 2");
        assert_eq!(vals(&r), vec![2]);
    }

    #[test]
    fn no_scroll_rejects_backward() {
        let mut p = portal(3);
        p.no_scroll = true;
        p.fetch(Direction::Forward, 1, true).expect("next");
        assert!(p.fetch(Direction::Backward, 1, true).is_err());
    }

    #[test]
    fn move_counts() {
        let mut p = portal(3);
        let (_, n) = p.fetch(Direction::Forward, ALL, false).expect("move all");
        assert_eq!(n, 3);
        let (_, n) = p.fetch(Direction::Backward, ALL, false).expect("move backward all");
        assert_eq!(n, 3);
    }
}
