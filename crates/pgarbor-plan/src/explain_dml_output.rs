//! DML/scan output derivation, value-text helpers, and MERGE join output shaping for EXPLAIN.

use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, ColumnRef, ExprKind, SubLinkKind};
use pgarbor_types::TypeId;

use super::expr::{column_collation, render_with_windows, scan_term, strip_redundant_collate, Known, Scope, WindowText};
use super::props::is_values_name;
use crate::context::PlannerState;
use crate::explain_scan::{over_input, terms_level};
use crate::plan::{InsertSpec, ModifyOp, NodeKind, PlanNode, ProjectNode, ShownProject};

/// The values of merged sub-queries that a projection computes ([`crate::placeholder`]).
pub(super) fn computed_columns(st: &PlannerState<'_>, level: u32, vars: &[BoundExpr], exprs: &[BoundExpr]) -> Vec<(BoundExpr, BoundExpr)> {
    let is_name = |v: &BoundExpr| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && st.computed.contains_key(&(level, c.rt_index)));
    vars.iter().zip(exprs).filter(|(v, e)| v != e && is_name(v)).map(|(v, e)| (v.clone(), e.clone())).collect()
}

/// `e` with bare and with qualified column names.
pub(super) fn both_texts(st: &PlannerState<'_>, e: &BoundExpr, sc: Scope<'_>, windows: &[(BoundExpr, WindowText)]) -> Result<(String, String)> {
    let bare = render_with_windows(st, e, Scope { qualify: false, ..sc }, windows.to_vec())?;
    Ok((bare, render_with_windows(st, e, Scope { qualify: true, ..sc }, windows.to_vec())?))
}

fn is_values(st: &PlannerState<'_>, level: u32, rt_index: u32) -> bool {
    let names = st.range_names.get(level as usize);
    let entry = names.zip((rt_index as usize).checked_sub(1)).and_then(|(names, at)| names.get(at));
    entry.is_some_and(|(name, _)| is_values_name(name))
}

/// Those of the values `vars` that are more than a column, and how a node above calls them: as the inputs `below` do, or
/// as they are computed in `scope`. `computed` tells whether this node computes a column of a sub-select without a node.
pub(super) fn values_of(
    st: &PlannerState<'_>,
    vars: &[BoundExpr],
    below: &[Known],
    scope: Scope<'_>,
    windows: &[(BoundExpr, WindowText)],
    computed: &dyn Fn(&BoundExpr) -> bool,
) -> Result<Vec<Known>> {
    let mask = crate::agg::grouping_mask();
    let level = scope.level;
    let mut out: Vec<Known> = Vec::new();
    for v in vars.iter().filter(|v| **v != mask) {
        if let Some(known) = below.iter().find(|k| k.level == level && k.expr == *v) {
            out.push(known.clone());
            continue;
        }
        // A redundant Collate wrapper over a plain column simplifies back to that column (`applyRelabelType`),
        // so it must not be wrapped in parentheses as a computed expression.
        if matches!(strip_redundant_collate(st, level, v).as_ref().map(|e| &e.kind), Some(ExprKind::Column(_))) {
            continue;
        }
        let (bare, qualified) = match &v.kind {
            ExprKind::Const(_) => continue,
            ExprKind::Column(c) if c.attnum == 0 && is_values(st, level, c.rt_index) => both_texts(st, v, scope, windows)?,
            // The value of a merged sub-query, computed in the target list of this node.
            ExprKind::Column(c) if c.levels_up == 0 && st.computed.contains_key(&(level, c.rt_index)) => {
                let known = |c: ColumnRef| out.iter().chain(below).any(|k| k.level == level && matches!(&k.expr.kind, ExprKind::Column(x) if *x == c));
                both_texts(st, &crate::placeholder::spread(st, level, v.clone(), &known)?, scope, windows)?
            }
            ExprKind::Column(c) => match scan_term(st, level, c) {
                Some(term) if !term.simple && computed(v) => (term.bare.clone(), term.qualified.clone()),
                _ => continue,
            },
            _ => both_texts(st, v, scope, windows)?,
        };
        out.push(Known { level, expr: v.clone(), bare: format!("({bare})"), qualified: format!("({qualified})") });
    }
    Ok(out)
}

