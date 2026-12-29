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
use pgarbor_catalog::model::{acl_mode, GeneratedKind, RelKind, TriggerEvent, TriggerTiming};
use pgarbor_catalog::{CatalogEnv, Relation};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use sqlparser::ast::{Ident, Statement};

use super::context::{BindContext, Binder};
use super::from::relation_range_entry;
use super::scope::{add_range_entry, NsColumn, NsItem, ViewRow};
use super::select;
use super::target_table::{build_target_table, DmlKind};
use crate::ir::{
    RowExpr,
    ArbiterSpec, Assignment, BoolExpr, BoolOp, BoundDelete, BoundExpr, BoundInsert, BoundQuery, BoundUpdate, ConflictAction,
    DistinctSpec, ExprKind, FromItem, InsertSource, PseudoRelation, QueryBody, RangeEntry, RangeKind, RulePrivilege,
    TargetTable, TargetWco, WcoKind,
};
use crate::parser;

/// SQLSTATE 55000 `object_not_in_prerequisite_state`.
const NOT_IN_PREREQUISITE_STATE: SqlState = SqlState(*b"55000");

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
                    None => return Err(PgError::unimplemented("SQL-25", "this column of a nested view in a DML statement")),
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

/// PG `error_view_not_updatable` for a view whose only INSTEAD rules are conditional.
pub fn conditional_rule_error(kind: DmlKind, view: &str) -> PgError {
    view_error(kind, false, view, "Views with conditional DO INSTEAD rules are not automatically updatable.")
}

/// PG `error_view_not_updatable`.
pub(super) fn view_error(kind: DmlKind, merge: bool, view: &str, detail: &str) -> PgError {
    let (msg, hint) = match (kind, merge) {
        (DmlKind::Insert | DmlKind::Copy, false) => (
            format!("cannot insert into view \"{view}\""),
            "To enable inserting into the view, provide an INSTEAD OF INSERT trigger or an unconditional ON INSERT DO INSTEAD rule.",
        ),
        (DmlKind::Update, false) => (
            format!("cannot update view \"{view}\""),
            "To enable updating the view, provide an INSTEAD OF UPDATE trigger or an unconditional ON UPDATE DO INSTEAD rule.",
        ),
        (DmlKind::Delete, false) => (
            format!("cannot delete from view \"{view}\""),
            "To enable deleting from the view, provide an INSTEAD OF DELETE trigger or an unconditional ON DELETE DO INSTEAD rule.",
        ),
        (DmlKind::Insert | DmlKind::Copy, true) => (
            format!("cannot insert into view \"{view}\""),
            "To enable inserting into the view using MERGE, provide an INSTEAD OF INSERT trigger.",
        ),
        (DmlKind::Update, true) => (
            format!("cannot update view \"{view}\""),
            "To enable updating the view using MERGE, provide an INSTEAD OF UPDATE trigger.",
        ),
        (DmlKind::Delete, true) => (
            format!("cannot delete from view \"{view}\""),
            "To enable deleting from the view using MERGE, provide an INSTEAD OF DELETE trigger.",
        ),
    };
    PgError::new(NOT_IN_PREREQUISITE_STATE, msg).with_detail(detail).with_hint(hint)
}

fn column_error(kind: DmlKind, col: &str, view: &str, detail: &str) -> PgError {
    let msg = match kind {
        DmlKind::Insert | DmlKind::Copy => format!("cannot insert into column \"{col}\" of view \"{view}\""),
        DmlKind::Update => format!("cannot update column \"{col}\" of view \"{view}\""),
        DmlKind::Delete => format!("cannot delete from column \"{col}\" of view \"{view}\""),
    };
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg).with_detail(detail)
}

