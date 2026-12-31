//! WITH clauses: non-recursive, recursive, data-modifying CTEs (SQL-46).
//! PG references: `parse_cte.c` (`transformWithClause`, `analyzeCTE`, `checkWellFormedRecursion`),
//! `parse_clause.c` (`transformRangeTableRef` for CTE references), `analyze.c`.
//!
//! ## Visibility rules
//! * Names are visible to later CTEs of the same `WITH` and to the main query; with `WITH RECURSIVE`
//!   a CTE is visible to itself and (in order of appearance after dependency sorting) to all
//!   siblings; without RECURSIVE it is not visible to itself (a self reference then resolves to a
//!   table of that name, or fails with 42P01).
//! * Duplicate names in one WITH: 42712 `WITH query name "x" specified more than once`.
//! * Inner WITH shadows outer ones; CTE names shadow tables in FROM (`schema.x` is never a CTE).
//! * `CteFrame::entries` is pushed on `Binder::cte_frames` before binding the bodies so references
//!   resolve through [`find_cte`], which returns `RangeKind::Cte { cte_index, levels_up, .. }` data.
//!
//! ## Recursive CTEs
//! Shape required: `non_recursive_term UNION [ALL] recursive_term`. Errors (all 42P19 except where
//! noted): `recursive query "x" does not have the form non-recursive-term UNION [ALL] recursive-term`;
//! self reference in the non-recursive term -> `recursive reference to query "x" must not appear
//! within its non-recursive term` (42P19); in a subquery/outer join right side/EXCEPT/aggregate ->
//! the matching `recursive reference to query "x" must not appear within ...` messages
//! (`checkWellFormedRecursion`); more than one self reference -> `recursive reference to query "x"
//! must not appear more than once`; column types of the two terms must match after coercion
//! (42804 `recursive query "x" column 1 has type integer in non-recursive term but type numeric
//! overall` + HINT `Cast the output of the non-recursive term to the correct type.`).
//! The bound CTE has `recursive = true`; its body is `SetOp(Union)` with the non-recursive term
//! first. The self reference binds as `RangeKind::Cte { recursive_self: true }` with the columns
//! of the non-recursive term.
//!
//! ## Data-modifying CTEs
//! `WITH t AS (INSERT/UPDATE/DELETE ... RETURNING ...)` -> `CteBody::Modify(BoundStatement)`;
//! allowed only at the top level of the statement (inner WITH: 0A000 `WITH clause containing a
//! data-modifying statement must be at the top level`); without RETURNING the CTE has no columns
//! and cannot be referenced (`WITH query "x" does not have a RETURNING clause`, 0A000 as in PG's
//! `parse_relation.c`). `MATERIALIZED` / `NOT MATERIALIZED` hints are recorded; `SEARCH`/`CYCLE`
//! clauses are rejected by the parser layer (sqlparser 0.63 has no such fields on `Cte`).
//!
//! ## Implementation notes
//! * Where a recursive query may name itself is checked on the parsed query (`cte_recursion`).
//! * RECURSIVE siblings: a reference to a sibling that is not analyzed yet makes `find_cte` report
//!   the dependency through the scratch key `cte.need`; `bind_with` then moves that sibling in front
//!   of the current item and binds again (a cycle is 0A000 `mutual recursion between WITH items is
//!   not implemented`). Bindings made by a failed attempt are rolled back with [`Mark`].
//! * `CteRef::levels_up` counts WITH frames (WITH-owning query levels), not query scopes.
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{Cte, LimitClause, OrderByKind, Query, SetExpr, With};

use super::context::Binder;
use super::cte_search;

use crate::diag;
#[cfg(test)]
use crate::ir::CteBody;
use crate::ir::{BoundCte, BoundQuery, OutputColumn, TargetEntry};

/// One visible CTE.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CteEntry {
    pub name: String,
    /// Output columns once analyzed (after the column alias list); empty while the body is being
    /// analyzed for a not-yet-typed recursive reference (then `recursive_columns` is used).
    pub columns: Vec<OutputColumn>,
    /// Collation of each column (0: none known).
    pub collations: Vec<pgarbor_common::Oid>,
    /// Index in the owning query's `BoundQuery::ctes` / `BoundInsert::ctes`.
    pub index: u32,
    pub recursive: bool,
    /// Currently inside the body of this CTE (self reference allowed iff `recursive`).
    pub in_progress: bool,
    /// Data-modifying CTE without RETURNING: cannot be referenced.
    pub no_returning: bool,
    /// References seen so far (incremented by `find_cte`); copied into `BoundCte::ref_count`.
    pub ref_count: u32,
    /// The fields of its `record` columns, by column position (`binder::record_fields`).
    pub record_fields: Vec<(usize, super::record_fields::Fields)>,
    /// Bound body of a finished non-recursive query item (PG `ctequery`): field selection on a
    /// record column of the item reads the `ROW(..)` it returns. `None` while analyzed and for
    /// recursive and data-modifying items.
    pub body: Option<std::sync::Arc<BoundQuery>>,
}