/// Whether `node` only takes the resjunk columns off its query level's result (`sort_limit`). PG leaves that to
/// the executor, so the nodes below show them.
pub(crate) fn drops_junk(node: &PlanNode) -> bool {
    let NodeKind::Project(p) = &node.kind else { return false };
    let result = match &p.input.kind {
        NodeKind::Sort(_) | NodeKind::Limit(_) | NodeKind::Distinct(_) | NodeKind::ProjectSet(_) => true,
        NodeKind::Project(targets) if targets.scan.is_none() => {
            matches!(targets.shown, Some(ShownProject::Result))
                || matches!(targets.input.kind, NodeKind::WindowAgg(_) | NodeKind::Sort(_))
        }
        _ => false,
    };
    result
        && p.scan.is_none()
        && node.level == p.input.level
        && p.exprs.len() < p.input.width()
        && p.exprs.iter().enumerate().all(|(i, e)| matches!(&e.kind, ExprKind::InputRef(slot) if *slot as usize == i))
}

/// The output of the scan under a DELETE or UPDATE, as PostgreSQL's target list has it: a DELETE reads back the
/// row by its row identity alone; an UPDATE computes the new values of the columns it sets, then the row identity.
pub(super) fn dml_scan_output(
    op: ModifyOp,
    slot: Option<u32>,
    assigns: &[(i16, BoundExpr)],
    insert: Option<&InsertSpec>,
    child: &PlanNode,
    inherited: bool,
) -> Option<(Vec<BoundExpr>, u32)> {
    if matches!(op, ModifyOp::Insert) {
        return insert.and_then(|spec| insert_output(spec, child));
    }
    // The dummy relation in place of the scan has PostgreSQL's target list too.
    let dummy = matches!(&child.kind, NodeKind::Result(r) if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const));
    // The `Result` that `show_inherited_projection` puts above the scan or `Append` has the target list the scan would have.
    let child = match &child.kind {
        NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Result)) => &p.input,
        _ => child,
    };
    if !is_plain_scan(child) && !dummy && !matches!(&child.kind, NodeKind::Append(_)) {
        return None;
    }
    let rowid = child.vars.get(slot? as usize)?.clone();
    let mut exprs = match op {
        ModifyOp::Delete => Vec::new(),
        ModifyOp::Update => {
            let mut sorted: Vec<&(i16, BoundExpr)> = assigns.iter().collect();
            sorted.sort_by_key(|(attnum, _)| *attnum);
            let mut values: Vec<BoundExpr> = sorted.into_iter().map(|(_, value)| over_input(value, child)).collect();
            let sources = row_sources(&values);
            values.extend(sources);
            values
        }
        ModifyOp::Insert | ModifyOp::Merge => return None,
    };
    // An inheritance tree with no member left has no row identity to hand up.
    if dummy && inherited {
        exprs.push(BoundExpr::null(TypeId::OID));
        exprs.push(BoundExpr::null(rowid.ty));
    } else {
        // PG `add_row_identity_columns`: `tableoid` tells which table of an inheritance tree a row is in.
        if let ExprKind::Column(c) = &rowid.kind
            && inherited
        {
            exprs.push(BoundExpr::column(0, c.rt_index, -6, TypeId::OID));
        }
        exprs.push(rowid);
    }
    Some((exprs, terms_level(child)))
}

/// What PostgreSQL's target list of an UPDATE has after the new column values: one hidden entry per `SET (a, b) =
/// (SELECT ..)`, which runs the sub-select anew for each row (`MULTIEXPR_SUBLINK`). One that reads nothing of the row
/// is an init plan and leaves a null behind.
pub(super) fn row_sources(values: &[BoundExpr]) -> Vec<BoundExpr> {
    // Only a column the new value takes from the sub-select counts: a row comparison inside a value reads the
    // columns of its sub-plan in the same way.
    fn find(value: &BoundExpr, found: &mut std::collections::BTreeMap<u32, BoundExpr>) {
        match &value.kind {
            ExprKind::FieldSelect(f) => match &f.arg.kind {
                ExprKind::SubPlan(p) if p.kind == SubLinkKind::Row && p.test.is_none() => {
                    let entry = if p.args.is_empty() { BoundExpr::null(f.arg.ty) } else { f.arg.clone() };
                    found.insert(p.plan_id, entry);
                }
                _ => find(&f.arg, found),
            },
            ExprKind::FieldAssign(f) => {
                find(&f.container, found);
                find(&f.value, found);
            }
            ExprKind::SubscriptAssign(s) => {
                find(&s.container, found);
                find(&s.value, found);
            }
            _ => {}
        }
    }
    let mut found = std::collections::BTreeMap::new();
    for value in values {
        find(value, &mut found);
    }
    found.into_values().collect()
}