/// The rewriter's checks for a statement of `kind` modifying the OUTER view attnums `modified`.
/// `merge`: the statement is a MERGE (hint wording); then `kinds` lists every action kind.
pub fn check_updatable(info: &ViewInfo, kinds: &[DmlKind], merge: bool, modified: &[i16]) -> Result<()> {
    let check_cols = kinds.iter().any(|k| matches!(k, DmlKind::Insert | DmlKind::Update | DmlKind::Copy));
    let mut cols: Vec<i16> = modified.to_vec();
    for (depth, level) in info.levels.iter().enumerate() {
        if let Some(d) = level.stmt_detail {
            let k = kinds.first().copied().unwrap_or(DmlKind::Update);
            return Err(view_error(k, merge, &level.view_name, d));
        }
        if check_cols && !level.has_updatable_col {
            let k = kinds.iter().copied().find(|k| *k != DmlKind::Delete).unwrap_or(DmlKind::Update);
            return Err(view_error(k, merge, &level.view_name, "Views that have no updatable columns are not automatically updatable."));
        }
        // An INSERT also writes the columns that a view underneath has a default for.
        if depth > 0 && kinds.contains(&DmlKind::Insert) {
            for a in &level.default_cols {
                if !cols.contains(a) {
                    cols.push(*a);
                }
            }
        }
        let mut next: Vec<i16> = Vec::with_capacity(cols.len());
        for a in &cols {
            let idx = usize::try_from(*a).ok().and_then(|x| x.checked_sub(1)).unwrap_or(usize::MAX);
            if let Some(Some(d)) = level.col_details.get(idx) {
                let name = level.col_names.get(idx).cloned().unwrap_or_default();
                let k = kinds.iter().copied().find(|k| *k != DmlKind::Delete).unwrap_or(DmlKind::Update);
                if merge {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("cannot merge into column \"{name}\" of view \"{}\"", level.view_name),
                    )
                    .with_detail(*d));
                }
                return Err(column_error(k, &name, &level.view_name, d));
            }
            if let Some(Some(m)) = level.col_map.get(idx) {
                next.push(*m);
            }
        }
        cols = next;
    }
    Ok(())
}

/// The WITH CHECK OPTIONs of the view chain (PG `rewriteTargetView`: innermost first), over rt 1.
pub fn view_wcos(info: &ViewInfo) -> Vec<TargetWco> {
    let mut out: Vec<TargetWco> = Vec::new();
    let mut cascaded = false;
    for level in &info.levels {
        let has = level.check_option.is_some() || cascaded;
        if level.check_option.as_deref() == Some("cascaded") {
            cascaded = true;
        }
        if has && (cascaded || level.qual.is_some()) {
            let expr = level.qual.clone().unwrap_or_else(|| BoundExpr::bool_const(true));
            out.insert(0, TargetWco { kind: WcoKind::ViewCheck, relname: level.view_name.clone(), polname: None, expr });
        }
    }
    out
}

/// What the existing row of an `ON CONFLICT DO UPDATE` must satisfy: every view's condition, innermost
/// first, with or without a check option.
fn view_conflict_wcos(info: &ViewInfo) -> impl Iterator<Item = TargetWco> + '_ {
    info.levels.iter().rev().filter_map(|level| {
        let expr = level.qual.clone()?;
        Some(TargetWco { kind: WcoKind::ViewConflict, relname: level.view_name.clone(), polname: None, expr })
    })
}

/// The conditions of the views, over rt `rt`.
#[derive(Default)]
struct ViewQuals {
    /// Those of `security_barrier` views, one for each security level: that of an outer view comes after
    /// those of the views underneath.
    barrier: Vec<BoundExpr>,
    /// Those of the other views, outermost first. They belong to the WHERE clause of the statement.
    plain: Vec<BoundExpr>,
}

fn view_quals(info: &ViewInfo, rt: u32) -> Result<ViewQuals> {
    let mut out = ViewQuals::default();
    for level in &info.levels {
        let Some(q) = &level.qual else { continue };
        let q = shift_rt(q.clone(), rt)?;
        if level.barrier {
            out.barrier.insert(0, q);
        } else {
            out.plain.push(q);
        }
    }
    Ok(out)
}

fn and_all(mut parts: Vec<BoundExpr>) -> Option<BoundExpr> {
    match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(BoundExpr::new(
            ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args: parts })),
            pgarbor_types::TypeId::BOOL,
        )),
    }
}

/// Move the column defaults of the view at `level` onto the base columns.
fn overlay_defaults(tt: &mut TargetTable, info: &ViewInfo, level: usize, view_tt: &TargetTable) {
    for vc in view_tt.columns.iter().filter(|c| !c.dropped) {
        if let (Some(d), Some(ba)) = (&vc.default, info.base_attnum_from(level, vc.attnum))
            && let Some(bc) = tt.columns.get_mut((ba as usize).saturating_sub(1)) {
                bc.default = Some(d.clone());
            }
    }
}