/// The CTEs of one WITH clause (one frame per `bind_with` call; innermost last on the Binder).
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CteFrame {
    pub entries: Vec<CteEntry>,
    /// Every item name of the WITH clause, in written order (PG `p_future_ctes` source). Items past
    /// `entries.len()` are not visible yet.
    pub names: Vec<String>,
    /// Index in `Binder::scopes` of the query that owns the clause.
    pub scope: usize,
}

/// PG `p_future_ctes`: `name` is a WITH item of an enclosing clause that is not visible yet (written
/// later, or the item being analyzed in a non-recursive list). Used for the forward-reference hint.
pub fn is_future_cte(b: &Binder, name: &str) -> bool {
    b.cte_frames.iter().any(|f| f.names.iter().skip(f.entries.len()).any(|n| n == name))
}

/// Result of resolving a name against the CTE frames.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct CteRef {
    pub cte_index: u32,
    /// How many WITH-owning query levels out the CTE lives (0 = the query being bound or its own WITH).
    pub levels_up: u32,
    pub recursive_self: bool,
    pub columns: Vec<OutputColumn>,
    pub collations: Vec<pgarbor_common::Oid>,
    /// Index of the owning frame in `Binder::cte_frames` (amendment p22-cte-frame-index).
    pub frame: usize,
}

/// `CteEntry::index` of a RECURSIVE WITH item that has not been analyzed yet.
const PENDING: u32 = u32::MAX;
/// Scratch keys (per statement). Values are decimal numbers, or `-` for "none".
const KEY_DEF_POS: &str = "cte.def_pos";
/// `"<frame>:<entry>"`: a sibling that the analysis needs first (set by `find_cte`).
const KEY_NEED: &str = "cte.need";
/// The frame and entry of the modifying item being bound, with its definition position.
const KEY_MODIFYING: &str = "cte.modifying";

/// Outcome of one attempt to analyze every item of a WITH clause.
enum Attempt {
    Fail(PgError),
    Need { current: usize, needed: usize },
}

/// Binder state to roll back when an attempt is abandoned.
struct Mark {
    scopes: usize,
    depth: u32,
    agg_depth: u32,
    frames: usize,
    notices: usize,
    deps: usize,
    expanding: usize,
}

fn take_mark(b: &Binder) -> Mark {
    Mark {
        scopes: b.scopes.len(),
        depth: b.depth,
        agg_depth: b.agg_depth,
        frames: b.cte_frames.len(),
        notices: b.notices.len(),
        deps: b.deps.len(),
        expanding: b.expanding_views.len(),
    }
}

fn rewind(b: &mut Binder, m: &Mark) {
    b.scopes.truncate(m.scopes);
    b.depth = m.depth;
    b.agg_depth = m.agg_depth;
    b.cte_frames.truncate(m.frames);
    b.notices.truncate(m.notices);
    b.deps.truncate(m.deps);
    b.expanding_views.truncate(m.expanding);
}

fn err_at(state: SqlState, msg: String, pos: Option<u32>) -> PgError {
    let e = PgError::new(state, msg);
    match pos {
        Some(p) => e.with_position(p),
        None => e,
    }
}

/// `"<what> is not implemented"` (0A000) at `pos`.
fn not_impl(what: &str, pos: Option<u32>) -> PgError {
    err_at(SqlState::FEATURE_NOT_SUPPORTED, format!("{what} is not implemented"), pos)
}

fn scratch_get(b: &Binder, key: &'static str) -> Option<String> {
    b.scratch.get(key).cloned()
}

fn scratch_restore(b: &mut Binder, key: &'static str, saved: Option<String>) {
    match saved {
        Some(v) => {
            b.scratch.insert(key, v);
        }
        None => {
            b.scratch.remove(key);
        }
    }
}

