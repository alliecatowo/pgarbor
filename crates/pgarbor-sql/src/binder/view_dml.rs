//! INSERT / UPDATE / DELETE / MERGE through automatically updatable views (amendment pgarbor-sql-rewrite-rls-merge).
//! PG references: `rewriteHandler.c` (`view_query_is_auto_updatable`, `view_col_is_auto_updatable`,
//! `view_cols_are_auto_updatable`, `rewriteTargetView`, `error_view_not_updatable`).
//!
//! PGArbor does the rewrite at bind time:
//! * [`open_view_target`] (called by `target_table::open_target_table` for a view) analyzes the view
//!   chain down to its base table ([`analyze_view`]), registers the BASE table as range entry of the
//!   statement under the view's alias, and a namespace item whose columns are the VIEW's columns, each
//!   evaluating to its expression over the base table. Everything the statement says about view
//!   columns (WHERE, SET values, RETURNING, correlated sub-queries) therefore binds directly against the
//!   base table. The returned `TargetTable` describes the view (names, types, view defaults) so column
//!   lists and SET targets resolve to VIEW attnums.
//! * [`rewrite_insert`] / [`rewrite_update`] / [`rewrite_delete`] then run PG's rewriter checks (55000
//!   "cannot insert into view", 0A000 "cannot insert into column"), map view attnums to base attnums,
//!   add the view quals to UPDATE/DELETE, build the WITH CHECK OPTIONs and replace the target by the base
//!   table (view column defaults override the base defaults).
use crate::source::SourceMap;
use pgarbor_catalog::model::{GeneratedKind, RelKind, TriggerEvent, TriggerTiming};
use pgarbor_catalog::{CatalogEnv, Relation};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use sqlparser::ast::{Ident, Statement};

use super::context::{BindContext, Binder};
use super::from::relation_range_entry;
use super::scope::{add_range_entry, NsColumn, NsItem, ViewRow};
use super::select;
use super::target_table::{build_target_table, DmlKind};
use crate::ir::{BoundExpr, BoundQuery, DistinctSpec, ExprKind, FromItem, QueryBody, RangeKind, TargetTable};
use crate::parser;

#[path = "view_dml_checks.rs"]
mod checks_mod;
#[path = "view_dml_insert_base.rs"]
mod insert_base_mod;
#[path = "view_dml_rewrite.rs"]
mod rewrite_mod;

pub use checks_mod::{check_updatable, conditional_rule_error, view_wcos};
pub(super) use insert_base_mod::insert_base;
pub use rewrite_mod::{rewrite_delete, rewrite_insert, rewrite_merge, rewrite_update};

/// One view of the chain from the DML target down to the base table.
#[derive(Clone, Debug)]
pub struct ViewLevel {
    pub view_oid: Oid,
    pub view_name: String,
    pub check_option: Option<String>,
    /// Statement-level reason the view is not auto-updatable (check_cols = false).
    pub stmt_detail: Option<&'static str>,
    /// The level reads its FROM relation with `ONLY`.
    from_only: bool,
    pub has_updatable_col: bool,
    /// Per view attnum (index = attnum - 1): name, reason the column is not updatable, and the attnum
    /// of the next level (the inner view's column or the base column).
    pub col_names: Vec<String>,
    pub col_details: Vec<Option<&'static str>>,
    pub col_map: Vec<Option<i16>>,
    /// What the view's query calls the next level.
    pub from_alias: String,
    /// Attnums of the next level that the view's query reads (PG `selectedCols`).
    pub read_cols: Vec<i16>,
    /// The role whose privileges apply to the relation the view selects from: its owner, or `None` (the
    /// current user) for a `security_invoker` view.
    pub runs_as: Option<Oid>,
    /// The view's WHERE, over the BASE table (`Column{0, 1, attnum}`).
    pub qual: Option<BoundExpr>,
    /// `security_barrier`: nothing outside the view may see a row before `qual` has passed it.
    pub barrier: bool,
    /// Attnums of the view's columns that have a default of their own.
    pub default_cols: Vec<i16>,
}