/// Base `TargetTable` with the column defaults of every view on the way moved onto the base columns.
fn base_target(b: &mut Binder, info: &ViewInfo, view_tt: &TargetTable, bind_defaults: bool) -> Result<TargetTable> {
    // A view with no base table is not automatically updatable; modifying MERGE actions are rejected
    // with 55000 in `rewrite_merge` before reaching here. In PG 18.7 (`rewriteHandler.c:2581-2585,3219`),
    // a DO NOTHING-only MERGE skips `rewriteTargetView` and succeeds, which needs a non-triggered view
    // target that PGArbor's planner (`build_merge.rs`) cannot read yet.
    let base_oid = info.base.ok_or_else(|| PgError::unimplemented("SQL-25", "a MERGE into a view that has no base table"))?;
    let env = b.env;
    let base = env.snapshot().relation(base_oid).ok_or_else(|| PgError::internal("view base table vanished"))?;
    let mut tt = build_target_table(b, base, bind_defaults)?;
    if base.kind == RelKind::View {
        tt.check_as = info.levels.last().and_then(|l| l.runs_as);
    }
    // The outermost view that has a default for a column decides it.
    if bind_defaults {
        for (depth, level) in info.levels.iter().enumerate().skip(1).rev() {
            if !level.default_cols.is_empty() {
                let view = view_relation(b, level.view_oid)?;
                let inner = build_target_table(b, view, true)?;
                overlay_defaults(&mut tt, info, depth, &inner);
            }
        }
    }
    overlay_defaults(&mut tt, info, 0, view_tt);
    Ok(tt)
}

/// Privileges of a statement retargeted from a view to `tt` (PG `rewriteTargetView`): the role that runs
/// it needs them on that view, and the owner of each view (the caller for `security_invoker`) needs the
/// same ones on the relation below, where reading takes every column the view selects. `writes` holds the
/// privileges for writing with the view attnums they cover; `entry` is the target's range entry.
fn require_levels(info: &ViewInfo, tt: &mut TargetTable, entry: Option<&mut RangeEntry>, mut writes: Vec<(u32, Vec<i16>)>) -> Result<()> {
    let entry = entry.ok_or_else(|| PgError::internal("view DML: target range entry missing"))?;
    if entry.access.select {
        writes.push((acl_mode::SELECT, std::mem::take(&mut entry.access.select_cols)));
    }
    // The base relation is read as the innermost view reads it, whatever the statement says of the view.
    if let (RangeKind::Relation { only, .. }, Some(level)) = (&mut entry.kind, info.levels.last()) {
        *only = level.from_only;
    }
    let mut check_as = entry.access.check_as;
    for level in &info.levels {
        for (mode, columns) in &mut writes {
            tt.requires.push(RulePrivilege { table: level.view_oid, mode: *mode, columns: columns.clone(), check_as });
            *columns = if *mode == acl_mode::SELECT {
                level.read_cols.clone()
            } else {
                let below = |a: &i16| usize::try_from(*a - 1).ok().and_then(|i| level.col_map.get(i).copied().flatten());
                columns.iter().filter_map(below).collect()
            };
        }
        check_as = level.runs_as;
    }
    // The target is now the relation of the innermost view's query, under the name it has there.
    if let Some(level) = info.levels.last() {
        entry.alias.clone_from(&level.from_alias);
    }
    entry.access.check_as = check_as;
    entry.access.select_cols = writes.pop().filter(|_| entry.access.select).map(|(_, read)| read).unwrap_or_default();
    tt.check_as = check_as;
    Ok(())
}

fn range_entry(range_table: &mut [RangeEntry], rt: u32) -> Option<&mut RangeEntry> {
    range_table.get_mut((rt as usize).wrapping_sub(1))
}

fn map_attnum(info: &ViewInfo, a: i16) -> Result<i16> {
    info.base_attnum(a).ok_or_else(|| PgError::internal("view column is not updatable"))
}

/// `SetToDefault{view attnum}` -> `SetToDefault{base attnum}` inside `e`.
fn map_defaults(info: &ViewInfo, e: BoundExpr) -> Result<BoundExpr> {
    e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        if let ExprKind::SetToDefault { attnum } = &x.kind {
            let a = map_attnum(info, *attnum)?;
            return Ok(BoundExpr::new(ExprKind::SetToDefault { attnum: a }, x.ty));
        }
        Ok(x)
    })
}

