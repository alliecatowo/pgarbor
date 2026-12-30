//! PL/pgSQL cursors: OPEN / FETCH / MOVE / CLOSE and FOR over a bound cursor (PG `exec_stmt_open`,
//! `exec_stmt_fetch`, `exec_stmt_close`, `exec_stmt_forc`) over [`crate::cursors`] portals.
use pgarbor_types::text::format::quote_identifier;
use std::cell::{Cell, RefCell};

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::BoundStatement;
use pgarbor_sql::plpgsql::{FetchDirection, PlQuery, PlSql, PlStmt, PlTarget};
use pgarbor_types::{oids, Datum, TypeId};

use super::state::{Flow, Interp, VarRef};
use super::stmt::modifies;
use crate::context::ExecContext;
use crate::cursors::{self, Direction, Portal};
use crate::runtime::Row;
use crate::spi::SpiResult;

pub(super) fn session(cx: &ExecContext) -> crate::context::SessionKey {
    cx.se.services.session_key()
}

/// Fetch or move a PL/pgSQL cursor. Unheld, unmasked cursors stay unmasked inside PL/pgSQL
/// (C-P1-1); held cursors (`WITH HOLD` / pinned across `COMMIT`) and cursors materialized under
/// an active masking role keep `cx.masking()` intact so `apply_result_masking` runs for the
/// fetching role and cross-role reads of masked rows remain refused with 42501.
fn fetch_plpgsql(
    cx: &mut ExecContext,
    name: &str,
    dir: Direction,
    count: i64,
    wanted: bool,
) -> Result<(Vec<Row>, u64)> {
    if cursors::is_held_or_masked(session(cx), cx.txn.txn_id(), name)? {
        cursors::fetch(cx, name, dir, count, wanted)
    } else {
        crate::spi::without_masking(cx, |cx| cursors::fetch(cx, name, dir, count, wanted))
    }
}