fn scratch_set_num(b: &mut Binder, key: &'static str, n: Option<usize>) {
    let v = match n {
        Some(x) => x.to_string(),
        None => String::from("-"),
    };
    b.scratch.insert(key, v);
}

fn scratch_num(b: &Binder, key: &'static str) -> Option<usize> {
    b.scratch.get(key).and_then(|s| s.parse::<usize>().ok())
}

/// Entries of the innermost WITH frame.
fn top_entries<'b>(b: &'b mut Binder<'_>) -> Result<&'b mut Vec<CteEntry>> {
    match b.cte_frames.last_mut() {
        Some(f) => Ok(&mut f.entries),
        None => Err(PgError::internal("cte: no WITH frame is open")),
    }
}

/// Store the final entry of item `i` (non-recursive frames append in written order).
fn publish(b: &mut Binder, i: usize, entry: CteEntry) -> Result<()> {
    let entries = top_entries(b)?;
    if i < entries.len() {
        entries[i] = entry;
        return Ok(());
    }
    if i == entries.len() {
        entries.push(entry);
        return Ok(());
    }
    Err(PgError::internal("cte: WITH item published out of order"))
}

/// Mark item `i` of the innermost frame as being analyzed (or not), and set its columns.
fn set_state(b: &mut Binder, i: usize, in_progress: bool, recursive: bool, columns: Vec<OutputColumn>) -> Result<()> {
    let entries = top_entries(b)?;
    match entries.get_mut(i) {
        Some(e) => {
            e.in_progress = in_progress;
            e.recursive = recursive;
            e.columns = columns;
            e.ref_count = 0;
            Ok(())
        }
        None => Err(PgError::internal("cte: WITH item has no frame entry")),
    }
}

fn self_ref_count(b: &mut Binder, i: usize) -> Result<u32> {
    let entries = top_entries(b)?;
    match entries.get(i) {
        Some(e) => Ok(e.ref_count),
        None => Err(PgError::internal("cte: WITH item has no frame entry")),
    }
}

fn pending_entry(name: &str) -> CteEntry {
    CteEntry {
        name: name.to_string(),
        columns: Vec::new(),
        collations: Vec::new(),
        index: PENDING,
        recursive: false,
        in_progress: false,
        no_returning: false,
        ref_count: 0,
        record_fields: Vec::new(),
        body: None,
    }
}

/// Folded names of all items; duplicates are 42712 at the later item (PG `transformWithClause`).
fn bind_names(b: &mut Binder, with: &With) -> Result<Vec<String>> {
    let mut names = Vec::with_capacity(with.cte_tables.len());
    for cte in &with.cte_tables {
        names.push(b.ident(&cte.alias.name));
    }
    for i in 0..names.len() {
        for j in (i + 1)..names.len() {
            if names[i] == names[j] {
                let pos = b.pos_span(with.cte_tables[j].alias.name.span);
                let msg = format!("WITH query name \"{}\" specified more than once", names[j]);
                return Err(err_at(SqlState::DUPLICATE_ALIAS, msg, pos));
            }
        }
    }
    Ok(names)
}

/// Column alias list of an item (`WITH x(a, b) AS ...`).
fn column_aliases(b: &mut Binder, cte: &Cte) -> Vec<String> {
    let mut out = Vec::with_capacity(cte.alias.columns.len());
    for c in &cte.alias.columns {
        out.push(b.ident(&c.name));
    }
    out
}

/// Apply the alias list to the output names. More aliases than columns: 42P10 (PG
/// `checkWellFormedRecursion` / `analyzeCTE`).
fn apply_aliases(cols: &mut [OutputColumn], aliases: &[String], name: &str, pos: Option<u32>) -> Result<()> {
    if aliases.len() > cols.len() {
        let msg = format!(
            "WITH query \"{}\" has {} columns available but {} columns specified",
            name,
            cols.len(),
            aliases.len()
        );
        return Err(err_at(SqlState::INVALID_COLUMN_REFERENCE, msg, pos));
    }
    for (col, alias) in cols.iter_mut().zip(aliases.iter()) {
        col.name = alias.clone();
    }
    Ok(())
}

fn output_columns(targets: &[TargetEntry]) -> Vec<OutputColumn> {
    targets
        .iter()
        .filter(|t| !t.junk)
        .map(|t| OutputColumn { name: t.name.clone(), ty: t.expr.ty, origin: t.origin })
        .collect()
}