/// Result of [`analyze_view`].
#[derive(Clone, Debug)]
pub struct ViewInfo {
    /// Outermost (the DML target) first. Analysis stops at the first non-updatable level.
    pub levels: Vec<ViewLevel>,
    /// The base table when every level is updatable; a view underneath when the statement stops there
    /// because that view takes it as written (`rule_rewrite::takes_view_as_written`).
    pub base: Option<Oid>,
    /// Per OUTER view attnum: the column expression over the base table (`None` when unavailable).
    pub col_exprs: Vec<Option<BoundExpr>>,
}

impl ViewInfo {
    /// Base attnum of an outer view column (through every level), if it is updatable everywhere.
    pub fn base_attnum(&self, attnum: i16) -> Option<i16> {
        self.base_attnum_from(0, attnum)
    }

    /// Base attnum of column `attnum` of the view at `level`.
    fn base_attnum_from(&self, level: usize, attnum: i16) -> Option<i16> {
        let mut a = attnum;
        for level in self.levels.iter().skip(level) {
            let idx = usize::try_from(a).ok()?.checked_sub(1)?;
            if level.col_details.get(idx).copied().flatten().is_some() {
                return None;
            }
            a = level.col_map.get(idx).copied().flatten()?;
        }
        self.base.map(|_| a)
    }
}

/// Bind the stored definition of view `rel` (PG `ApplyRetrieveRule`).
pub(super) fn bind_view_query(b: &mut Binder, rel: &Relation) -> Result<BoundQuery> {
    let view = rel
        .view
        .as_ref()
        .ok_or_else(|| PgError::internal(format!("view \"{}\" has no definition", rel.name)))?;
    if b.expanding_views.contains(&rel.oid) {
        return Err(PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("infinite recursion detected in rules for relation \"{}\"", rel.name),
        ));
    }
    let raw = parser::parse_one(&view.query.sql).map_err(|mut e| {
        e.position = None;
        e
    })?;
    let query = match raw.as_ast() {
        Some(Statement::Query(q)) => (**q).clone(),
        _ => return Err(PgError::internal(format!("stored definition of view \"{}\" is not a query", rel.name))),
    };
    let names: Vec<String> = rel.columns.iter().filter(|c| !c.dropped).map(|c| c.name.clone()).collect();
    let _names = b.env.enter_stored(&view.query.sql, &view.query.depends_on);
    let _casts = b.env.enter_stored_casts(&view.query);
    b.env.check_view_access(rel.oid, &rel.name)?;
    b.expanding_views.push(rel.oid);
    let check_as = (!super::ddl_view::is_security_invoker(rel)).then_some(rel.owner);
    let bound = b.with_check_as(check_as, |b| b.in_stored_text(|b| select::bind_subselect(b, &query, &names)));
    b.expanding_views.pop();
    // A bare `LIMIT ALL` is not in the parse tree: the binder looks for it in the running statement's
    // text, which here is not the view's.
    let written = select::limit_all_written(&SourceMap::new(&view.query.sql), &query);
    bound
        .map(|mut q| {
            q.limit_all = q.limit.is_none() && (q.limit_all || written);
            q
        })
        .map_err(|mut e| {
            e.position = None;
            e
        })
}