/// The output of the input of an INSERT, as PostgreSQL's target list has it: every column of the table in order, the
/// values the statement supplies and the defaults of the others (`NULL` for a column with none).
fn insert_output(ins: &InsertSpec, child: &PlanNode) -> Option<(Vec<BoundExpr>, u32)> {
    if !ins.generated.is_empty() || !ins.supplied_checks.is_empty() {
        return None;
    }
    let last = ins.columns.iter().chain(ins.defaults.iter().map(|(attnum, _)| attnum)).copied().max()?;
    let mut node = child;
    loop {
        let identity = |p: &ProjectNode| {
            p.shown.is_none()
                && p.scan.is_none()
                && p.exprs.iter().enumerate().all(|(i, e)| matches!(&e.kind, ExprKind::InputRef(slot) if *slot as usize == i))
        };
        match &node.kind {
            NodeKind::Project(p) if identity(p) => node = &p.input,
            NodeKind::BindCtes(b) => node = &b.input,
            NodeKind::Filter(f) if !f.gate => node = &f.input,
            _ => break,
        }
    }
    // The values the input gives: a single row is a `Result` with them as expressions, a list of rows is a VALUES scan
    // whose columns are `"*VALUES*".columnN`, and a subquery scan supplies its `vars`.
    let value = |pos: usize| -> Option<BoundExpr> {
        match &node.kind {
            NodeKind::Result(single) => single.exprs.get(pos).cloned(),
            NodeKind::ValuesScan(_) => Some(BoundExpr::column(0, 0, i16::try_from(pos + 1).ok()?, node.out.get(pos)?.ty)),
            NodeKind::Project(p) if matches!(p.shown, Some(ShownProject::Subquery { .. })) => node.vars.get(pos).cloned(),
            _ => None,
        }
    };
    let mut exprs = Vec::new();
    for attnum in 1..=last {
        if let Some((_, value)) = ins.defaults.iter().find(|(a, _)| *a == attnum) {
            exprs.push(value.clone());
        } else if let Some(pos) = ins.columns.iter().position(|a| *a == attnum) {
            exprs.push(value(pos)?);
        }
    }
    Some((exprs, terms_level(node)))
}

/// The columns `exprs` read, system columns too, in the order they are first read (PG `pull_var_clause`).
pub(super) fn columns_of(exprs: &[BoundExpr]) -> Vec<BoundExpr> {
    let mut out: Vec<BoundExpr> = Vec::new();
    for e in exprs {
        e.walk(&mut |x: &BoundExpr| {
            if matches!(x.kind, ExprKind::Column(_)) && !out.contains(x) {
                out.push(x.clone());
            }
            true
        });
    }
    out
}

/// The columns of `scan` that `exprs` read, in the order of the table. The executor reads the whole row and decides
/// what it needs from it later, so this only shows in EXPLAIN.
pub(super) fn read_by(exprs: &[BoundExpr], scan: &PlanNode) -> Vec<BoundExpr> {
    let read = |var: &&BoundExpr| exprs.iter().any(|e| e.any(&mut |x| x == *var));
    scan.vars.iter().filter(read).cloned().collect()
}

/// What a scan under `ProjectSet` lists. PG gives it the whole table row (`use_physical_tlist`), whatever is read of
/// it above, unless the table has a dropped column (`build_physical_tlist`) or a system column is read: then only
/// the columns read.
pub(super) fn under_project_set(exprs: &[BoundExpr], child: &PlanNode) -> Option<(Vec<BoundExpr>, u32)> {
    let mut node = child;
    loop {
        match &node.kind {
            NodeKind::Filter(f) => node = &f.input,
            NodeKind::Project(p) if p.scan.is_none() => node = &p.input,
            _ => break,
        }
    }
    let table = match &node.kind {
        NodeKind::SeqScan(s) => &s.table,
        NodeKind::IndexScan(s) if s.index_only.is_none() => &s.table,
        NodeKind::BitmapHeapScan(s) => &s.table,
        _ => return None,
    };
    let narrow = table.col_types.contains(&TypeId::of(0)) || node.vars.len() > table.col_types.len();
    let vars = if narrow { read_by(exprs, node) } else { node.vars.clone() };
    Some((vars, terms_level(node)))
}