/// A copy of the item's query whose body is `body` (the WITH clause is kept: both terms see it).
/// Query-level ORDER BY / LIMIT / OFFSET / FETCH / locks are not part of either term.
fn sub_query(template: &Query, body: &SetExpr) -> Query {
    let mut q = template.clone();
    q.body = Box::new(body.clone());
    q.order_by = None;
    q.limit_clause = None;
    q.fetch = None;
    q.locks = Vec::new();
    q.for_clause = None;
    q.settings = None;
    q.format_clause = None;
    q.pipe_operators = Vec::new();
    q
}

/// PG `checkWellFormedRecursion`: clauses of a recursive query that are not implemented (0A000).
fn check_recursive_clauses(b: &Binder, q: &Query) -> Result<()> {
    if let Some(order_by) = &q.order_by {
        let pos = match &order_by.kind {
            OrderByKind::Expressions(items) => items.first().and_then(|item| {
                let pos = b.pos(&item.expr);
                // A parenthesized sub-select is located at its `(`, as PG's SubLink is.
                match &item.expr {
                    sqlparser::ast::Expr::Subquery(_) => super::expr_sublink::open_paren_pos(b, pos),
                    _ => pos,
                }
            }),
            OrderByKind::All(_) => None,
        };
        return Err(not_impl("ORDER BY in a recursive query", pos));
    }
    let (offset, limit) = match &q.limit_clause {
        Some(LimitClause::LimitOffset { limit, offset, .. }) => {
            (offset.as_ref().map(|o| &o.value), limit.as_ref())
        }
        Some(LimitClause::OffsetCommaLimit { offset, limit }) => (Some(offset), Some(limit)),
        None => (None, None),
    };
    if let Some(offset) = offset {
        return Err(not_impl("OFFSET in a recursive query", b.pos(offset)));
    }
    if limit.is_some() || q.fetch.is_some() {
        return Err(not_impl("LIMIT in a recursive query", limit.and_then(|e| b.pos(e))));
    }
    if !q.locks.is_empty() {
        return Err(not_impl("FOR UPDATE/SHARE in a recursive query", None));
    }
    Ok(())
}

/// Bind a `WITH` clause: pushes a `CteFrame` on `b.cte_frames` (the caller pops it with
/// [`pop_with`] after the main body is bound), analyzes every CTE and returns the bound CTEs in written
/// order; for RECURSIVE each comes after those it reads, as PG sorts them (`TopologicalSort`). `top_level` is true when the owning
/// statement is the outermost one (data-modifying CTEs allowed). Uses `select::bind_query` for
/// query bodies and `dispatch::bind_inner_statement` for DML bodies.
pub fn bind_with(b: &mut Binder, with: &With, top_level: bool) -> Result<Vec<BoundCte>> {
    let folded = cte_search::fold(with, b.table_layout.as_ref());
    let written: &With = &folded;
    let written_names = bind_names(b, written)?;
    let n = written.cte_tables.len();
    // `(reader, read)`: found when a reader is analyzed before what it reads.
    let mut reads: Vec<(usize, usize)> = Vec::new();
    loop {
        let order = dependency_order(n, &reads).map_err(|stuck| {
            not_impl("mutual recursion between WITH items", b.pos_span(written.cte_tables[stuck].alias.name.span))
        })?;
        // Every level of nested WITH clauses is alive at once, so a copy of the clause here holds
        // the whole tree below it once per level. Copy only a list that has to be reordered.
        let reordered = (!order.iter().copied().eq(0..n)).then(|| With {
            with_token: written.with_token.clone(),
            recursive: written.recursive,
            cte_tables: order.iter().map(|&i| written.cte_tables[i].clone()).collect(),
        });
        let with = reordered.as_ref().unwrap_or(written);
        let names: Vec<String> = order.iter().map(|&i| written_names[i].clone()).collect();
        let mark = take_mark(b);
        let scope = b.scopes.len();
        b.cte_frames.push(CteFrame { names: names.clone(), scope, ..CteFrame::default() });
        let frame = b.cte_frames.len() - 1;
        if with.recursive
            && let Some(f) = b.cte_frames.last_mut() {
                for name in &names {
                    f.entries.push(pending_entry(name));
                }
            }
        match analyze_all(b, with, top_level, &names, frame) {
            Ok(bound) => return Ok(bound),
            Err(Attempt::Fail(e)) => {
                rewind(b, &mark);
                return Err(e);
            }
            Err(Attempt::Need { current, needed }) => {
                rewind(b, &mark);
                let found = (order[current], order[needed]);
                if reads.contains(&found) {
                    return Err(PgError::internal("cte: cannot order WITH items"));
                }
                reads.push(found);
            }
        }
    }
}