/// PG `view_query_is_auto_updatable` (check_cols = false).
fn query_detail(q: &BoundQuery) -> Option<&'static str> {
    let sel = match &q.body {
        QueryBody::Select(sel) => sel,
        QueryBody::SetOp(_) => return Some("Views containing UNION, INTERSECT, or EXCEPT are not automatically updatable."),
        QueryBody::Values(_) => {
            return Some("Views that do not select from a single table or view are not automatically updatable.")
        }
    };
    if !matches!(sel.distinct, DistinctSpec::None) {
        return Some("Views containing DISTINCT are not automatically updatable.");
    }
    if !sel.group_by.exprs.is_empty() || sel.group_by.sets.is_some() {
        return Some("Views containing GROUP BY are not automatically updatable.");
    }
    if sel.having.is_some() {
        return Some("Views containing HAVING are not automatically updatable.");
    }
    if !q.ctes.is_empty() {
        return Some("Views containing WITH are not automatically updatable.");
    }
    if q.limit.is_some() || q.limit_all || q.offset.is_some() {
        return Some("Views containing LIMIT or OFFSET are not automatically updatable.");
    }
    if sel.has_aggs {
        return Some("Views that return aggregate functions are not automatically updatable.");
    }
    if sel.has_windows {
        return Some("Views that return window functions are not automatically updatable.");
    }
    if sel.has_target_srfs {
        return Some("Views that return set-returning functions are not automatically updatable.");
    }
    if sel.from.len() != 1 || !matches!(sel.from[0], FromItem::Range(_)) {
        return Some("Views that do not select from a single table or view are not automatically updatable.");
    }
    if sel.range_table.iter().any(|e| matches!(e.kind, RangeKind::Relation { sample: Some(_), .. })) {
        return Some("Views containing TABLESAMPLE are not automatically updatable.");
    }
    None
}

const NOT_SINGLE: &str = "Views that do not select from a single table or view are not automatically updatable.";

/// What the single FROM item of an updatable view is.
enum Inner {
    Base(Oid),
    View(Oid),
}

/// Analyze the chain of views starting at `rel` (module docs). For a statement of `kind` the chain ends
/// early at a view underneath that takes such a statement as written.
pub fn analyze_view(b: &mut Binder, rel: &Relation, kind: Option<DmlKind>) -> Result<ViewInfo> {
    let ViewChain { mut levels, raw_exprs, base } = view_chain(b, rel, kind)?;
    compose_view(rel, &mut levels, &raw_exprs, base)
}

/// The levels of a view chain before their expressions are composed over the base table.
struct ViewChain {
    levels: Vec<ViewLevel>,
    /// Column expressions of each level over ITS from entry (rt k), plus that rt.
    raw_exprs: Vec<(u32, Vec<Option<BoundExpr>>)>,
    base: Option<Oid>,
}

/// PG `relation_is_updatable` (rewriteHandler.c) for a view: the events it supports, as
/// `1 << CmdType` bits. `column` restricts the question to one view column.
pub fn view_updatable_events(ctx: &BindContext, view: Oid, include_triggers: bool, column: Option<i16>) -> Result<i32> {
    // System views are virtual relations without a definition to analyze.
    if view < super::expr_func::FIRST_USER_OID {
        return Ok(0);
    }
    let Some(rel) = ctx.env.snapshot().relation(view).cloned() else {
        return Ok(0);
    };
    let src = crate::source::SourceMap::new("");
    let mut b = Binder::new(ctx, &src);
    let chain = match view_chain(&mut b, &rel, None) {
        Ok(chain) => chain,
        // A view that reads itself (`CREATE OR REPLACE VIEW`) is auto-updatable through nothing
        // (PG `relation_is_updatable`, `outer_reloids`); only its own rules and triggers count.
        Err(e) if e.sqlstate == SqlState::INVALID_OBJECT_DEFINITION => {
            return Ok(declared_events(ctx, view, include_triggers))
        }
        Err(e) => return Err(e),
    };
    Ok(level_events(ctx, &chain, 0, include_triggers, column.map(Some)))
}