/// A table scan, possibly under filters: its output is the table row.
pub(super) fn is_plain_scan(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_) => true,
        NodeKind::Filter(f) => is_plain_scan(&f.input),
        // A scan cut down to the columns the statement reads (narrow.rs) is the table row still: its projection only picks.
        NodeKind::Project(p) => p.scan.is_none() && p.exprs.iter().all(|e| p.input.vars.contains(e)) && is_plain_scan(&p.input),
        _ => false,
    }
}

/// Whether `outer` (a `Distinct` or `Aggregate` on the outer side of a `NestedLoop`) relabels
/// text column `param` to a different collation, so PG 18.7's `NestLoopParam` prints `(outer.col)::text`.
/// Plain scans (e.g. `collate.icu.utf8` `test_memoize_ci`) return `false`.
pub(super) fn outer_relabels_param(st: &PlannerState<'_>, outer: &PlanNode, param: &BoundExpr) -> bool {
    let mut cur = outer;
    while let NodeKind::Project(p) = &cur.kind {
        if p.shown.is_some() {
            break;
        }
        cur = &p.input;
    }
    if param.ty != TypeId::TEXT {
        return false;
    }
    let param_base = match &param.kind {
        ExprKind::Collate(c) => &c.arg,
        _ => param,
    };
    let ExprKind::Column(col) = &param_base.kind else {
        return false;
    };
    let col_coll = column_collation(st, terms_level(cur), col.rt_index, col.attnum);
    if col_coll == 0 {
        return false;
    }
    match &cur.kind {
        NodeKind::Distinct(d) => d.key_slots.iter().zip(&d.collations).any(|(&slot, &coll)| {
            d.input.vars.get(slot as usize).is_some_and(|v| {
                let (v_base, v_coll) = match &v.kind {
                    ExprKind::Collate(c) => (&c.arg, c.collation),
                    _ => (v, v.collation),
                };
                let eff_coll = if coll != 0 { coll } else { v_coll };
                eff_coll != 0 && eff_coll != col_coll && v_base == param_base
            })
        }),
        NodeKind::Aggregate(a) => a.group_keys.iter().any(|k| {
            matches!(&k.kind, ExprKind::Collate(c) if c.collation != 0 && c.collation != col_coll && c.arg == *param_base)
        }),
        _ => false,
    }
}

/// If `child` is a plain scan whose single relation is only ever referenced as whole-row `attnum == 0`
/// across `used` and the scan's own quals, return `Output: rel.*` (PG `rangefuncs.out:2384`).
pub(super) fn whole_row_scan_output(child: &PlanNode, used: &[&BoundExpr]) -> Option<(Vec<BoundExpr>, u32)> {
    if !is_plain_scan(child) {
        return None;
    }
    let mut scan = child;
    loop {
        match &scan.kind {
            NodeKind::Filter(f) => scan = &f.input,
            NodeKind::Project(p) if p.scan.is_none() => scan = &p.input,
            _ => break,
        }
    }
    let mut rt_opt = None;
    for v in &scan.vars {
        let ExprKind::Column(c) = &v.kind else { continue };
        if c.levels_up != 0 {
            continue;
        }
        match rt_opt {
            None => rt_opt = Some(c.rt_index),
            Some(rt) if rt != c.rt_index => return None,
            Some(_) => {}
        }
    }
    let rt = rt_opt?;
    let mut saw_whole = false;
    let mut saw_attr = false;
    let mut inspect = |e: &BoundExpr| {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::Column(c) = &x.kind
                && c.levels_up == 0
                && c.rt_index == rt
            {
                if c.attnum == 0 {
                    saw_whole = true;
                } else {
                    saw_attr = true;
                }
            }
            !saw_attr
        });
    };
    for e in used {
        inspect(e);
    }
    match &scan.kind {
        NodeKind::SeqScan(s) => {
            if let Some(f) = &s.filter {
                inspect(f);
            }
        }
        NodeKind::IndexScan(s) => {
            for c in &s.index_cond {
                inspect(c);
            }
            if let Some(f) = &s.filter {
                inspect(f);
            }
        }
        NodeKind::BitmapHeapScan(s) => {
            for c in &s.recheck {
                inspect(c);
            }
            if let Some(f) = &s.filter {
                inspect(f);
            }
        }
        _ => {}
    }
    if !saw_whole || saw_attr {
        return None;
    }
    let ty = used
        .iter()
        .find_map(|e| {
            let mut found = None;
            e.walk(&mut |x: &BoundExpr| {
                if let ExprKind::Column(c) = &x.kind
                    && c.levels_up == 0
                    && c.rt_index == rt
                    && c.attnum == 0
                {
                    found = Some(x.ty);
                }
                found.is_none()
            });
            found
        })
        .unwrap_or(TypeId::RECORD);
    Some((vec![BoundExpr::column(0, rt, 0, ty)], terms_level(scan)))
}