impl Interp {
    /// The cursor variable `name` (must be a refcursor variable).
    fn cursor_var(&self, name: &str) -> Result<usize> {
        let block_qualified = || self.resolve(&name.split('.').map(str::to_string).collect::<Vec<_>>());
        match self.resolve(&[name.to_string()]).or_else(block_qualified) {
            Some(VarRef::Var(i)) => {
                let ty = self.vars.borrow()[i].ty;
                if ty.oid != oids::REFCURSOR {
                    return Err(PgError::new(
                        SqlState::DATATYPE_MISMATCH,
                        format!("variable \"{name}\" must be of type cursor or refcursor"),
                    ));
                }
                Ok(i)
            }
            _ => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("\"{name}\" is not a known variable"))),
        }
    }

    /// Portal name held by cursor variable `idx` (`cursor variable "c" is null` when NULL).
    fn portal_name(&self, idx: usize) -> Result<String> {
        let vars = self.vars.borrow();
        match &vars[idx].value {
            Datum::Text(s) => Ok(s.clone()),
            Datum::Null => Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, format!("cursor variable \"{}\" is null", vars[idx].name))),
            other => Ok(format!("{other:?}")),
        }
    }

    /// Run a bound cursor's query with its arguments bound as variables.
    fn bound_cursor_rows(&mut self, cx: &mut ExecContext, idx: usize, args: Option<&PlSql>, observe: &dyn Fn(&BoundStatement)) -> Result<(SpiResult, Option<bool>, String)> {
        let decl = self.vars.borrow()[idx].cursor.clone().ok_or_else(|| PgError::internal("cursor variable without a query"))?;
        let cname = self.vars.borrow()[idx].name.clone();
        let given: Vec<String> = match args {
            Some(a) => split_args(&a.text),
            None => Vec::new(),
        };
        if decl.args.is_empty() && args.is_some() {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, "arguments given for cursor without arguments"));
        }
        if !decl.args.is_empty() && args.is_none() {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, "arguments required for cursor"));
        }
        // Positional or named (`name := value` / `name => value`) arguments.
        let mut values: Vec<Option<String>> = vec![None; decl.args.len()];
        // PG `read_cursor_args`: a named argument goes to its parameter, a positional one to the slot of
        // its own place in the list (so `c1(p1 := 1, 2)` gives 2 to the second parameter); a slot filled twice
        // is an error.
        for (idx, g) in given.iter().enumerate() {
            let named = g.find(":=").map(|p| (p, 2)).or_else(|| g.find("=>").map(|p| (p, 2)));
            let (k, value) = match named {
                Some((p, l)) if g[..p].trim().chars().all(|c| c.is_alphanumeric() || c == '_') => {
                    let n = g[..p].trim().to_lowercase();
                    let k = decl.args.iter().position(|(an, _)| *an == n).ok_or_else(|| {
                        PgError::new(SqlState::SYNTAX_ERROR, format!("cursor \"{cname}\" has no argument named \"{n}\""))
                    })?;
                    (k, g[p + l..].trim().to_string())
                }
                _ => (idx, g.trim().to_string()),
            };
            // Positional arguments past the last parameter are reported as too many below.
            let Some(slot) = values.get_mut(k) else { continue };
            if slot.is_some() {
                let name = decl.args[k].0.clone();
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("value for parameter \"{name}\" of cursor \"{cname}\" specified more than once"),
                ));
            }
            *slot = Some(value);
        }
        if given.len() > decl.args.len() {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("too many arguments for cursor \"{cname}\"")));
        }
        if values.iter().any(|v| v.is_none()) {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("not enough arguments for cursor \"{cname}\"")));
        }
        // PG evaluates the arguments as one select list, `expr AS param` in declaration order.
        // The argument text is trimmed, so a line comment at its end needs the line break back.
        let list: Vec<String> = values
            .iter()
            .enumerate()
            .map(|(k, v)| {
                let text = v.clone().unwrap_or_default();
                let sep = if text.contains("--") { "\n" } else { " " };
                // PG `read_cursor_args` quotes the name as an identifier.
                Ok(format!("{text}{sep}AS {}", quote_identifier(&decl.args[k].0)?))
            })
            .collect::<Result<_>>()?;
        let mut evaluated = Vec::new();
        if !list.is_empty() {
            let offset = args.map_or(0, |a| a.offset);
            let vals = self.eval_select_list(cx, &PlSql { text: list.join(", "), offset })?;
            for (k, (val, t)) in vals.into_iter().enumerate() {
                evaluated.push((decl.args[k].0.clone(), decl.args[k].1, val, t));
            }
        }
        // PG resolves the query when the cursor is declared: later declarations stay invisible.
        let hidden: Vec<(usize, Vec<(String, usize)>)> = {
            let mut scopes = self.scopes.borrow_mut();
            scopes
                .iter_mut()
                .enumerate()
                .map(|(i, sc)| {
                    let (keep, drop): (Vec<_>, Vec<_>) = sc.names.drain(..).partition(|(_, v)| *v < decl.visible_vars);
                    sc.names = keep;
                    (i, drop)
                })
                .collect()
        };
        self.push_scope(None);
        let r = (|| -> Result<SpiResult> {
            for (n, ty, val, t) in evaluated {
                let i = self.declare_var(cx, &n, ty, Datum::Null)?;
                self.assign_var(cx, i, val, t)?;
            }
            self.opening_cursor = true;
            self.run_sql(cx, &decl.query.text, decl.query.offset, &|stmt| {
                observe(stmt);
                Ok(())
            })
        })();
        self.opening_cursor = false;
        self.pop_scope();
        {
            let mut scopes = self.scopes.borrow_mut();
            for (i, drop) in hidden {
                if let Some(sc) = scopes.get_mut(i) {
                    sc.names.extend(drop);
                }
            }
        }
        Ok((r?, decl.scroll, decl.query.text.clone()))
    }

    /// Register the cursor whose query [`Self::open_query`] has just opened. Without SCROLL or NO SCROLL the plan
    /// decides which it is (PG `SPI_cursor_open_internal`).
    /// `reserved`: the serial of the placeholder that [`cursors::reserve`] listed while the query was opened.
    fn open_portal(&mut self, cx: &mut ExecContext, name: &str, rows: SpiResult, scroll: Option<bool>, text: String, reserved: Option<u64>) -> Result<()> {
        let source = cx.stmt.cursor_source.take().unwrap_or_else(|| cursors::Source::rows(rows.rows));
        let mut portal = Portal::new(name, rows.columns, source, scroll.unwrap_or(cx.stmt.cursor_backward), cx.txn.txn_id());
        portal.statement = text;
        portal.creation_ts = cx.se.statement_ts;
        let serial = match reserved {
            Some(serial) => {
                cursors::complete(session(cx), name, serial, portal)?;
                serial
            }
            None => {
                if cursors::exists(session(cx), cx.txn.txn_id(), name) {
                    return Err(cursors::already_in_use(name));
                }
                cursors::open(session(cx), portal)?
            }
        };
        self.opened_cursors.push((name.to_string(), serial));
        Ok(())
    }

    /// A FOR loop over a query (PG `exec_for_query`). Its cursor takes a name and is listed. The loop reads ahead as
    /// PostgreSQL does, but in a routine that may commit: what is still to be read then runs before the commit.
    pub(super) fn exec_for_query(&mut self, cx: &mut ExecContext, label: &Option<String>, targets: &[PlTarget], query: &PlQuery, body: &[PlStmt]) -> Result<Flow> {
        // The cursor cannot be carried across a commit unless its query is a SELECT that changes nothing (PG
        // `PORTAL_ONE_SELECT`).
        let writes = Cell::new(false);
        let (text, args) = self.query_text(cx, query)?;
        let name = cursors::unnamed_name(session(cx), cx.txn.txn_id());
        let mut portal = Portal::new(&name, Vec::new(), cursors::Source::rows(Vec::new()), false, cx.txn.txn_id());
        (portal.statement, portal.creation_ts, portal.pinned) = (text.clone(), cx.se.statement_ts, true);
        cursors::open(session(cx), portal)?;
        self.opening_cursor = true;
        let opened = self.run_query(cx, query, &text, &args, &|stmt| writes.set(modifies(stmt)), false);
        self.opening_cursor = false;
        let flow = opened.and_then(|rows| {
            self.flush_notices(cx);
            let types: Vec<TypeId> = rows.columns.iter().map(|c| c.type_id).collect();
            let names: Vec<String> = rows.columns.iter().map(|c| c.name.clone()).collect();
            let source = cx.stmt.cursor_source.take().unwrap_or_else(|| cursors::Source::rows(rows.rows));
            cursors::start(session(cx), cx.txn.txn_id(), &name, rows.columns, source)?;
            let (mut ahead, then) = if self.atomic { (10, 50) } else { (1, 1) };
            let mut read = Vec::new().into_iter();
            let mut next = |cx: &mut ExecContext| {
                if read.len() == 0 {
                    read = fetch_plpgsql(cx, &name, Direction::Forward, ahead, true)?.0.into_iter();
                    ahead = then;
                }
                Ok(read.next())
            };
            cx.stmt.writable_loops += u32::from(writes.get());
            let flow = self.loop_over(cx, super::stmt::LoopSpec { label, targets, types: &types, names: &names, body }, &mut next);
            cx.stmt.writable_loops -= u32::from(writes.get());
            flow
        });
        cursors::end_loop(session(cx), &name);
        flow
    }

    pub fn exec_open(&mut self, cx: &mut ExecContext, cursor: &str, scroll: Option<bool>, query: Option<&PlQuery>, args: Option<&PlSql>) -> Result<Flow> {
        let idx = self.cursor_var(cursor)?;
        // PG `exec_stmt_open`: a CONSTANT cursor variable that already names a portal is only read; one
        // that is NULL must be assigned the new portal's name, which a CONSTANT variable refuses.
        let unnamed = matches!(self.var_value(idx), Datum::Null);
        if let Some(var) = self.vars.borrow().get(idx).filter(|var| var.constant && unnamed) {
            return Err(PgError::new(
                SqlState::from_code("22005").unwrap_or(SqlState::SYNTAX_ERROR),
                format!("variable \"{}\" is declared CONSTANT", var.name),
            ));
        }
        let txn = cx.txn.txn_id();
        // Portal name: the variable's value, else a generated one.
        let named = match self.var_value(idx) {
            Datum::Text(s) => Some(s),
            _ => None,
        };
        if let Some(name) = named.as_ref().filter(|n| cursors::exists(session(cx), txn, n)) {
            return Err(cursors::already_in_use(name));
        }
        let key = session(cx);
        // PG makes the portal between the analysis of its query and the planning: a query that fails analysis
        // takes no `<unnamed portal N>` number.
        let name_for = || named.clone().unwrap_or_else(|| cursors::unnamed_name(key, txn));
        let (name, rows, scroll, text, reserved) = match query {
            Some(q) => {
                let listed = RefCell::new(None);
                // The cursor is listed while its query is opened (PG `PortalDefineQuery`).
                let list = |_: &BoundStatement| {
                    listed.borrow_mut().get_or_insert_with(|| {
                        let name = name_for();
                        let serial = cursors::reserve(key, txn, &name);
                        (name, serial)
                    });
                };
                self.opening_cursor = true;
                let opened = self.open_query(cx, q, &list);
                self.opening_cursor = false;
                let listed = listed.into_inner();
                // PG checks SCROLL against FOR UPDATE with the portal already there.
                let opened = opened.and_then(|opened| {
                    if let PlQuery::Static(s) = q {
                        check_scroll_for_update(scroll, &s.text)?;
                    }
                    Ok(opened)
                });
                match (opened, listed) {
                    (Ok((rows, text)), Some((name, serial))) => (name, rows, scroll, text, Some(serial?)),
                    (Ok((rows, text)), None) => (name_for(), rows, scroll, text, None),
                    (Err(error), listed) => {
                        if let Some((name, Ok(serial))) = listed {
                            cursors::drop_portal(key, &name, serial);
                        }
                        return Err(error);
                    }
                }
            }
            None => {
                let (r, s, t) = self.bound_cursor_rows(cx, idx, args, &|_| {})?;
                check_scroll_for_update(s, &t)?;
                (name_for(), r, s, t, None)
            }
        };
        self.open_portal(cx, &name, rows, scroll, text, reserved)?;
        self.vars.borrow_mut()[idx].value = Datum::Text(name);
        Ok(Flow::Normal)
    }

    pub fn exec_fetch(&mut self, cx: &mut ExecContext, cursor: &str, direction: &FetchDirection, targets: &[PlTarget], is_move: bool) -> Result<Flow> {
        let idx = self.cursor_var(cursor)?;
        let name = self.portal_name(idx)?;
        let (dir, count) = self.direction(cx, direction)?;
        let txn = cx.txn.txn_id();
        let columns = cursors::with_portal(session(cx), txn, &name, |p| Ok(p.columns.clone()))?;
        let (rows, n) = fetch_plpgsql(cx, &name, dir, count, !is_move)?;
        self.row_count = n;
        if is_move {
            self.set_found(n > 0);
            return Ok(Flow::Normal);
        }
        let types: Vec<TypeId> = columns.iter().map(|c| c.type_id).collect();
        let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
        match rows.into_iter().next() {
            Some(row) => {
                self.assign_row(cx, targets, row, &types, &names)?;
                self.set_found(true);
            }
            None => {
                self.assign_nulls(cx, targets, &types, &names)?;
                self.set_found(false);
            }
        }
        Ok(Flow::Normal)
    }

    fn direction(&mut self, cx: &mut ExecContext, d: &FetchDirection) -> Result<(Direction, i64)> {
        let mut count = |me: &mut Interp, e: &PlSql| -> Result<i64> {
            let (v, t) = me.eval_expr(cx, e, None)?;
            let v = crate::plfunc::coerce_value(cx, v, t, TypeId::INT8)?;
            match v {
                Datum::Int8(i) => Ok(i),
                _ => Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "relative or absolute cursor position is null")),
            }
        };
        Ok(match d {
            FetchDirection::Next => (Direction::Forward, 1),
            FetchDirection::Prior => (Direction::Backward, 1),
            FetchDirection::First => (Direction::Absolute, 1),
            FetchDirection::Last => (Direction::Absolute, -1),
            FetchDirection::Absolute(e) => (Direction::Absolute, count(self, e)?),
            FetchDirection::Relative(e) => (Direction::Relative, count(self, e)?),
            FetchDirection::Forward(None) => (Direction::Forward, 1),
            FetchDirection::Forward(Some(e)) => (Direction::Forward, count(self, e)?),
            FetchDirection::ForwardAll => (Direction::Forward, cursors::ALL),
            FetchDirection::Backward(None) => (Direction::Backward, 1),
            FetchDirection::Backward(Some(e)) => (Direction::Backward, count(self, e)?),
            FetchDirection::BackwardAll => (Direction::Backward, cursors::ALL),
        })
    }

    pub fn exec_close(&mut self, cx: &mut ExecContext, cursor: &str) -> Result<Flow> {
        let idx = self.cursor_var(cursor)?;
        let name = self.portal_name(idx)?;
        cursors::close(session(cx), cx.txn.txn_id(), &name)?;
        Ok(Flow::Normal)
    }

    pub fn exec_for_cursor(&mut self, cx: &mut ExecContext, label: &Option<String>, target: &str, cursor: &str, args: Option<&PlSql>, body: &[PlStmt]) -> Result<Flow> {
        let idx = self.cursor_var(cursor)?;
        let txn = cx.txn.txn_id();
        let name = match self.var_value(idx) {
            Datum::Text(s) => s,
            _ => cursors::unnamed_name(session(cx), txn),
        };
        if cursors::exists(session(cx), txn, &name) {
            return Err(cursors::already_in_use(&name));
        }
        let writes = Cell::new(false);
        let (rows, scroll, text) = self.bound_cursor_rows(cx, idx, args, &|stmt| writes.set(modifies(stmt)))?;
        let types: Vec<TypeId> = rows.columns.iter().map(|c| c.type_id).collect();
        let names: Vec<String> = rows.columns.iter().map(|c| c.name.clone()).collect();
        self.open_portal(cx, &name, rows, scroll, text, None)?;
        cursors::with_portal(session(cx), txn, &name, |p| {
            p.pinned = true;
            Ok(())
        })?;
        // The cursor variable names the portal while the loop runs.
        let unnamed = self.var_value(idx).is_null();
        if unnamed {
            self.vars.borrow_mut()[idx].value = Datum::Text(name.clone());
        }
        // The loop variable is an implicitly declared record.
        self.push_scope(None);
        let r = (|| -> Result<Flow> {
            self.declare_var(cx, target, TypeId::of(oids::RECORD), Datum::Null)?;
            let t = PlTarget { name: vec![target.to_string()], subscripts: Vec::new(), text: target.to_string(), offset: 0 };
            // One row at a time, so that `WHERE CURRENT OF` means the loop's row.
            let mut next = |cx: &mut ExecContext| {
                Ok(fetch_plpgsql(cx, &name, Direction::Forward, 1, true)?.0.pop())
            };
            cx.stmt.writable_loops += u32::from(writes.get());
            let flow = self.loop_over(cx, super::stmt::LoopSpec { label, targets: &[t], types: &types, names: &names, body }, &mut next);
            cx.stmt.writable_loops -= u32::from(writes.get());
            flow
        })();
        self.pop_scope();
        cursors::end_loop(session(cx), &name);
        if unnamed {
            self.vars.borrow_mut()[idx].value = Datum::Null;
        }
        r
    }
}