/// The events `view` handles itself, through unconditional `INSTEAD` rules and, if asked,
/// `INSTEAD OF` triggers.
fn declared_events(ctx: &BindContext, view: Oid, include_triggers: bool) -> i32 {
    const UPDATE: i32 = 1 << 2;
    const INSERT: i32 = 1 << 3;
    const DELETE: i32 = 1 << 4;
    let snap = ctx.env.snapshot();
    let mut events = 0;
    if let Some(rel) = snap.relation(view) {
        for rule in rel.rules.iter().filter(|r| r.instead && r.qual.is_none()) {
            events |= match rule.event {
                b'2' => UPDATE,
                b'3' => INSERT,
                b'4' => DELETE,
                _ => 0,
            };
        }
    }
    if include_triggers {
        for t in snap.triggers_of(view).filter(|t| t.timing == TriggerTiming::InsteadOf) {
            for (event, bit) in [(TriggerEvent::Update, UPDATE), (TriggerEvent::Insert, INSERT), (TriggerEvent::Delete, DELETE)] {
                if t.events.contains(&event) {
                    events |= bit;
                }
            }
        }
    }
    events
}

/// `column`: `None` = no column restriction, `Some(None)` = an empty set of columns.
fn level_events(ctx: &BindContext, chain: &ViewChain, i: usize, include_triggers: bool, column: Option<Option<i16>>) -> i32 {
    const UPDATE: i32 = 1 << 2;
    const INSERT: i32 = 1 << 3;
    const DELETE: i32 = 1 << 4;
    let Some(level) = chain.levels.get(i) else { return 0 };
    let mut events = declared_events(ctx, level.view_oid, include_triggers);
    if level.stmt_detail.is_some() {
        return events;
    }
    let (updatable, mapped) = match column {
        None => (level.has_updatable_col, None),
        Some(c) => {
            let idx = c.and_then(|a| usize::try_from(a).ok()).and_then(|a| a.checked_sub(1));
            let mapped = idx.and_then(|k| level.col_map.get(k).copied().flatten());
            (mapped.is_some(), Some(mapped))
        }
    };
    let auto = if updatable { UPDATE | INSERT | DELETE } else { DELETE };
    if i + 1 < chain.levels.len() {
        // The view underneath is asked about the columns that are updatable here (PG `include_cols`).
        let inner = match mapped {
            Some(mapped) => level_events(ctx, chain, i + 1, include_triggers, Some(mapped)),
            None => {
                let columns = level.col_map.iter().copied().filter(Option::is_some);
                let none = level_events(ctx, chain, i + 1, include_triggers, Some(None));
                columns.fold(none, |all, c| all | level_events(ctx, chain, i + 1, include_triggers, Some(c)))
            }
        };
        events |= auto & inner;
    } else if chain.base.is_some() {
        events |= auto;
    }
    events
}