/// Map the parent-level columns requested of an inherited `Append` under `ModifyTable` (`wanted`)
/// into the member's own columns via its wrapper `Project` node. Any `ROW(member_oid, member_ctid)`
/// is displayed as `member.tableoid, member.ctid` without modifying the executable plan node.
pub(super) fn member_dml_output(child: &PlanNode, wanted: &[BoundExpr]) -> Option<(Vec<BoundExpr>, u32)> {
    let mut cur = child;
    let mut proj_exprs: Option<&[BoundExpr]> = None;
    let mut proj_vars: Option<&[BoundExpr]> = None;
    while let NodeKind::Project(p) = &cur.kind
        && p.shown.is_none()
    {
        if proj_exprs.is_none() {
            proj_exprs = Some(&p.exprs);
            proj_vars = Some(&cur.vars);
        }
        cur = &p.input;
    }
    let vars = proj_vars.unwrap_or(&child.vars);
    let exprs = proj_exprs.unwrap_or(&child.vars);
    let find_rowid = |list: &[BoundExpr]| -> Option<BoundExpr> {
        for e in list {
            match &e.kind {
                ExprKind::Column(c) if c.attnum == crate::planner::ROWID_ATTNUM => return Some(e.clone()),
                ExprKind::Row(r) => {
                    if let Some(id) = r.args.iter().find(|a| matches!(&a.kind, ExprKind::Column(c) if c.attnum == crate::planner::ROWID_ATTNUM)) {
                        return Some(id.clone());
                    }
                }
                _ => {}
            }
        }
        None
    };
    let member_rowid = find_rowid(exprs).or_else(|| find_rowid(&cur.vars))?;
    let member_rt = match &member_rowid.kind {
        ExprKind::Column(c) => c.rt_index,
        _ => return None,
    };
    let mut out = Vec::new();
    let push_unique = |dst: &mut Vec<BoundExpr>, e: BoundExpr| {
        if !dst.contains(&e) {
            dst.push(e);
        }
    };
    let map_col = |w: &BoundExpr| -> Option<BoundExpr> {
        let ExprKind::Column(c) = &w.kind else { return None };
        if c.attnum == crate::build_dml::TABLEOID_ATTNUM {
            return Some(BoundExpr::column(0, member_rt, crate::build_dml::TABLEOID_ATTNUM, TypeId::OID));
        }
        if c.attnum == crate::planner::ROWID_ATTNUM {
            return Some(member_rowid.clone());
        }
        let pos = vars.iter().position(|v| v == w)?;
        let mapped = exprs.get(pos)?;
        let resolved = match &mapped.kind {
            ExprKind::InputRef(i) => cur.vars.get(*i as usize).unwrap_or(mapped),
            _ => mapped,
        };
        if matches!(&resolved.kind, ExprKind::Const(pgarbor_types::Datum::Null)) {
            None
        } else {
            Some(resolved.clone())
        }
    };
    let remap_expr = |e: &BoundExpr| -> BoundExpr {
        e.clone()
            .transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
                if matches!(x.kind, ExprKind::Column(_))
                    && let Some(m) = map_col(&x)
                {
                    return Ok(m);
                }
                Ok(x)
            })
            .unwrap_or_else(|_| e.clone())
    };
    for w in wanted {
        match &w.kind {
            ExprKind::Column(_) => {
                if let Some(m) = map_col(w) {
                    push_unique(&mut out, m);
                }
            }
            // Keep parameters (`$2` in `partition_prune:4746,4765`) and multiexpr row SubPlan
            // entries (`(SubPlan 1).col1`, `(rescan SubPlan 1)` in `inherit:2088`) intact.
            ExprKind::Param(_) | ExprKind::SubPlan(_) => {
                push_unique(&mut out, remap_expr(w));
            }
            ExprKind::FieldSelect(f) if matches!(f.arg.kind, ExprKind::SubPlan(_)) => {
                push_unique(&mut out, remap_expr(w));
            }
            _ => {
                for c in columns_of(std::slice::from_ref(w)) {
                    if let Some(m) = map_col(&c) {
                        push_unique(&mut out, m);
                    }
                }
            }
        }
    }
    if out.is_empty() {
        return None;
    }
    Some((out, terms_level(cur)))
}