/// `SCROLL` cursors cannot use FOR UPDATE / FOR SHARE (0A000). PL/pgSQL reports every row-lock
/// strength under one message, raised by the executing SQL statement (`SQL statement "..."` context).
fn check_scroll_for_update(scroll: Option<bool>, text: &str) -> Result<()> {
    if scroll == Some(true) {
        let l = text.to_ascii_lowercase();
        if ["for update", "for no key update", "for share", "for key share"].iter().any(|kw| l.contains(kw)) {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "DECLARE SCROLL CURSOR ... FOR UPDATE/SHARE is not supported")
                .with_detail("Scrollable cursors must be READ ONLY.")
                .with_context_line(format!("SQL statement \"{}\"", text.trim())));
        }
    }
    Ok(())
}

/// Split a comma-separated argument list at depth 0 (quotes respected).
pub fn split_args(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    let mut in_str = false;
    for c in text.chars() {
        match c {
            '\'' => {
                in_str = !in_str;
                cur.push(c);
            }
            '(' | '[' if !in_str => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' if !in_str => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth == 0 && !in_str => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{MaskConfig, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
    use pgarbor_types::IoConfig;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn fetch_plpgsql_masks_held_unmasked_cursor_and_keeps_unheld_rows_unmasked() -> Result<()> {
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(99u128);
        let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut txn = MemTxn::new();
        txn.kv = kv;
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let key = session(&cx);
        let txn_id = cx.txn.txn_id();

        crate::spi::run_text(&mut cx, "CREATE TABLE pl_pii (email text); INSERT INTO pl_pii VALUES ('secret@x.com');", &[], &[])?;
        let stmts = crate::spi::parse("SELECT email FROM pl_pii")?;
        let bound = crate::spi::bind(&mut cx, &stmts[0], &[], None)?;
        let plan = crate::spi::plan(&mut cx, &bound.statement, &[])?.expect("plan");

        let mut reg = MaskRegistry::new();
        reg.register(
            MaskPolicy::new("public", "pl_pii", "email", MaskRule::Redact)
                .with_exempt_role("auditor"),
        );
        cx.stmt.masking = Some(Rc::new(MaskConfig {
            registry: reg,
            role: "viewer".into(),
            branch: "main".into(),
            salt: b"salt".to_vec(),
        }));

        // Unheld cursor backed by Source::rows (e.g., fallback in open_portal / exec_for_query)
        // must remain unmasked inside PL/pgSQL.
        let unheld = "c_pl_unheld";
        cursors::end_loop(key, unheld);
        let portal_u = Portal::new(
            unheld,
            plan.output.clone(),
            cursors::Source::rows(vec![vec![Datum::Text("secret@x.com".into())]]),
            true,
            txn_id,
        );
        cursors::open(key, portal_u)?;
        let (rows_u, _) = fetch_plpgsql(&mut cx, unheld, Direction::Forward, 1, true)?;
        assert_eq!(rows_u, vec![vec![Datum::Text("secret@x.com".into())]]);
        cursors::close(key, txn_id, unheld)?;

        // Held cursor materialized with masked_for = None (e.g., opened by auditor and committed)
        // must run apply_result_masking when fetched by viewer in PL/pgSQL.
        let held = "c_pl_held";
        cursors::end_loop(key, held);
        let mut portal_h = Portal::new(
            held,
            plan.output.clone(),
            cursors::Source::rows(vec![vec![Datum::Text("secret@x.com".into())]]),
            true,
            txn_id,
        );
        portal_h.holdable = true;
        cursors::open(key, portal_h)?;
        cursors::hold_declared(&mut cx)?;
        let (rows_h, _) = fetch_plpgsql(&mut cx, held, Direction::Forward, 1, true)?;
        assert_eq!(rows_h, vec![vec![Datum::Text("[REDACTED]".into())]]);
        cursors::close(key, txn_id, held)?;
        Ok(())
    }
}