fn view_chain(b: &mut Binder, rel: &Relation, kind: Option<DmlKind>) -> Result<ViewChain> {
    let mut levels: Vec<ViewLevel> = Vec::new();
    // Column expressions of each level over ITS from entry (rt k), plus that rt.
    let mut raw_exprs: Vec<(u32, Vec<Option<BoundExpr>>)> = Vec::new();
    let env = b.env;
    let mut cur: Relation = rel.clone();
    let mut base: Option<Oid> = None;
    for _depth in 0..64 {
        let q = bind_view_query(b, &cur)?;
        let check_option = cur.view.as_ref().and_then(|v| v.check_option.clone());
        let col_names: Vec<String> = cur.columns.iter().map(|c| c.name.clone()).collect();
        let ncols = cur.columns.len();
        let mut level = ViewLevel {
            view_oid: cur.oid,
            view_name: cur.name.clone(),
            check_option,
            stmt_detail: query_detail(&q),
            from_only: false,
            has_updatable_col: false,
            col_names,
            col_details: vec![Some("View columns that are not columns of their base relation are not updatable."); ncols],
            col_map: vec![None; ncols],
            from_alias: String::new(),
            read_cols: Vec::new(),
            runs_as: (!super::ddl_view::is_security_invoker(&cur)).then_some(cur.owner),
            qual: None,
            barrier: super::ddl_view::is_security_barrier(&cur),
            default_cols: cur.columns.iter().filter(|c| !c.dropped && c.default.is_some()).map(|c| c.attnum).collect(),
        };
        if level.stmt_detail.is_some() {
            levels.push(level);
            raw_exprs.push((1, vec![None; ncols]));
            break;
        }
        let sel = match &q.body {
            QueryBody::Select(sel) => sel,
            _ => return Err(PgError::internal("view analysis: not a SELECT")),
        };
        let from_rt = match sel.from.first() {
            Some(FromItem::Range(rt)) => *rt,
            _ => return Err(PgError::internal("view analysis: no single FROM item")),
        };
        let entry = sel
            .range_table
            .get((from_rt as usize).saturating_sub(1))
            .ok_or_else(|| PgError::internal("view analysis: FROM entry missing"))?;
        let inner = match &entry.kind {
            RangeKind::Relation { oid, rel_kind: RelKind::Table | RelKind::PartitionedTable, .. } => Some(Inner::Base(*oid)),
            RangeKind::Subquery { .. } if entry.access.view.is_some() => entry.access.view.map(Inner::View),
            // The base table under row-level security (`rls::wrap_select`). The statement applies the
            // policies of its own command, so the ones for SELECT are left behind here.
            RangeKind::Subquery { query } if entry.access.rls_wrapper => match &query.body {
                QueryBody::Select(sel) => match sel.range_table.first().map(|e| &e.kind) {
                    Some(RangeKind::Relation { oid, .. }) => Some(Inner::Base(*oid)),
                    _ => None,
                },
                _ => None,
            },
            RangeKind::Subquery { query } => {
                // An expanded view: `from::expand_view` stamps the view as the origin of its outputs. A
                // stored definition may also carry the inner view inlined as a sub-select aliased with
                // the view's name; the view is then one of the outer view's dependencies.
                let origin = query.output.first().and_then(|c| c.origin).map(|o| o.table);
                match origin.and_then(|o| env.snapshot().relation(o)) {
                    Some(r) if r.kind == RelKind::View => Some(Inner::View(r.oid)),
                    _ => cur
                        .view
                        .as_ref()
                        .into_iter()
                        .flat_map(|v| v.query.depends_on.iter())
                        .filter(|d| d.class == pgarbor_catalog::ObjClass::Relation && d.sub_id == 0)
                        .filter_map(|d| env.snapshot().relation(d.oid))
                        .find(|r| r.kind == RelKind::View && r.name == entry.alias)
                        .map(|r| Inner::View(r.oid)),
                }
            }
            _ => None,
        };
        let Some(inner) = inner else {
            level.stmt_detail = Some(NOT_SINGLE);
            levels.push(level);
            raw_exprs.push((1, vec![None; ncols]));
            break;
        };
        level.from_alias = entry.alias.clone();
        level.from_only = matches!(entry.kind, RangeKind::Relation { only: true, .. });
        level.read_cols = entry.access.select_cols.clone();
        // Columns: the non-junk target entries map to the non-dropped view columns in order.
        let mut exprs: Vec<Option<BoundExpr>> = vec![None; ncols];
        let mut live = cur.columns.iter().enumerate().filter(|(_, c)| !c.dropped).map(|(i, _)| i);
        for te in sel.target_list.iter().filter(|t| !t.junk) {
            let Some(i) = live.next() else { break };
            // A VIRTUAL generated column reads as its expansion but is still a column of the base
            // relation (PG expands it only after the view's target list has been analyzed).
            let virtual_column = te.origin.filter(|o| match &inner {
                Inner::Base(oid) => o.table == *oid && is_virtual_column(env, *oid, o.attnum),
                Inner::View(_) => false,
            });
            let detail = match &te.expr.kind {
                _ if virtual_column.is_some() => {
                    level.col_map[i] = virtual_column.map(|o| o.attnum);
                    None
                }
                ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == from_rt => {
                    if c.attnum > 0 {
                        level.col_map[i] = Some(c.attnum);
                        None
                    } else if c.attnum == 0 {
                        Some("View columns that return whole-row references are not updatable.")
                    } else {
                        Some("View columns that refer to system columns are not updatable.")
                    }
                }
                _ => Some("View columns that are not columns of their base relation are not updatable."),
            };
            level.col_details[i] = detail;
            if detail.is_none() {
                level.has_updatable_col = true;
            }
            exprs[i] = Some(te.expr.clone());
        }
        level.qual = sel.where_.clone();
        levels.push(level);
        raw_exprs.push((from_rt, exprs));
        match inner {
            Inner::Base(oid) => {
                base = Some(oid);
                break;
            }
            Inner::View(oid) => {
                let view = env
                    .snapshot()
                    .relation(oid)
                    .ok_or_else(|| PgError::internal("view analysis: inner view vanished"))?;
                if kind.is_some_and(|k| super::rule_rewrite::takes_view_as_written(b, view, k)) {
                    base = Some(oid);
                    break;
                }
                cur = view.clone();
            }
        }
    }

    Ok(ViewChain { levels, raw_exprs, base })
}

