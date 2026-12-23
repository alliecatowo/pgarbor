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
//! * The binder works on sqlparser's AST without the `visitor` feature, so there is no generic
//!   AST walk. The checks run during binding, with state kept on the `CteEntry` while its body is
//!   analyzed (`in_progress`, `recursive`, `columns`, `ref_count`, `index == PENDING`):
//!   - non-recursive term: a reference while `in_progress && !recursive` -> 42P19 (`find_cte`);
//!   - the top level of a RECURSIVE item must be `UNION`, else a reference is the 42P19 form error;
//!   - a second reference -> `must not appear more than once` (`find_cte`);
//!   - the context of the one remaining reference is checked on the bound recursive term
//!     ([`check_rt_context`]): sublinks and nested WITH bodies are "within a subquery", derived
//!     tables keep their context, INTERSECT/EXCEPT operands and the nullable side of an outer join
//!     have their own messages, and aggregates in a level that reads the reference are 42P19.
//!     The position comes from the reference recorded by `find_cte`.
//! * RECURSIVE siblings: a reference to a sibling that is not analyzed yet makes `find_cte` report
//!   the dependency through the scratch key `cte.need`; `bind_with` then moves that sibling in front
//!   of the current item and binds again (a cycle is 0A000 `mutual recursion between WITH items is
//!   not implemented`). Bindings made by a failed attempt are rolled back with [`Mark`].
//! * `CteRef::levels_up` counts WITH frames (WITH-owning query levels), not query scopes.
use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::ast::{
    Cte, CteAsMaterialized, FromTable, LimitClause, ObjectName, Query, SetExpr, SetOperator,
    SetQuantifier, Statement, TableObject, With,
};

use super::context::Binder;
use super::cte_search;
use super::dispatch;
use super::select;
use super::setop;
use pgarbor_types::{oids, TypeId};

use crate::diag;
use crate::ir::{
    BoundCte, BoundExpr, BoundQuery, BoundSelect, BoundStatement, CteBody, ExprKind, FromItem, JoinKind, OutputColumn,
    QueryBody, RangeEntry, RangeKind, SetOpKind, TargetEntry,
};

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
}

/// The CTEs of one WITH clause (one frame per `bind_with` call; innermost last on the Binder).
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CteFrame {
    pub entries: Vec<CteEntry>,
    /// Every item name of the WITH clause, in written order (PG `p_future_ctes` source). Items past
    /// `entries.len()` are not visible yet.
    pub names: Vec<String>,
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
}

/// `CteEntry::index` of a RECURSIVE WITH item that has not been analyzed yet.
const PENDING: u32 = u32::MAX;
/// Scratch keys (per statement). Values are decimal numbers, or `-` for "none".
const KEY_DEF_POS: &str = "cte.def_pos";
const KEY_SELFREF_POS: &str = "cte.selfref_pos";
/// `"<frame>:<entry>"`: a sibling that the analysis needs first (set by `find_cte`).
const KEY_NEED: &str = "cte.need";
/// The frame and entry of the modifying item being bound, with its definition position.
const KEY_MODIFYING: &str = "cte.modifying";

/// Context of a self reference inside a recursive term (PG `RecursionContext`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecCtx {
    Plain,
    NonRecursiveTerm,
    Subquery,
    OuterJoin,
    Intersect,
    Except,
}

fn recursion_message(ctx: RecCtx, name: &str) -> String {
    let tail = match ctx {
        RecCtx::Plain => "must not appear more than once",
        RecCtx::NonRecursiveTerm => "must not appear within its non-recursive term",
        RecCtx::Subquery => "must not appear within a subquery",
        RecCtx::OuterJoin => "must not appear within an outer join",
        RecCtx::Intersect => "must not appear within INTERSECT",
        RecCtx::Except => "must not appear within EXCEPT",
    };
    format!("recursive reference to query \"{name}\" {tail}")
}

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
fn check_recursive_clauses(q: &Query, pos: Option<u32>) -> Result<()> {
    if q.order_by.is_some() {
        return Err(not_impl("ORDER BY in a recursive query", pos));
    }
    let (has_offset, has_limit) = match &q.limit_clause {
        Some(LimitClause::LimitOffset { limit, offset, .. }) => (offset.is_some(), limit.is_some()),
        Some(_) => (true, true),
        None => (false, false),
    };
    if has_offset {
        return Err(not_impl("OFFSET in a recursive query", pos));
    }
    if has_limit || q.fetch.is_some() {
        return Err(not_impl("LIMIT in a recursive query", pos));
    }
    if !q.locks.is_empty() {
        return Err(not_impl("FOR UPDATE/SHARE in a recursive query", pos));
    }
    Ok(())
}