/// What an `ON CONFLICT DO UPDATE` writes.
struct Arbitration {
    assigned: Vec<i16>,
}

fn arbitration(ins: &BoundInsert) -> Option<Arbitration> {
    match &ins.on_conflict.as_ref()?.action {
        ConflictAction::DoUpdate { assignments, .. } => Some(Arbitration {
            assigned: assignments.iter().flat_map(|a| a.targets.iter().map(|t| t.attnum)).collect(),
        }),
        ConflictAction::DoNothing => None,
    }
}

/// Spell out every whole-row reference to range entry `rt`, a row of the view, as a row of the view's
/// columns (PG `ReplaceVarFromTargetList`), for [`substitute_view_columns`] to map one by one.
fn expand_whole_rows(info: &ViewInfo, names: &[String], expr: &mut BoundExpr, rt: u32) -> Result<()> {
    super::rule_walk::walk_expr(expr, 0, &mut |e: &mut BoundExpr, depth: u32| -> Result<bool> {
        if !matches!(&e.kind, ExprKind::Column(c) if c.levels_up == depth && c.rt_index == rt && c.attnum == 0) {
            return Ok(false);
        }
        let mut args = Vec::with_capacity(info.col_exprs.len());
        for (attnum, column) in (1..).zip(&info.col_exprs) {
            let Some(column) = column else {
                return Err(PgError::unimplemented("SQL-25", "this view column in ON CONFLICT"));
            };
            args.push(BoundExpr::column(depth, rt, attnum, column.ty));
        }
        let row = RowExpr { args, names: names.to_vec(), explicit_cast: false, join_alias: None, version: None };
        *e = BoundExpr::new(ExprKind::Row(Box::new(row)), e.ty);
        // The new references are still to be substituted, by the caller's next pass.
        Ok(true)
    })
}

/// Replace every reference to a view column of range entry `rt`, at any sub-query depth, by the
/// base-table expression behind that column.
fn substitute_view_columns(info: &ViewInfo, expr: &mut BoundExpr, rt: u32) -> Result<()> {
    super::rule_walk::walk_expr(expr, 0, &mut |e: &mut BoundExpr, depth: u32| -> Result<bool> {
        let attnum = match &e.kind {
            ExprKind::Column(c) if c.levels_up == depth && c.rt_index == rt && c.attnum >= 1 => c.attnum,
            _ => return Ok(false),
        };
        let column = (attnum as usize).checked_sub(1).and_then(|i| info.col_exprs.get(i).cloned().flatten());
        let Some(mut column) = column.filter(|c| !c.contains_sublink()) else {
            return Err(PgError::unimplemented("SQL-25", "this view column in ON CONFLICT"));
        };
        super::rule_walk::walk_expr(&mut column, 0, &mut |inner: &mut BoundExpr, _| -> Result<bool> {
            if let ExprKind::Column(c) = &mut inner.kind
                && c.levels_up == 0 {
                    c.levels_up = depth;
                    c.rt_index = rt;
                }
            Ok(false)
        })?;
        *e = column;
        Ok(true)
    })
}