/// Remove the frame pushed by `bind_with` and compute each bound CTE's `ref_count`
/// (from `CteEntry::ref_count`; `materialized` hint semantics are the planner's).
///
/// The frame is dropped here. `ref_count` values in the `BoundCte`s returned by `bind_with` are
/// 0: references come from the main body, which is bound after `bind_with` returns, and this
/// function cannot reach the caller's vector. The caller must copy `CteEntry::ref_count` of
/// `b.cte_frames.last()` into `BoundCte::ref_count` before calling `pop_with`.
pub fn pop_with(b: &mut Binder) {
    b.cte_frames.pop();
}

/// The frame and the entry of the visible CTE `name`, innermost frame first.
pub(super) fn visible_cte(b: &Binder, name: &str) -> Option<(usize, usize)> {
    let frames = b.cte_frames.iter().enumerate().rev();
    frames.into_iter().find_map(|(f, frame)| Some((f, frame.entries.iter().position(|en| en.name == name)?)))
}

/// Resolve an unqualified relation name against the visible CTEs (innermost frame first).
/// Returns `None` if no CTE has that name. A hit increments `CteEntry::ref_count` (the final count goes into `BoundCte::ref_count`). Errors: 0A000 for a
/// data-modifying CTE without RETURNING; 42P19-family for illegal recursive references (checked here
/// while the item's body is analyzed, see the module notes).
pub fn find_cte(b: &mut Binder, name: &str, pos: Option<u32>) -> Result<Option<CteRef>> {
    let nframes = b.cte_frames.len();
    let Some((f, e)) = visible_cte(b, name) else { return Ok(None) };
    let levels_up = (nframes - 1 - f) as u32;
    b.cte_uses.push((b.cte_frames[f].scope, name.to_string()));
    let (in_progress, recursive, pending) = {
        let en = &b.cte_frames[f].entries[e];
        (en.in_progress, en.recursive, en.index == PENDING)
    };
    if pending && !in_progress {
        // A RECURSIVE sibling that is not analyzed yet: ask `bind_with` to analyze it first.
        b.scratch.insert(KEY_NEED, format!("{f}:{e}"));
        return Err(PgError::internal("cte: WITH item referenced before it is analyzed"));
    }
    if in_progress {
        if !recursive {
            // PG checkWellFormedRecursion rejects a modifying body only when it
            // references its own CTE. DML target names are resolved separately.
            if let Some(def) = b.scratch.get(KEY_MODIFYING)
                .and_then(|active| active.strip_prefix(&format!("{f}:{e}:")))
            {
                let def_pos = def.parse::<u32>().ok().filter(|&p| p != 0);
                return Err(recursive_modification(name, def_pos));
            }
            let msg = format!("recursive reference to query \"{name}\" must not appear within its non-recursive term");
            return Err(diag::invalid_recursion(msg, pos));
        }
        if b.cte_frames[f].entries[e].columns.is_empty() {
            let def = scratch_num(b, KEY_DEF_POS).map(|p| p as u32);
            let msg = format!(
                "recursive query \"{name}\" does not have the form non-recursive-term UNION [ALL] recursive-term"
            );
            return Err(diag::invalid_recursion(msg, def));
        }
        let en = &mut b.cte_frames[f].entries[e];
        en.ref_count += 1;
        return Ok(Some(CteRef {
            cte_index: e as u32,
            levels_up,
            recursive_self: true,
            columns: en.columns.clone(),
            collations: en.collations.clone(),
            frame: f,
        }));
    }
    let en = &mut b.cte_frames[f].entries[e];
    if en.no_returning {
        let msg = format!("WITH query \"{name}\" does not have a RETURNING clause");
        return Err(err_at(SqlState::FEATURE_NOT_SUPPORTED, msg, pos));
    }
    en.ref_count += 1;
    Ok(Some(CteRef {
        cte_index: e as u32,
        levels_up,
        recursive_self: false,
        columns: en.columns.clone(),
            collations: en.collations.clone(),
            frame: f,
    }))
}

#[path = "cte_analyze.rs"]
mod analyze;
use analyze::{analyze_all, dependency_order, recursive_modification};

#[cfg(test)]
#[path = "cte_tests.rs"]
mod tests;