/// Bind a `WITH` clause: pushes a `CteFrame` on `b.cte_frames` (the caller pops it with
/// [`pop_with`] after the main body is bound), analyzes every CTE and returns the bound CTEs in written
/// order; for RECURSIVE each comes after those it reads, as PG sorts them (`TopologicalSort`). `top_level` is true when the owning
/// statement is the outermost one (data-modifying CTEs allowed). Uses `select::bind_query` for
/// query bodies and `dispatch::bind_inner_statement` for DML bodies.
pub fn bind_with(b: &mut Binder, with: &With, top_level: bool) -> Result<Vec<BoundCte>> {
    let folded = cte_search::fold(with);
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
        b.cte_frames.push(CteFrame { names: names.clone(), ..CteFrame::default() });
        let frame = b.cte_frames.len() - 1;
        if with.recursive {
            if let Some(f) = b.cte_frames.last_mut() {
                for name in &names {
                    f.entries.push(pending_entry(name));
                }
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

/// The WITH items `0..n` so that each comes after those it reads: the first one that can come next trades places
/// with the one that stands there. `Err` is an item in whose place none can come.
fn dependency_order(n: usize, reads: &[(usize, usize)]) -> std::result::Result<Vec<usize>, usize> {
    let mut order: Vec<usize> = (0..n).collect();
    for at in 0..n {
        let rest = &order[at..];
        let next = rest.iter().position(|item| !reads.iter().any(|(reader, read)| reader == item && rest.contains(read)));
        let next = at + next.ok_or(order[at])?;
        order.swap(at, next);
    }
    Ok(order)
}

/// Consume the pending-sibling request if it is for the frame at index `frame`.
fn take_need(b: &mut Binder, frame: usize) -> Option<usize> {
    let raw = b.scratch.get(KEY_NEED)?.clone();
    let (f, e) = raw.split_once(':')?;
    if f.parse::<usize>().ok()? != frame {
        return None;
    }
    let needed = e.parse::<usize>().ok()?;
    b.scratch.remove(KEY_NEED);
    Some(needed)
}

fn analyze_all(
    b: &mut Binder,
    with: &With,
    top_level: bool,
    names: &[String],
    frame: usize,
) -> std::result::Result<Vec<BoundCte>, Attempt> {
    let mut out = Vec::with_capacity(with.cte_tables.len());
    for i in 0..with.cte_tables.len() {
        match analyze_one(b, with, top_level, names, i) {
            Ok(bound) => out.push(bound),
            Err(e) => {
                return Err(match take_need(b, frame) {
                    Some(needed) => Attempt::Need { current: i, needed },
                    None => Attempt::Fail(e),
                });
            }
        }
    }
    Ok(out)
}

fn analyze_one(b: &mut Binder, with: &With, top_level: bool, names: &[String], i: usize) -> Result<BoundCte> {
    let cte = &with.cte_tables[i];
    let name = names[i].clone();
    let def_pos = b.pos_span(cte.alias.name.span);
    let materialized = cte.materialized.as_ref().map(|m| matches!(m, CteAsMaterialized::Materialized));
    let recursive_with = with.recursive;
    match cte.query.body.as_ref() {
        SetExpr::Insert(st) | SetExpr::Update(st) | SetExpr::Delete(st) | SetExpr::Merge(st) => {
            // The PG dependency walker visits the target RangeVar too. The DML
            // binder resolves that name directly in the catalog.
            if recursive_with
                && modifying_target(st)
                    .and_then(|target| match target.0.as_slice() {
                        [part] => part.as_ident(),
                        _ => None,
                    })
                    .is_some_and(|ident| b.ident(ident) == name)
            {
                return Err(recursive_modification(&name, def_pos));
            }
            analyze_dml(b, cte, top_level, recursive_with, i, &name, def_pos, materialized, st)
        }
        _ => analyze_query(b, cte, recursive_with, i, &name, def_pos, materialized),
    }
}

fn modifying_target(st: &Statement) -> Option<&ObjectName> {
    use super::update_delete::plain_table_target;

    let target = match st {
        Statement::Insert(insert) => return match &insert.table {
            TableObject::TableName(name) => Some(name),
            _ => None,
        },
        Statement::Delete(delete) => {
            let FromTable::WithFromKeyword(items) = &delete.from else { return None; };
            let [target] = items.as_slice() else { return None; };
            &target.relation
        }
        Statement::Update(update) => &update.table.relation,
        Statement::Merge(merge) => &merge.table,
        _ => return None,
    };
    plain_table_target(target).ok().map(|(name, _)| name)
}

fn recursive_modification(name: &str, pos: Option<u32>) -> PgError {
    diag::invalid_recursion(
        format!("recursive query \"{name}\" must not contain data-modifying statements"),
        pos,
    )
}

/// Data-modifying item (PG `analyzeCTE`, `DeleteStmt`/`InsertStmt`/`UpdateStmt` bodies).
#[allow(clippy::too_many_arguments)]
fn analyze_dml(
    b: &mut Binder,
    cte: &Cte,
    top_level: bool,
    recursive_with: bool,
    i: usize,
    name: &str,
    def_pos: Option<u32>,
    materialized: Option<bool>,
    st: &Statement,
) -> Result<BoundCte> {
    if !top_level {
        let msg = "WITH clause containing a data-modifying statement must be at the top level".to_string();
        return Err(err_at(SqlState::FEATURE_NOT_SUPPORTED, msg, def_pos));
    }
    let aliases = column_aliases(b, cte);
    let saved = scratch_get(b, KEY_MODIFYING);
    if recursive_with {
        set_state(b, i, true, false, Vec::new())?;
        let frame = b.cte_frames.len() - 1;
        b.scratch.insert(KEY_MODIFYING, format!("{frame}:{i}:{}", def_pos.unwrap_or(0)));
    }
    let bound = dispatch::bind_inner_statement(b, st, false);
    scratch_restore(b, KEY_MODIFYING, saved);
    let bound = bound?;
    super::rule_rewrite::check_nested(b, &bound)?;
    let mut columns = match &bound {
        BoundStatement::Insert(x) => output_columns(&x.returning),
        BoundStatement::Update(x) => output_columns(&x.returning),
        BoundStatement::Delete(x) => output_columns(&x.returning),
        BoundStatement::Merge(x) => output_columns(&x.returning),
        _ => return Err(PgError::internal("cte: data-modifying WITH item did not bind to INSERT/UPDATE/DELETE")),
    };
    let no_returning = columns.is_empty();
    apply_aliases(&mut columns, &aliases, name, def_pos)?;
    let entry = CteEntry {
        name: name.to_string(),
        columns: columns.clone(),
        collations: Vec::new(),
        index: i as u32,
        recursive: false,
        in_progress: false,
        no_returning,
        ref_count: 0,
    };
    publish(b, i, entry)?;
    Ok(BoundCte {
        name: name.to_string(),
        columns,
        body: CteBody::Modify(Box::new(bound)),
        recursive: false,
        materialized,
        ref_count: 0,
        search_cycle: None,
    })
}

/// Publish a query item with its bound body.
fn finish_query(b: &mut Binder, i: usize, name: &str, bq: BoundQuery, recursive: bool, materialized: Option<bool>) -> Result<BoundCte> {
    let columns = bq.output.clone();
    let entry = CteEntry {
        name: name.to_string(),
        columns: columns.clone(),
        collations: super::order::output_collations(b, &bq),
        index: i as u32,
        recursive,
        in_progress: false,
        no_returning: false,
        ref_count: 0,
    };
    publish(b, i, entry)?;
    Ok(BoundCte {
        name: name.to_string(),
        columns,
        body: CteBody::Query(std::sync::Arc::new(bq)),
        recursive,
        materialized,
        ref_count: 0,
        search_cycle: None,
    })
}

/// Query-bodied item (PG `analyzeCTE`, `SelectStmt` bodies).
fn analyze_query(
    b: &mut Binder,
    cte: &Cte,
    recursive_with: bool,
    i: usize,
    name: &str,
    def_pos: Option<u32>,
    materialized: Option<bool>,
) -> Result<BoundCte> {
    let aliases = column_aliases(b, cte);
    let clauses = cte_search::Clauses::of(cte)?;
    if let Some(c) = &clauses {
        if !recursive_with || !matches!(cte.query.body.as_ref(), SetExpr::SetOperation { op: SetOperator::Union, .. }) {
            return Err(err_at(SqlState::SYNTAX_ERROR, "WITH query is not recursive".to_string(), c.position()));
        }
    }
    if !recursive_with {
        let mut bq = select::bind_subselect(b, &cte.query, &[])?;
        apply_aliases(&mut bq.output, &aliases, name, def_pos)?;
        return finish_query(b, i, name, bq, false, materialized);
    }
    match cte.query.body.as_ref() {
        SetExpr::SetOperation { op: SetOperator::Union, set_quantifier, left, right } => analyze_recursive_union(
            b,
            cte,
            i,
            name,
            def_pos,
            materialized,
            &aliases,
            set_quantifier,
            left,
            right,
            clauses,
        ),
        _ => analyze_form(b, cte, i, name, def_pos, materialized, &aliases),
    }
}

/// RECURSIVE item whose top level is not `UNION`: any self reference is the 42P19 form error.
fn analyze_form(
    b: &mut Binder,
    cte: &Cte,
    i: usize,
    name: &str,
    def_pos: Option<u32>,
    materialized: Option<bool>,
    aliases: &[String],
) -> Result<BoundCte> {
    let saved = scratch_get(b, KEY_DEF_POS);
    scratch_set_num(b, KEY_DEF_POS, def_pos.map(|p| p as usize));
    set_state(b, i, true, true, Vec::new())?;
    let mut bq = select::bind_subselect(b, &cte.query, &[])?;
    scratch_restore(b, KEY_DEF_POS, saved);
    apply_aliases(&mut bq.output, aliases, name, def_pos)?;
    finish_query(b, i, name, bq, false, materialized)
}

/// RECURSIVE `non_recursive UNION [ALL] recursive` item (PG `checkWellFormedRecursion` +
/// `analyzeCTE` + `determineRecursiveColTypes`). An item whose recursive term never references it
/// is analyzed as an ordinary UNION.
#[allow(clippy::too_many_arguments)]
fn analyze_recursive_union(
    b: &mut Binder,
    cte: &Cte,
    i: usize,
    name: &str,
    def_pos: Option<u32>,
    materialized: Option<bool>,
    aliases: &[String],
    quantifier: &SetQuantifier,
    left: &SetExpr,
    right: &SetExpr,
    clauses: Option<cte_search::Clauses>,
) -> Result<BoundCte> {
    let all = match quantifier {
        SetQuantifier::All => true,
        SetQuantifier::None | SetQuantifier::Distinct => false,
        _ => return Err(not_impl("UNION BY NAME", def_pos)),
    };
    // Notices raised by both terms are dropped again if the item turns out not to be recursive.
    let notices_mark = b.notices.len();
    // Non-recursive term: a reference to the item here is the 42P19 error from `find_cte`.
    let lq = sub_query(&cte.query, left);
    set_state(b, i, true, false, Vec::new())?;
    let mut nr = select::bind_subselect(b, &lq, &[])?;
    apply_aliases(&mut nr.output, aliases, name, def_pos)?;

    // SEARCH / CYCLE add columns to both terms; the self reference then carries them.
    let (mut lq, mut right) = (lq, right.clone());
    if let Some(c) = &clauses {
        let columns: Vec<String> = nr.output.iter().map(|o| o.name.clone()).collect();
        let (l, r) = c.rewrite(b, name, &columns, &lq, &right)?;
        (lq, right) = (l, r);
        b.notices.truncate(notices_mark);
        set_state(b, i, true, false, Vec::new())?;
        nr = select::bind_subselect(b, &lq, &[])?;
    }
    let right = &right;

    // Recursive term: the self reference takes the columns of the non-recursive term.
    let rec_notices_mark = b.notices.len();
    let saved = (scratch_get(b, KEY_DEF_POS), scratch_get(b, KEY_SELFREF_POS));
    scratch_set_num(b, KEY_DEF_POS, def_pos.map(|p| p as usize));
    scratch_set_num(b, KEY_SELFREF_POS, None);
    let rq = sub_query(&cte.query, right);
    set_state(b, i, true, true, nr.output.clone())?;
    let mut rt = select::bind_subselect(b, &rq, &[])?;
    if drop_unstable_shapes(&mut nr.output, &rt.output) {
        // The self reference was bound with shapes that later rows need not have.
        b.notices.truncate(rec_notices_mark);
        set_state(b, i, true, true, nr.output.clone())?;
        rt = select::bind_subselect(b, &rq, &[])?;
    }
    let selfrefs = self_ref_count(b, i)?;
    let self_pos = scratch_num(b, KEY_SELFREF_POS).map(|p| p as u32);
    scratch_restore(b, KEY_DEF_POS, saved.0);
    scratch_restore(b, KEY_SELFREF_POS, saved.1);

    if selfrefs == 0 {
        if let Some(c) = &clauses {
            return Err(err_at(SqlState::SYNTAX_ERROR, "WITH query is not recursive".to_string(), c.position()));
        }
        // Not self-referencing after all: bind the whole body as an ordinary query.
        b.notices.truncate(notices_mark);
        set_state(b, i, true, false, Vec::new())?;
        let mut bq = select::bind_subselect(b, &cte.query, &[])?;
        apply_aliases(&mut bq.output, aliases, name, def_pos)?;
        return finish_query(b, i, name, bq, false, materialized);
    }

    check_recursive_clauses(&cte.query, def_pos)?;
    check_rt_context(&rt, name, self_pos)?;
    let bq = setop::bind_recursive_union(b, name, nr, rt, right, all)?;
    let mut bound = finish_query(b, i, name, bq, true, materialized)?;
    bound.search_cycle = clauses.as_ref().map(|c| Box::new(c.bound()));
    Ok(bound)
}

/// A record column of a recursive item keeps the shape of the non-recursive term only if the
/// recursive term produces that very shape. Otherwise rows of several shapes share the column, and
/// the recursive term can copy them into other columns, so every record column loses its shape.
/// Returns whether that happened, which the self reference must then see.
fn drop_unstable_shapes(columns: &mut [OutputColumn], recursive: &[OutputColumn]) -> bool {
    let shaped = |ty: TypeId| matches!(ty.oid, oids::RECORD | oids::RECORD_ARRAY) && ty.typmod >= 0;
    let unstable = columns.iter().zip(recursive).any(|(col, rec)| shaped(col.ty) && rec.ty != col.ty);
    if unstable {
        for col in columns.iter_mut().filter(|col| shaped(col.ty)) {
            col.ty = TypeId::of(col.ty.oid);
        }
    }
    unstable
}

/// Post-bind check of the bound recursive term for the contexts that are not visible while
/// binding (PG `checkWellFormedRecursionWalker`): INTERSECT / EXCEPT operands, the nullable side of
/// an outer join, sublinks and nested WITH bodies (subquery), and aggregates in a level that reads
/// the self reference. Derived tables keep the context of their FROM item, as in PG.
fn check_rt_context(rt: &BoundQuery, name: &str, pos: Option<u32>) -> Result<()> {
    walk_query(rt, RecCtx::Plain, name, pos)
}

fn walk_query(q: &BoundQuery, ctx: RecCtx, name: &str, pos: Option<u32>) -> Result<()> {
    // Nested WITH: each CTE body is walked as a subquery (PG sets SUBLINK for the WITH's items).
    for cte in &q.ctes {
        if let CteBody::Query(bq) = &cte.body {
            walk_query(bq, RecCtx::Subquery, name, pos)?;
        }
    }
    match &q.body {
        QueryBody::SetOp(s) => {
            let (lctx, rctx) = match s.op {
                SetOpKind::Except => (if s.all { RecCtx::Except } else { ctx }, RecCtx::Except),
                SetOpKind::Intersect => {
                    let c = if s.all { RecCtx::Intersect } else { ctx };
                    (c, c)
                }
                SetOpKind::Union => (ctx, ctx),
            };
            walk_query(&s.left, lctx, name, pos)?;
            walk_query(&s.right, rctx, name, pos)
        }
        QueryBody::Select(sel) => walk_select(sel, ctx, name, pos),
        QueryBody::Values(_) => Ok(()),
    }
}

fn walk_select(sel: &BoundSelect, ctx: RecCtx, name: &str, pos: Option<u32>) -> Result<()> {
    let reads_self = sel.range_table.iter().any(|r| matches!(r.kind, RangeKind::Cte { recursive_self: true, .. }));
    if sel.has_aggs && reads_self {
        let msg = "aggregate functions are not allowed in a recursive query's recursive term".to_string();
        return Err(err_at(SqlState::INVALID_RECURSION, msg, None));
    }
    for item in &sel.from {
        walk_from(item, ctx, &sel.range_table, name, pos)?;
    }
    // Sublinks in the expressions of this level are subqueries (PG `SubLink` case).
    let mut subs: Vec<&BoundQuery> = Vec::new();
    for t in &sel.target_list {
        collect_sublinks(&t.expr, &mut subs);
    }
    if let Some(w) = &sel.where_ {
        collect_sublinks(w, &mut subs);
    }
    if let Some(h) = &sel.having {
        collect_sublinks(h, &mut subs);
    }
    for item in &sel.from {
        collect_join_sublinks(item, &mut subs);
    }
    for sub in subs {
        walk_query(sub, RecCtx::Subquery, name, pos)?;
    }
    Ok(())
}

/// Subqueries of the sublink expressions inside one bound expression.
fn collect_sublinks<'a>(e: &'a BoundExpr, out: &mut Vec<&'a BoundQuery>) {
    e.walk(&mut |node: &'a BoundExpr| {
        if let ExprKind::SubLink(sl) = &node.kind {
            out.push(&sl.subquery);
        }
        true
    });
}

fn collect_join_sublinks<'a>(item: &'a FromItem, out: &mut Vec<&'a BoundQuery>) {
    if let FromItem::Join(j) = item {
        if let Some(q) = &j.quals {
            collect_sublinks(q, out);
        }
        collect_join_sublinks(&j.left, out);
        collect_join_sublinks(&j.right, out);
    }
}