/// Rewrite a parent-level expression `e` (e.g. a `Merge Append` sort key `(1 - matest0.id)`)
/// into a member child's column terms via its wrapper `Project` (peeling a `Sort` above it when
/// `Merge Append` sorts an unindexed member scan such as `inherit:1770`).
pub(super) fn map_expr_to_member(child: &PlanNode, e: &BoundExpr) -> Option<BoundExpr> {
    let mut cur = child;
    let mut proj_exprs: Option<&[BoundExpr]> = None;
    let mut proj_vars: Option<&[BoundExpr]> = None;
    loop {
        match &cur.kind {
            NodeKind::Project(p) if p.shown.is_none() => {
                if proj_exprs.is_none() {
                    proj_exprs = Some(&p.exprs);
                    proj_vars = Some(&cur.vars);
                }
                cur = &p.input;
            }
            NodeKind::Sort(s) if proj_exprs.is_none() => {
                cur = &s.input;
            }
            _ => break,
        }
    }
    let vars = proj_vars?;
    let exprs = proj_exprs?;
    e.clone()
        .transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            if let ExprKind::Column(_) = &x.kind
                && let Some(pos) = vars.iter().position(|v| v == &x)
                && let Some(mapped) = exprs.get(pos)
            {
                let resolved = match &mapped.kind {
                    ExprKind::InputRef(i) => cur.vars.get(*i as usize).unwrap_or(mapped),
                    _ => mapped,
                };
                return Ok(resolved.clone());
            }
            Ok(x)
        })
        .ok()
}