/// Move `ON CONFLICT` of an INSERT through a view onto the base table (PG `rewriteTargetView`): the
/// inference columns, the SET targets and the `excluded` references name view columns. References to the
/// existing row are already bound to base columns.
fn rewrite_on_conflict(
    b: &mut Binder,
    info: &ViewInfo,
    view_columns: &[String],
    base: &TargetTable,
    ins: &mut BoundInsert,
) -> Result<()> {
    let Some(oc) = ins.on_conflict.as_mut() else { return Ok(()) };
    if let ArbiterSpec::Inferred { elements, predicate, quals } = &mut oc.arbiter.spec {
        // The inference elements and predicate were bound over the view's columns (rt 1).
        let mut attnums: Vec<i16> = Vec::with_capacity(elements.len());
        let mut exprs: Vec<BoundExpr> = Vec::new();
        for element in elements.iter_mut() {
            substitute_view_columns(info, element, 1)?;
            match &element.kind {
                ExprKind::Column(c) if c.levels_up == 0 && c.attnum >= 1 => {
                    if !attnums.contains(&c.attnum) {
                        attnums.push(c.attnum);
                    }
                }
                _ => {
                    if !exprs.contains(element) {
                        exprs.push(element.clone());
                    }
                }
            }
        }
        if let Some(predicate) = predicate.as_mut() {
            substitute_view_columns(info, predicate, 1)?;
        }
        attnums.sort_unstable();
        oc.arbiter.indexes = super::on_conflict::match_arbiters(b, base, &attnums, &exprs, predicate.as_ref(), (elements, quals))?;
    }
    let excluded_rt = oc.excluded_rt;
    let ConflictAction::DoUpdate { assignments, where_ } = &mut oc.action else { return Ok(()) };
    let to_base = |mut e: BoundExpr| -> Result<BoundExpr> {
        expand_whole_rows(info, view_columns, &mut e, excluded_rt)?;
        substitute_view_columns(info, &mut e, excluded_rt)?;
        Ok(e)
    };
    for a in assignments.iter_mut() {
        let v = std::mem::replace(&mut a.value, BoundExpr::bool_const(false));
        a.value = to_base(v)?;
    }
    map_assignments(info, assignments)?;
    if let Some(w) = where_.take() {
        *where_ = Some(to_base(w)?);
    }
    // `excluded` holds a proposed base-table row.
    let env = b.env;
    let rel = env.snapshot().relation(base.oid).ok_or_else(|| PgError::internal("view base table vanished"))?;
    let mut entry = relation_range_entry(b, rel, Some("excluded"), false)?;
    if let RangeKind::Relation { pseudo, .. } = &mut entry.kind {
        *pseudo = Some(PseudoRelation::Excluded);
    }
    let slot = (excluded_rt as usize).checked_sub(1).and_then(|i| ins.range_table.get_mut(i));
    *slot.ok_or_else(|| PgError::internal("binder: excluded range entry missing"))? = entry;
    Ok(())
}

/// For `evaluate_then_fold` on a view target: the view chain, its effective base `TargetTable`
/// (with defaults overlaid from innermost to outermost), and which base attnums have a non-NULL
/// default on any view level; `None` when the view takes the statement as written or is not auto-updatable.
pub(super) fn insert_base(b: &mut Binder, view_tt: &TargetTable) -> Result<Option<(ViewInfo, TargetTable, Vec<i16>)>> {
    let view = view_relation(b, view_tt.oid)?.clone();
    if super::rule_rewrite::takes_view_as_written(b, &view, DmlKind::Insert) {
        return Ok(None);
    }
    let info = analyze_view(b, &view, Some(DmlKind::Insert))?;
    if info.base.is_none() {
        return Ok(None);
    }
    let base_oid = info.base.ok_or_else(|| PgError::internal("view base vanished"))?;
    let base = b.env.snapshot().relation(base_oid).ok_or_else(|| PgError::internal("view base table vanished"))?;
    let mut tt = build_target_table(b, base, true)?;
    let mut view_defs = Vec::new();
    let mark = |defs: &mut Vec<i16>, tt: &mut TargetTable, level: usize, vtt: &TargetTable| {
        for vc in vtt.columns.iter().filter(|c| !c.dropped) {
            if let (Some(d), Some(ba)) = (&vc.default, info.base_attnum_from(level, vc.attnum))
                && let Some(bc) = tt.columns.get_mut((ba as usize).saturating_sub(1))
            {
                bc.default = Some(d.clone());
                if !defs.contains(&ba) { defs.push(ba); }
            }
        }
    };
    if base.kind == RelKind::View { tt.check_as = info.levels.last().and_then(|l| l.runs_as); }
    for (depth, level) in info.levels.iter().enumerate().skip(1).rev() {
        if !level.default_cols.is_empty() {
            let v = view_relation(b, level.view_oid)?;
            let inner = build_target_table(b, v, true)?;
            mark(&mut view_defs, &mut tt, depth, &inner);
        }
    }
    mark(&mut view_defs, &mut tt, 0, view_tt);
    Ok(Some((info, tt, view_defs)))
}