fn compose_view(
    rel: &Relation,
    levels: &mut Vec<ViewLevel>,
    raw_exprs: &[(u32, Vec<Option<BoundExpr>>)],
    base: Option<Oid>,
) -> Result<ViewInfo> {
    // Compose expressions from the innermost level outwards: substitute each level's references to
    // its FROM entry by the inner level's column expressions (over the base, rt 1).
    let mut inner_cols: Option<Vec<Option<BoundExpr>>> = None;
    for idx in (0..levels.len()).rev() {
        let (from_rt, exprs) = &raw_exprs[idx];
        let from_rt = *from_rt;
        let mut composed: Vec<Option<BoundExpr>> = Vec::with_capacity(exprs.len());
        for e in exprs {
            composed.push(match e {
                Some(e) => subst(e.clone(), from_rt, inner_cols.as_deref()).ok(),
                None => None,
            });
        }
        if let Some(q) = levels[idx].qual.take() {
            levels[idx].qual = match subst(q, from_rt, inner_cols.as_deref()) {
                Ok(q) => Some(q),
                // A view underneath that is not updatable has no column to give. The statement is
                // refused for that view (`check_updatable`), so this condition is never read.
                Err(_) if levels.iter().any(|l| l.stmt_detail.is_some()) => None,
                Err(e) => return Err(e),
            };
        }
        inner_cols = Some(composed);
    }
    let col_exprs = if base.is_some() { inner_cols.unwrap_or_default() } else { vec![None; rel.columns.len()] };
    Ok(ViewInfo { levels: std::mem::take(levels), base, col_exprs })
}

fn nested_view_col_err() -> PgError { PgError::unimplemented("SQL-25", "this column of a nested view in a DML statement") }

/// Rewrite references to range entry `from_rt` (level 0): to `inner[attnum-1]` when the entry is an
/// inner view, else to the base table at rt 1. Sub-queries are walked too (PG `ReplaceVarsFromTargetList`
/// recurses into them): a reference at query depth `d` to level 0 carries `levels_up == d`, and the
/// replacement is moved out by `d` levels the same way.
fn subst(e: BoundExpr, from_rt: u32, inner: Option<&[Option<BoundExpr>]>) -> Result<BoundExpr> {
    if inner.is_none() && from_rt == 1 {
        return Ok(e);
    }
    let mut e = e;
    crate::binder::rule_walk::walk_expr(&mut e, 0, &mut |node: &mut BoundExpr, depth: u32| -> Result<bool> {
        let ExprKind::Column(c) = &node.kind else { return Ok(false) };
        if c.levels_up != depth || c.rt_index != from_rt {
            return Ok(false);
        }
        let attnum = c.attnum;
        let ty = node.ty;
        let replacement = match inner {
            None => BoundExpr::column(depth, 1, attnum, ty),
            Some(cols) => {
                let idx = usize::try_from(attnum).ok().and_then(|a| a.checked_sub(1));
                match idx.and_then(|i| cols.get(i)).cloned().flatten() {
                    Some(r) => {
                        if depth > 0 && r.contains_sublink() {
                            return Err(PgError::unimplemented("SQL-25", "sub-queries in the definition of a nested updatable view"));
                        }
                        super::scope::shift_levels(r, depth)?
                    }
                    None => return Err(nested_view_col_err()),
                }
            }
        };
        *node = replacement;
        Ok(true)
    })?;
    Ok(e)
}