/// Columns PostgreSQL outputs from a `MERGE` input join: for non-partitioned targets, target rowid,
/// source columns, and source rowid (`merge.out:1829`, `merge-join.out:46`); for partitioned
/// targets, source columns, source rowid, target `tableoid` (when partitions exist), and target rowid
/// (`merge.out:2390`, `merge.out:2420`). Target non-system columns are read from the fetched tuple
/// via `ctid` and are not carried through the join output.
pub(super) fn dml_merge_output(m: &crate::plan::ModifyTableNode) -> Option<(Vec<BoundExpr>, Vec<BoundExpr>, bool)> {
    let spec = m.merge.as_ref()?;
    if !m.returning.is_empty() {
        return None;
    }
    let vars = &m.input.vars;
    let marker_expr = vars.get(spec.source_marker_slot as usize)?;
    let has_table_marker = matches!(&marker_expr.kind, ExprKind::Column(c) if c.attnum == crate::planner::ROWID_ATTNUM);
    let has_members = !m.target.members.is_empty();
    let partitioned = has_members || m.target.meta.kind == pgarbor_catalog::model::RelKind::PartitionedTable;
    let rowid_rt = m.rowid_slot.and_then(|slot| vars.get(slot as usize)).and_then(|v| match &v.kind {
        ExprKind::Column(c) if c.levels_up == 0 => Some(c.rt_index),
        _ => None,
    });
    let is_target_data_col = |v: &BoundExpr| {
        matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 && (c.rt_index == m.target.rt || Some(c.rt_index) == rowid_rt))
    };
    let mut output: Vec<BoundExpr> = Vec::new();
    let push_unique = |list: &mut Vec<BoundExpr>, e: &BoundExpr| {
        if !list.contains(e) {
            list.push(e.clone());
        }
    };
    if !partitioned
        && let Some(slot) = m.rowid_slot
        && let Some(rowid) = vars.get(slot as usize)
    {
        push_unique(&mut output, rowid);
    }
    if !has_table_marker {
        // Non-table MERGE source (`SubqueryScan`, `CteScan`, ...): PG emits source columns followed
        // by whole-row `src.*` (`with:3241, 3290, 3334`).
        let mut src_rts: Vec<u32> = Vec::new();
        for v in vars {
            if let ExprKind::Column(c) = &v.kind
                && c.levels_up == 0
                && c.attnum > 0
                && c.rt_index != m.target.rt
                && Some(c.rt_index) != rowid_rt
            {
                push_unique(&mut output, v);
                if !src_rts.contains(&c.rt_index) {
                    src_rts.push(c.rt_index);
                }
            }
        }
        for rt in src_rts {
            push_unique(&mut output, &BoundExpr::column(0, rt, 0, TypeId::of(pgarbor_types::oids::RECORD)));
        }
        let mut join_cols: Vec<BoundExpr> = Vec::new();
        if let Some(on) = &spec.on_condition {
            on.walk(&mut |x: &BoundExpr| {
                if let ExprKind::InputRef(slot) = &x.kind
                    && let Some(v) = vars.get(*slot as usize)
                {
                    push_unique(&mut join_cols, v);
                }
                true
            });
        }
        return (!output.is_empty()).then_some((output, join_cols, partitioned));
    }
    let collect_expr = |e: &BoundExpr, dst: &mut Vec<BoundExpr>, skip_target_data: bool| {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::InputRef(slot) = &x.kind
                && let Some(v) = vars.get(*slot as usize)
                && !(skip_target_data && is_target_data_col(v))
            {
                push_unique(dst, v);
            }
            true
        });
    };
    for action in &spec.actions {
        if let Some(cond) = &action.condition {
            collect_expr(cond, &mut output, true);
        }
        match &action.kind {
            crate::plan::MergePlanActionKind::Update(u) => {
                for (_, expr) in &u.assignments {
                    collect_expr(expr, &mut output, true);
                }
            }
            crate::plan::MergePlanActionKind::Insert { values, .. } => {
                for expr in values {
                    collect_expr(expr, &mut output, true);
                }
            }
            crate::plan::MergePlanActionKind::Delete | crate::plan::MergePlanActionKind::DoNothing => {}
        }
    }
    push_unique(&mut output, marker_expr);
    if partitioned
        && let Some(slot) = m.rowid_slot
        && let Some(rowid) = vars.get(slot as usize)
    {
        // PG `add_row_identity_columns`: partitioned MERGE targets with live partitions also carry `tableoid`.
        if has_members
            && let ExprKind::Column(c) = &rowid.kind
        {
            push_unique(&mut output, &BoundExpr::column(0, c.rt_index, crate::build_dml::TABLEOID_ATTNUM, TypeId::OID));
        }
        push_unique(&mut output, rowid);
    }
    let mut join_cols: Vec<BoundExpr> = Vec::new();
    if let Some(on) = &spec.on_condition {
        collect_expr(on, &mut join_cols, false);
    }
    Some((output, join_cols, partitioned))
}

/// Filter `merge_out` / `join_cols` to columns exposed by `child.vars`. Partitioned targets place
/// join key columns before row-identity columns (`tableoid`, `ctid`); non-partitioned targets keep
/// `merge_out` order (target `ctid` first).
pub(super) fn merge_child_output(child: &PlanNode, merge_out: &[BoundExpr], join_cols: &[BoundExpr], partitioned: bool) -> Vec<BoundExpr> {
    let mut out = Vec::new();
    let child_has = |e: &BoundExpr| {
        child.vars.contains(e)
            || matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0
                && child.vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == c.rt_index && vc.attnum > 0)))
            || matches!(&e.kind, ExprKind::Column(c) if c.attnum == crate::build_dml::TABLEOID_ATTNUM
                && child.vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == c.rt_index && vc.attnum == crate::planner::ROWID_ATTNUM)))
    };
    let ordered: Vec<&BoundExpr> = if partitioned {
        join_cols.iter().chain(merge_out).collect()
    } else {
        merge_out.iter().chain(join_cols).collect()
    };
    for e in ordered {
        if child_has(e) && !out.contains(e) {
            out.push(e.clone());
        }
    }
    out
}