/// INSERT into a view (module docs).
pub fn rewrite_insert(b: &mut Binder, ins: &mut BoundInsert) -> Result<()> {
    let view = view_relation(b, ins.target.oid)?.clone();
    let info = analyze_view(b, &view, Some(DmlKind::Insert))?;
    super::rule_rewrite::check_auto_update(b, &info, DmlKind::Insert)?;
    // Columns the statement writes: supplied ones and omitted ones that have a view default.
    let mut modified: Vec<i16> = ins.columns.clone();
    for c in ins.target.live_columns() {
        if !modified.contains(&c.attnum) && c.default.is_some() {
            modified.push(c.attnum);
        }
    }
    let mut kinds = vec![DmlKind::Insert];
    let do_update = arbitration(ins).is_some();
    if let Some(Arbitration { assigned, .. }) = arbitration(ins) {
        kinds.push(DmlKind::Update);
        modified.extend(assigned);
    }
    check_updatable(&info, &kinds, false, &modified)?;
    let mut tt = base_target(b, &info, &ins.target, true)?;
    tt.wco = view_wcos(&info);
    if do_update {
        tt.wco.extend(view_conflict_wcos(&info));
    }
    let mut writes = vec![(acl_mode::INSERT, ins.columns.clone())];
    if let Some(Arbitration { assigned }) = arbitration(ins) {
        writes.push((acl_mode::UPDATE, assigned));
    }
    require_levels(&info, &mut tt, ins.range_table.first_mut(), writes)?;
    let view_columns: Vec<String> = view.columns.iter().map(|c| c.name.clone()).collect();
    rewrite_on_conflict(b, &info, &view_columns, &tt, ins)?;
    let mut cols = Vec::with_capacity(ins.columns.len());
    // The view's own default of each written column: it is the value `DEFAULT` stands for.
    let mut view_defaults = Vec::with_capacity(ins.columns.len());
    for a in &ins.columns {
        cols.push(map_attnum(&info, *a)?);
        view_defaults.push(ins.target.column(*a).and_then(|c| c.default.clone()));
    }
    check_distinct_base_columns(b, &info, &cols)?;
    ins.columns = cols;
    if let InsertSource::Values(rows) = &mut ins.source {
        for row in rows.iter_mut() {
            for cell in row.iter_mut() {
                let e = std::mem::replace(cell, BoundExpr::bool_const(false));
                *cell = map_defaults(&info, e)?;
            }
            // The base table's identity / generated column rules apply to what the view passes down.
            if row.len() == ins.columns.len() {
                for ((cell, attnum), view_default) in row.iter_mut().zip(ins.columns.iter()).zip(&view_defaults) {
                    // A view default is a supplied value to the column underneath, which may refuse it.
                    if let (ExprKind::SetToDefault { .. }, Some(value)) = (&cell.kind, view_default) {
                        super::insert::bind_value_cell(&tt, *attnum, value.clone(), ins.overriding)?;
                    }
                    let e = std::mem::replace(cell, BoundExpr::bool_const(false));
                    *cell = super::insert::bind_value_cell(&tt, *attnum, e, ins.overriding)?;
                }
            }
        }
    }
    ins.target = tt;
    Ok(())
}

/// PG `rewriteTargetListIU`: view columns that write one base column are a repeated assignment, reported
/// under the base column's name (the target list is by then in terms of the base table).
fn check_distinct_base_columns(b: &Binder, info: &ViewInfo, base_attnums: &[i16]) -> Result<()> {
    for (i, attnum) in base_attnums.iter().enumerate() {
        if base_attnums[..i].contains(attnum) {
            let name = info
                .base
                .and_then(|oid| b.env.snapshot().relation(oid))
                .and_then(|r| r.columns.iter().find(|c| c.attnum == *attnum))
                .map(|c| c.name.clone())
                .unwrap_or_default();
            return Err(crate::diag::multiple_assignments(&name, None));
        }
    }
    Ok(())
}

fn map_assignments(info: &ViewInfo, assignments: &mut [Assignment]) -> Result<()> {
    for a in assignments.iter_mut() {
        for t in a.targets.iter_mut() {
            t.attnum = map_attnum(info, t.attnum)?;
        }
        let v = std::mem::replace(&mut a.value, BoundExpr::bool_const(false));
        a.value = map_defaults(info, v)?;
    }
    Ok(())
}