fn walk_from(item: &FromItem, ctx: RecCtx, range: &[RangeEntry], name: &str, pos: Option<u32>) -> Result<()> {
    match item {
        FromItem::Range(rt) => {
            let idx = (*rt as usize).wrapping_sub(1);
            if let Some(entry) = range.get(idx) {
                match &entry.kind {
                    RangeKind::Cte { recursive_self: true, .. } => {
                        if ctx != RecCtx::Plain {
                            return Err(diag::invalid_recursion(recursion_message(ctx, name), pos));
                        }
                    }
                    RangeKind::Subquery { query } => walk_query(query, ctx, name, pos)?,
                    _ => {}
                }
            }
            Ok(())
        }
        FromItem::Join(j) => {
            let (lctx, rctx) = match &j.kind {
                JoinKind::Left => (ctx, RecCtx::OuterJoin),
                JoinKind::Right => (RecCtx::OuterJoin, ctx),
                JoinKind::Full => (RecCtx::OuterJoin, RecCtx::OuterJoin),
                JoinKind::Inner => (ctx, ctx),
            };
            walk_from(&j.left, lctx, range, name, pos)?;
            walk_from(&j.right, rctx, range, name, pos)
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
            return Err(diag::invalid_recursion(recursion_message(RecCtx::NonRecursiveTerm, name), pos));
        }
        if b.cte_frames[f].entries[e].columns.is_empty() {
            let def = scratch_num(b, KEY_DEF_POS).map(|p| p as u32);
            let msg = format!(
                "recursive query \"{name}\" does not have the form non-recursive-term UNION [ALL] recursive-term"
            );
            return Err(diag::invalid_recursion(msg, def));
        }
        // Context (subquery, outer join, EXCEPT/INTERSECT) is checked after binding, see `check_rt_context`.
        if b.cte_frames[f].entries[e].ref_count >= 1 {
            return Err(diag::invalid_recursion(recursion_message(RecCtx::Plain, name), pos));
        }
        scratch_set_num(b, KEY_SELFREF_POS, pos.map(|p| p as usize));
        let en = &mut b.cte_frames[f].entries[e];
        en.ref_count += 1;
        return Ok(Some(CteRef {
            cte_index: e as u32,
            levels_up,
            recursive_self: true,
            columns: en.columns.clone(),
            collations: en.collations.clone(),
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
    }))
}

#[cfg(test)]
mod tests {
    // These tests bind whole statements, so they need the statement binder (SQL-04) and the query
    // binder (SQL-16) and run centrally once those are in place.
    use super::*;
    use crate::binder::context::{BindContext, BindOutput, BindSession};
    use crate::binder::dispatch::bind_statement;
    use crate::ir::{QueryBody, RangeKind};
    use pgarbor_catalog::CatalogEnv;
    use pgarbor_types::context::IoConfig;

    fn bind_sql(env: &CatalogEnv, sql: &str) -> Result<BindOutput> {
        let stmt = crate::parser::parse_one(sql)?;
        let ctx = BindContext {
            env,
            session: BindSession { database: String::from("pgarbor") },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        bind_statement(&stmt, &ctx)
    }

    fn query_of(out: &BindOutput) -> Option<&crate::ir::BoundQuery> {
        match &out.statement {
            crate::ir::BoundStatement::Query(q) => Some(q.as_ref()),
            _ => None,
        }
    }

    #[test]
    fn simple_cte_is_visible_to_main_query() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let out = bind_sql(&env, "with x as (select 1 a) select * from x").expect("bind");
        let q = query_of(&out).expect("query");
        assert_eq!(q.ctes.len(), 1);
        assert_eq!(q.ctes[0].columns.len(), 1);
        assert_eq!(q.ctes[0].columns[0].name, "a");
        assert_eq!(q.ctes[0].columns[0].ty.oid, pgarbor_types::oids::INT4);
        assert!(!q.ctes[0].recursive);
        // Set by the caller from the frame before `pop_with` (see the `pop_with` docs).
        assert_eq!(q.ctes[0].ref_count, 1);
    }

    #[test]
    fn duplicate_name_is_42712() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let err = bind_sql(&env, "with x as (select 1), x as (select 2) select 1").expect_err("dup");
        assert_eq!(err.sqlstate, SqlState::DUPLICATE_ALIAS);
        assert_eq!(err.message, "WITH query name \"x\" specified more than once");
    }

    #[test]
    fn recursive_cte_has_union_body() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let out = bind_sql(
            &env,
            "with recursive r(n) as (select 1 union all select n+1 from r where n < 5) select * from r",
        )
        .expect("bind");
        let q = query_of(&out).expect("query");
        assert!(q.ctes[0].recursive);
        match &q.ctes[0].body {
            CteBody::Query(bq) => match &bq.body {
                QueryBody::SetOp(s) => {
                    assert_eq!(s.op, SetOpKind::Union);
                    assert!(s.all);
                }
                other => panic!("expected SetOp body, got {other:?}"),
            },
            other => panic!("expected query body, got {other:?}"),
        }
    }

    #[test]
    fn self_reference_in_non_recursive_term_is_42p19() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let err = bind_sql(
            &env,
            "with recursive r as (select * from r union all select 1) select * from r",
        )
        .expect_err("42P19");
        assert_eq!(err.sqlstate, SqlState::INVALID_RECURSION);
        assert_eq!(
            err.message,
            "recursive reference to query \"r\" must not appear within its non-recursive term"
        );
    }

    #[test]
    fn recursive_with_only_rejects_self_referencing_modifications() {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
        use pgarbor_catalog::model::{Persistence, RelKind};
        use pgarbor_catalog::testing;
        use pgarbor_types::TypeId;

        let (mut kv, env) = testing::bootstrapped().expect("bootstrap");
        let spec = CreateTableSpec {
            namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
            name: "t".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("x", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, env) = testing::run(&mut kv, &env, |txn| {
            txn.create_table(&spec)?;
            Ok(())
        }).expect("create table");

        for sql in [
            "WITH RECURSIVE d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "WITH RECURSIVE t AS (DELETE FROM public.t RETURNING *) SELECT * FROM t",
            "WITH RECURSIVE d AS (INSERT INTO t SELECT n FROM r RETURNING x), \
             r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT * FROM d",
        ] {
            let out = bind_sql(&env, sql).expect(sql);
            let q = query_of(&out).expect("query");
            // The items come back as PostgreSQL sorts them, each after those it reads.
            let modify = q.ctes.iter().find(|c| matches!(c.body, CteBody::Modify(_))).expect("the writing item");
            assert!(!modify.recursive);
        }

        let sql = "WITH RECURSIVE d(n) AS (INSERT INTO t SELECT n FROM d RETURNING x) SELECT 1";
        let err = bind_sql(&env, sql).expect_err("recursive DML is invalid");
        assert_eq!(err.sqlstate, SqlState::INVALID_RECURSION);
        assert_eq!(err.message, "recursive query \"d\" must not contain data-modifying statements");
        assert_eq!(err.position, Some(16));
        let err = bind_sql(&env, "WITH RECURSIVE d AS (DELETE FROM d RETURNING *) SELECT 1")
            .expect_err("the modifying target names the CTE");
        assert_eq!(err.sqlstate, SqlState::INVALID_RECURSION);
        assert_eq!(err.position, Some(16));
    }

    #[test]
    fn column_alias_count_mismatch_is_42p10() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let err = bind_sql(&env, "with x(a, b) as (select 1) select * from x").expect_err("42P10");
        assert_eq!(err.sqlstate, SqlState::INVALID_COLUMN_REFERENCE);
        assert_eq!(err.message, "WITH query \"x\" has 1 columns available but 2 columns specified");
    }

    #[test]
    fn data_modifying_cte_binds_as_modify() {
        let (env, _) = pgarbor_catalog::testing::with_tables(&[("t", &[("a", 23)])]).expect("table t");
        let out = bind_sql(&env, "with d as (delete from t returning *) select * from d").expect("bind");
        let q = query_of(&out).expect("query");
        assert!(matches!(q.ctes[0].body, CteBody::Modify(_)));
    }

    #[test]
    fn nested_data_modifying_cte_is_0a000() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let err = bind_sql(&env, "select * from (with d as (delete from t returning *) select * from d) s")
            .expect_err("0A000");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    }

    #[test]
    fn with_items_follow_the_items_they_read() {
        assert_eq!(dependency_order(3, &[]), Ok(vec![0, 1, 2]));
        // Item 1 is the first that can lead, and trades places with item 0; then 2 does.
        assert_eq!(dependency_order(3, &[(0, 2)]), Ok(vec![1, 2, 0]));
        assert_eq!(dependency_order(2, &[(0, 1), (1, 0)]), Err(0));
    }

    #[test]
    fn recursion_messages_match_pg() {
        assert_eq!(
            recursion_message(RecCtx::NonRecursiveTerm, "r"),
            "recursive reference to query \"r\" must not appear within its non-recursive term"
        );
        assert_eq!(
            recursion_message(RecCtx::Plain, "r"),
            "recursive reference to query \"r\" must not appear more than once"
        );
        assert_eq!(
            recursion_message(RecCtx::Except, "r"),
            "recursive reference to query \"r\" must not appear within EXCEPT"
        );
    }

    #[test]
    fn range_kind_variant_is_matchable() {
        let k = RangeKind::Cte { cte_index: 0, levels_up: 0, recursive_self: true, collations: Vec::new() };
        assert!(matches!(k, RangeKind::Cte { recursive_self: true, .. }));
    }
}