/// Open view `rel` as the target of a DML statement (module docs). Returns the VIEW-shaped target
/// description and the range-table index of the target entry.
pub fn open_view_target(
    b: &mut Binder,
    rel: &Relation,
    alias: Option<&Ident>,
    kind: DmlKind,
    bind_defaults: bool,
) -> Result<(TargetTable, u32)> {
    // A MERGE is refused by PG's rewriter for every relation of the chain that has rules, before any column
    // of the chain is analyzed.
    if b.merge_kinds.is_some() {
        for level in view_chain(b, rel, Some(kind))?.levels {
            super::rule_rewrite::reject_merge(b, level.view_oid)?;
        }
    }
    let info = analyze_view(b, rel, Some(kind))?;
    let alias_name: String = match alias {
        Some(id) => b.ident(id),
        None => rel.name.clone(),
    };
    let env = b.env;
    let base_rel = info.base.and_then(|oid| env.snapshot().relation(oid));
    let mut entry = match base_rel {
        Some(base) => relation_range_entry(b, base, Some(&alias_name), false)?,
        None => relation_range_entry(b, rel, Some(&alias_name), false)?,
    };
    entry.written_alias = alias.is_some();
    entry.visible = true;
    entry.access.select = false;
    entry.access.insert = matches!(kind, DmlKind::Insert | DmlKind::Copy);
    entry.access.update = kind == DmlKind::Update;
    entry.access.delete = kind == DmlKind::Delete;
    let rt = add_range_entry(b, entry)?;
    let schema = env.snapshot().namespace(rel.namespace).map(|n| n.name.clone());
    let mut columns: Vec<NsColumn> = Vec::with_capacity(rel.columns.len());
    for (i, c) in rel.columns.iter().enumerate() {
        let expr = match info.col_exprs.get(i).cloned().flatten() {
            Some(e) => shift_rt(e, rt)?,
            None => BoundExpr::null(c.type_id),
        };
        columns.push(NsColumn { name: c.name.clone(), expr, dropped: c.dropped, hidden_from_star: false });
    }
    b.scope_mut()?.namespace.push(NsItem {
        alias: Some(alias_name),
        schema,
        rt_index: Some(rt),
        columns,
        rel_visible: true,
        cols_visible: true,
        lateral_only: false,
        lateral_ok: false,
        view: Some(ViewRow { oid: rel.oid, rowtype: rel.rowtype }),
        using_alias: false,
        join_row: None,
    });
    let target = build_target_table(b, rel, bind_defaults)?;
    Ok((target, rt))
}

/// Base-table references are bound against rt 1; move them to the statement's target rt.
fn shift_rt(e: BoundExpr, rt: u32) -> Result<BoundExpr> {
    if rt == 1 {
        return Ok(e);
    }
    e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        if let ExprKind::Column(c) = &x.kind
            && c.levels_up == 0 && c.rt_index == 1 {
                return Ok(BoundExpr::column(0, rt, c.attnum, x.ty));
            }
        Ok(x)
    })
}

fn view_relation<'e>(b: &Binder<'e>, oid: Oid) -> Result<&'e Relation> {
    b.env.snapshot().relation(oid).ok_or_else(|| PgError::internal(format!("view {oid} vanished")))
}

fn is_virtual_column(env: &CatalogEnv, table: Oid, attnum: i16) -> bool {
    env.snapshot()
        .relation(table)
        .is_some_and(|r| r.columns.iter().any(|c| c.attnum == attnum && c.generated == Some(GeneratedKind::Virtual)))
}