/// Resolve `SET column = DEFAULT` against the view itself: unlike an INSERT, which leaves an omitted column to
/// the relation underneath, an UPDATE sets a view column without a default of its own to NULL (PG
/// `rewriteTargetListIU`).
fn resolve_update_defaults(view_tt: &TargetTable, assignments: &mut [Assignment]) -> Result<()> {
    for a in assignments.iter_mut() {
        let v = std::mem::replace(&mut a.value, BoundExpr::bool_const(false));
        a.value = v.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            let ExprKind::SetToDefault { attnum } = &x.kind else { return Ok(x) };
            let default = view_tt.column(*attnum).and_then(|c| c.default.clone());
            Ok(default.unwrap_or_else(|| BoundExpr::null(x.ty)))
        })?;
    }
    Ok(())
}

/// UPDATE of a view (module docs).
pub fn rewrite_update(b: &mut Binder, upd: &mut BoundUpdate) -> Result<()> {
    let view = view_relation(b, upd.target.oid)?.clone();
    let info = analyze_view(b, &view, Some(DmlKind::Update))?;
    super::rule_rewrite::check_auto_update(b, &info, DmlKind::Update)?;
    let modified: Vec<i16> = upd.assignments.iter().flat_map(|a| a.targets.iter().map(|t| t.attnum)).collect();
    check_updatable(&info, &[DmlKind::Update], false, &modified)?;
    let mut tt = base_target(b, &info, &upd.target, true)?;
    tt.wco = view_wcos(&info);
    let entry = range_entry(&mut upd.range_table, upd.target_rt);
    require_levels(&info, &mut tt, entry, vec![(acl_mode::UPDATE, modified)])?;
    resolve_update_defaults(&upd.target, &mut upd.assignments)?;
    map_assignments(&info, &mut upd.assignments)?;
    let base_targets: Vec<i16> = upd.assignments.iter().flat_map(|a| a.targets.iter().map(|t| t.attnum)).collect();
    check_distinct_base_columns(b, &info, &base_targets)?;
    let quals = view_quals(&info, upd.target_rt)?;
    upd.where_ = and_all(quals.plain.into_iter().chain(upd.where_.take()).collect());
    upd.policies = quals.barrier;
    upd.target = tt;
    Ok(())
}

/// DELETE from a view (module docs).
pub fn rewrite_delete(b: &mut Binder, del: &mut BoundDelete) -> Result<()> {
    let view = view_relation(b, del.target.oid)?.clone();
    let info = analyze_view(b, &view, Some(DmlKind::Delete))?;
    super::rule_rewrite::check_auto_update(b, &info, DmlKind::Delete)?;
    check_updatable(&info, &[DmlKind::Delete], false, &[])?;
    let mut tt = base_target(b, &info, &del.target, false)?;
    let entry = range_entry(&mut del.range_table, del.target_rt);
    require_levels(&info, &mut tt, entry, vec![(acl_mode::DELETE, Vec::new())])?;
    let quals = view_quals(&info, del.target_rt)?;
    del.where_ = and_all(quals.plain.into_iter().chain(del.where_.take()).collect());
    del.policies = quals.barrier;
    del.target = tt;
    Ok(())
}

/// MERGE into a view (module docs): the view quals restrict the target rows.
pub fn rewrite_merge(b: &mut Binder, m: &mut crate::ir::BoundMerge) -> Result<()> {
    use crate::ir::MergeActionKind;
    let view = view_relation(b, m.target.oid)?.clone();
    // PG refuses a MERGE into a relation with rules before it looks at the view's columns, so the outer view
    // is checked before the chain is analysed; the relations below it are checked after.
    super::rule_rewrite::reject_merge(b, view.oid)?;
    // PG refuses a MERGE into any relation of the chain that has rules, the outer view first.
    for level in view_chain(b, &view, None)?.levels {
        super::rule_rewrite::reject_merge(b, level.view_oid)?;
    }
    // A view underneath whose triggers carry out every change of the statement takes it, so the chain
    // ends there.
    let changes: Vec<DmlKind> = m
        .whens
        .iter()
        .filter_map(|w| match w.action {
            MergeActionKind::Update { .. } => Some(DmlKind::Update),
            MergeActionKind::Insert { .. } => Some(DmlKind::Insert),
            MergeActionKind::Delete => Some(DmlKind::Delete),
            MergeActionKind::DoNothing => None,
        })
        .collect();
    let first = changes.first().copied();
    let saved = b.merge_kinds.replace(changes);
    let info = analyze_view(b, &view, first);
    b.merge_kinds = saved;
    let info = info?;
    let mut kinds: Vec<DmlKind> = Vec::new();
    let mut modified: Vec<i16> = Vec::new();
    let mut writes: Vec<(u32, Vec<i16>)> = Vec::new();
    for w in &m.whens {
        match &w.action {
            MergeActionKind::Update { assignments } => {
                kinds.push(DmlKind::Update);
                let assigned: Vec<i16> = assignments.iter().flat_map(|a| a.targets.iter().map(|t| t.attnum)).collect();
                modified.extend(&assigned);
                writes.push((acl_mode::UPDATE, assigned));
            }
            MergeActionKind::Insert { columns, .. } => {
                kinds.push(DmlKind::Insert);
                modified.extend(columns.iter().copied());
                writes.push((acl_mode::INSERT, columns.clone()));
            }
            MergeActionKind::Delete => {
                kinds.push(DmlKind::Delete);
                writes.push((acl_mode::DELETE, Vec::new()));
            }
            MergeActionKind::DoNothing => {}
        }
    }
    for level in &info.levels {
        let triggered = |k: &DmlKind| super::rule_rewrite::has_instead_of_trigger(b, level.view_oid, *k);
        if !kinds.iter().any(triggered) {
            continue;
        }
        // PG first asks whether the view is updatable at all, for the first action that no trigger takes.
        if let (Some(d), Some(k)) = (level.stmt_detail, kinds.iter().copied().find(|k| !triggered(k))) {
            return Err(view_error(k, true, &level.view_name, d));
        }
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot merge into view \"{}\"", level.view_name))
            .with_detail("MERGE is not supported for views with INSTEAD OF triggers for some actions but not all.")
            .with_hint("To enable merging into the view, either provide a full set of INSTEAD OF triggers or drop the existing INSTEAD OF triggers."));
    }
    // PG rewrites a MERGE once per action: DO NOTHING changes no view, so with only such actions no view
    // needs to be updatable. Otherwise PG reports the first action kind whose view support is missing;
    // DELETE needs no columns.
    if !kinds.is_empty() {
        for level in &info.levels {
            if let Some(d) = level.stmt_detail {
                let k = kinds.first().copied().unwrap_or(DmlKind::Update);
                return Err(view_error(k, true, &level.view_name, d));
            }
        }
        check_updatable(&info, &kinds, true, &modified)?;
    }
    let mut tt = base_target(b, &info, &m.target, true)?;
    tt.wco = view_wcos(&info);
    require_levels(&info, &mut tt, range_entry(&mut m.range_table, m.target_rt), writes)?;
    for w in m.whens.iter_mut() {
        match &mut w.action {
            MergeActionKind::Update { assignments } => {
                resolve_update_defaults(&m.target, assignments)?;
                map_assignments(&info, assignments)?;
            }
            MergeActionKind::Insert { columns, values, .. } => {
                for a in columns.iter_mut() {
                    *a = map_attnum(&info, *a)?;
                }
                for v in values.iter_mut() {
                    let e = std::mem::replace(v, BoundExpr::bool_const(false));
                    *v = map_defaults(&info, e)?;
                }
            }
            _ => {}
        }
    }
    let mut quals = view_quals(&info, m.target_rt)?;
    // The triggers of a view underneath take the rows that the other views' conditions leave: those of
    // `security_barrier` views get lost on the way, as in PostgreSQL 18.7 (`rewriteTargetView` hands them to the
    // target's range entry, and `ApplyRetrieveRule` drops them there).
    if view_relation(b, tt.oid)?.kind == RelKind::View {
        quals.barrier.clear();
    }
    quals.barrier.append(&mut quals.plain);
    m.target_quals = quals.barrier;
    // The pseudo `old`/`new` entries keep the VIEW's column numbering; RETURNING through them is not
    // remapped yet.
    m.target = tt;
    Ok(())
}

fn is_virtual_column(env: &CatalogEnv, table: Oid, attnum: i16) -> bool {
    env.snapshot()
        .relation(table)
        .is_some_and(|r| r.columns.iter().any(|c| c.attnum == attnum && c.generated == Some(GeneratedKind::Virtual)))
}
