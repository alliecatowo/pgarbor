//! DML-over-join output pruning, view INSTEAD OF join output, and child column propagation.

use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::TypeId;

use super::dml_output::{columns_of, row_sources};
use crate::context::PlannerState;
use crate::explain_scan::{over_input, over_row, terms_level};
use crate::plan::{ModifyOp, ModifyTableNode, NodeKind, PlanNode};

pub(super) type DmlJoinOutput = (Vec<BoundExpr>, Vec<BoundExpr>, Option<u32>, u32);

/// Pruned `Output:` and propagated column set for an `UPDATE` or `DELETE` whose input is a join
/// (`Nested Loop`, `Hash Join`, `Merge Join`), returning `(top_output, needed_cols, target_rowid_rt, terms_level)`.
pub(super) fn dml_join_output(
    st: &PlannerState<'_>,
    m: &ModifyTableNode,
    level: u32,
    inherited: bool,
) -> Option<DmlJoinOutput> {
    let mut child = &m.input;
    while let NodeKind::Project(p) = &child.kind
        && p.shown.is_none()
    {
        child = &p.input;
    }
    if let NodeKind::BindCtes(b) = &child.kind {
        child = &b.input;
    }
    if !matches!(&child.kind, NodeKind::NestedLoop(_) | NodeKind::HashJoin(_) | NodeKind::MergeJoin(_)) {
        return None;
    }
    let join_level = terms_level(child);
    if m.target.meta.kind == pgarbor_catalog::model::RelKind::View {
        return dml_view_update_join_output(m, child, join_level);
    }
    let rowid = m.input.vars.get(m.rowid_slot? as usize)?.clone();
    let ExprKind::Column(rowid_col) = &rowid.kind else {
        return None;
    };
    let mut output: Vec<BoundExpr> = Vec::new();
    let push_unique = |list: &mut Vec<BoundExpr>, e: BoundExpr| {
        if !list.contains(&e) {
            list.push(e);
        }
    };
    if m.op == ModifyOp::Update
        && let Some(upd) = &m.update
    {
        let mut sorted: Vec<&(i16, BoundExpr)> = upd.assignments.iter().collect();
        sorted.sort_by_key(|(attnum, _)| *attnum);
        let values: Vec<BoundExpr> = sorted.into_iter().map(|(_, value)| over_input(value, &m.input)).collect();
        let sources = row_sources(&values);
        for v in values.into_iter().chain(sources) {
            push_unique(&mut output, v);
        }
    }
    // PG 18.7 order (`returning:682,710`): assignment values, non-target ROW_MARK_REFERENCE ctids
    // (in rtable order), RETURNING non-target columns, ROW_MARK_COPY whole rows, target tableoid/ctid,
    // non-target tableoids.
    let mut non_target_rowids: Vec<BoundExpr> = child
        .vars
        .iter()
        .filter(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == crate::planner::ROWID_ATTNUM && c.rt_index != rowid_col.rt_index))
        .cloned()
        .collect();
    non_target_rowids.sort_by_key(|v| match &v.kind {
        ExprKind::Column(c) => c.rt_index,
        _ => u32::MAX,
    });
    for v in non_target_rowids {
        push_unique(&mut output, v);
    }
    dml_returning_non_target_cols(st, m, child, level, rowid_col.rt_index, &mut output);
    // Non-table `FROM`/`USING` relations (e.g. `wcte` in `with:3622,3637`) carry `ROW_MARK_COPY` whole-row output.
    if m.op == ModifyOp::Delete && m.returning.is_empty() {
        let mut copy_rts = Vec::new();
        collect_copy_rowmark_rts(child, m.target.rt, &mut copy_rts);
        for rt in copy_rts {
            push_unique(&mut output, BoundExpr::column(0, rt, 0, TypeId::of(pgarbor_types::oids::RECORD)));
        }
    }
    let target_rowid_rt = rowid_col.rt_index;
    dml_table_join_tableoids(st, child, rowid, target_rowid_rt, join_level, inherited, &mut output);
    let needed = dml_join_needed_cols(child, &output);
    Some((output, needed, Some(target_rowid_rt), join_level))
}

/// Output and needed columns for an `UPDATE` on a view whose input is a join (`INSTEAD OF` trigger).
fn dml_view_update_join_output(
    m: &ModifyTableNode,
    child: &PlanNode,
    join_level: u32,
) -> Option<DmlJoinOutput> {
    if m.op != ModifyOp::Update {
        return None;
    }
    let upd = m.update.as_ref()?;
    let mut output: Vec<BoundExpr> = Vec::new();
    let push_unique = |list: &mut Vec<BoundExpr>, e: BoundExpr| {
        if !list.contains(&e) {
            list.push(e);
        }
    };
    let resolve_to_child = |e: BoundExpr| -> BoundExpr {
        let mut cur = e;
        let mut chain: Vec<&PlanNode> = Vec::new();
        let mut n = &m.input;
        while let NodeKind::Project(p) = &n.kind && p.shown.is_none() {
            chain.push(n);
            n = &p.input;
        }
        for proj_node in chain {
            let NodeKind::Project(p) = &proj_node.kind else { continue };
            let fallback = cur.clone();
            cur = cur
                .transform(&mut |x: BoundExpr| -> pgarbor_common::Result<BoundExpr> {
                    if matches!(x.kind, ExprKind::Column(_))
                        && let Some(pos) = proj_node.vars.iter().position(|v| v == &x)
                        && let Some(mapped) = p.exprs.get(pos)
                    {
                        let resolved = match &mapped.kind {
                            ExprKind::InputRef(i) => p.input.vars.get(*i as usize).unwrap_or(mapped),
                            _ => mapped,
                        };
                        return Ok(resolved.clone());
                    }
                    Ok(x)
                })
                .unwrap_or(fallback);
        }
        cur
    };
    let mut sorted: Vec<&(i16, BoundExpr)> = upd.assignments.iter().collect();
    sorted.sort_by_key(|(attnum, _)| *attnum);
    for (_, value) in sorted {
        push_unique(&mut output, resolve_to_child(over_input(value, &m.input)));
    }
    // PG's INSTEAD OF trigger join carries the view's whole-row tuple as `ROW(col1, col2, ...)`,
    // followed by base-table row identities (`foo.ctid, joinme.ctid, foo.tableoid` in `returning:787`).
    let ncols = m.target.meta.columns.len();
    let row_args: Vec<BoundExpr> = m
        .input
        .vars
        .iter()
        .take(ncols)
        .cloned()
        .map(resolve_to_child)
        .collect();
    if !row_args.is_empty() && row_args.len() == ncols {
        let row_names: Vec<String> = m.target.meta.columns.iter().map(|c| c.name.clone()).collect();
        push_unique(
            &mut output,
            BoundExpr::new(
                ExprKind::Row(Box::new(pgarbor_sql::ir::RowExpr {
                    args: row_args,
                    names: row_names,
                    explicit_cast: false,
                    join_alias: None,
                    version: None,
                })),
                TypeId::of(pgarbor_types::oids::RECORD),
            ),
        );
    }
    let mut rowids: Vec<BoundExpr> = child
        .vars
        .iter()
        .filter(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == crate::planner::ROWID_ATTNUM))
        .cloned()
        .collect();
    rowids.sort_by_key(|v| match &v.kind {
        ExprKind::Column(c) => c.rt_index,
        _ => u32::MAX,
    });
    for v in rowids {
        push_unique(&mut output, v);
    }
    let mut tableoids: Vec<BoundExpr> = child
        .vars
        .iter()
        .filter(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == crate::build_dml::TABLEOID_ATTNUM))
        .cloned()
        .collect();
    tableoids.sort_by_key(|v| match &v.kind {
        ExprKind::Column(c) => c.rt_index,
        _ => u32::MAX,
    });
    for v in tableoids {
        push_unique(&mut output, v);
    }
    let needed = dml_join_needed_cols(child, &output);
    Some((output, needed, None, join_level))
}

/// Non-target `FROM` columns read by `RETURNING` (e.g. `joinme.other` in `returning.out:710`).
fn dml_returning_non_target_cols(
    st: &PlannerState<'_>,
    m: &ModifyTableNode,
    child: &PlanNode,
    level: u32,
    rowid_rt: u32,
    output: &mut Vec<BoundExpr>,
) {
    if m.returning.is_empty() {
        return;
    }
    let Some(rows) = st.dml_rows.get(&level) else {
        return;
    };
    let ret_row = rows.returning_row(&m.target);
    let mut skip_rts: Vec<u32> = vec![m.target.rt, rowid_rt];
    for e in &ret_row {
        if let ExprKind::Column(c) = &e.kind
            && c.levels_up == 0
            && !child.vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == c.rt_index))
            && !skip_rts.contains(&c.rt_index)
        {
            skip_rts.push(c.rt_index);
        }
    }
    for e in &m.returning {
        over_row(e, &ret_row).walk(&mut |x: &BoundExpr| {
            if let ExprKind::Column(c) = &x.kind
                && c.levels_up == 0
                && !skip_rts.contains(&c.rt_index)
                && child.vars.contains(x)
                && !output.contains(x)
            {
                output.push(x.clone());
            }
            true
        });
    }
}

/// Carry `tableoid` columns in PG `rtable` order (`(top_parent(rt), rt)`), placing target
/// `ctid` immediately after target `tableoid` (`returning:682`: `foo_1.tableoid, foo_2.tableoid,
/// foo_2.ctid`; `returning:722`: `foo_1.tableoid, foo_1.ctid, foo_2.tableoid`).
fn dml_table_join_tableoids(
    st: &PlannerState<'_>,
    child: &PlanNode,
    rowid: BoundExpr,
    target_rowid_rt: u32,
    join_level: u32,
    inherited: bool,
    output: &mut Vec<BoundExpr>,
) {
    let push_unique = |list: &mut Vec<BoundExpr>, e: BoundExpr| {
        if !list.contains(&e) {
            list.push(e);
        }
    };
    let rt_rank = |rt: u32| (crate::explain_names::top_append_parent(&st.append_rels, join_level, rt), rt);
    let target_rank = rt_rank(target_rowid_rt);
    let mut tableoids: Vec<BoundExpr> = child
        .vars
        .iter()
        .filter(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == crate::build_dml::TABLEOID_ATTNUM))
        .cloned()
        .collect();
    if inherited {
        let tgt_oid = BoundExpr::column(0, target_rowid_rt, crate::build_dml::TABLEOID_ATTNUM, TypeId::OID);
        if !tableoids.contains(&tgt_oid) {
            tableoids.push(tgt_oid);
        }
    }
    tableoids.sort_by_key(|v| match &v.kind {
        ExprKind::Column(c) => rt_rank(c.rt_index),
        _ => (u32::MAX, u32::MAX),
    });
    let mut target_emitted = false;
    for v in tableoids {
        let is_target = matches!(&v.kind, ExprKind::Column(c) if c.rt_index == target_rowid_rt);
        let rank = match &v.kind {
            ExprKind::Column(c) => rt_rank(c.rt_index),
            _ => (u32::MAX, u32::MAX),
        };
        if !target_emitted && rank > target_rank {
            push_unique(output, rowid.clone());
            target_emitted = true;
        }
        push_unique(output, v);
        if is_target {
            push_unique(output, rowid.clone());
            target_emitted = true;
        }
    }
    if !target_emitted {
        push_unique(output, rowid);
    }
}

/// Collect columns referenced by `output` plus the keys and quals of the join node `child`.
fn dml_join_needed_cols(child: &PlanNode, output: &[BoundExpr]) -> Vec<BoundExpr> {
    let mut needed = columns_of(output);
    let mut add_expr = |e: &BoundExpr| {
        for c in columns_of(std::slice::from_ref(e)) {
            if !needed.contains(&c) {
                needed.push(c);
            }
        }
    };
    match &child.kind {
        NodeKind::NestedLoop(n) => {
            if let Some(q) = &n.qual {
                add_expr(q);
            }
        }
        NodeKind::HashJoin(h) => {
            for k in h.outer_keys.iter().chain(&h.inner_keys) {
                add_expr(k);
            }
            if let Some(q) = &h.qual {
                add_expr(q);
            }
        }
        NodeKind::MergeJoin(mj) => {
            for k in mj.left_keys.iter().chain(&mj.right_keys) {
                add_expr(&k.expr);
            }
            if let Some(q) = &mj.qual {
                add_expr(q);
            }
        }
        _ => {}
    }
    needed
}

/// Collect range entries of non-table `FROM`/`USING` scans (`CteScan`, `SubqueryScan`, `ValuesScan`,
/// `FunctionScan`) under `node` that require a `ROW_MARK_COPY` whole-row output (`wcte.*`).
fn collect_copy_rowmark_rts(node: &PlanNode, target_rt: u32, out: &mut Vec<u32>) {
    match &node.kind {
        NodeKind::CteScan(_) | NodeKind::ValuesScan(_) | NodeKind::FunctionScan(_) => {
            for v in &node.vars {
                if let ExprKind::Column(c) = &v.kind
                    && c.levels_up == 0
                    && c.rt_index != target_rt
                    && c.attnum > 0
                    && !out.contains(&c.rt_index)
                {
                    out.push(c.rt_index);
                }
            }
        }
        NodeKind::Project(p) if p.scan.is_some() => {
            for v in &node.vars {
                if let ExprKind::Column(c) = &v.kind
                    && c.levels_up == 0
                    && c.rt_index != target_rt
                    && c.attnum > 0
                    && !out.contains(&c.rt_index)
                {
                    out.push(c.rt_index);
                }
            }
        }
        _ => {
            for child in node.children() {
                collect_copy_rowmark_rts(child, target_rt, out);
            }
        }
    }
}

/// Filter `needed` to columns exposed by `child.vars`, plus any columns read by `child`'s own join/scan quals.
pub(super) fn dml_child_cols(st: &PlannerState<'_>, child: &PlanNode, needed: &[BoundExpr], target_rt: Option<u32>) -> Vec<BoundExpr> {
    let level = terms_level(child);
    let mut out: Vec<BoundExpr> = Vec::new();
    let resolve_var = |e: &BoundExpr| -> Option<BoundExpr> {
        if child.vars.contains(e) {
            return Some(e.clone());
        }
        let ExprKind::Column(ec) = &e.kind else { return None };
        if ec.levels_up != 0 {
            return None;
        }
        if ec.attnum == 0
            || ec.attnum == crate::planner::ROWID_ATTNUM
            || ec.attnum == crate::build_dml::TABLEOID_ATTNUM
        {
            let has_rt = child.vars.iter().any(|v| {
                matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == ec.rt_index && vc.attnum > 0)
            });
            return has_rt.then(|| e.clone());
        }
        // Match inheritance/partition child scans back to the parent `rt_index` in `needed`.
        for v in &child.vars {
            let ExprKind::Column(vc) = &v.kind else { continue };
            if vc.levels_up != 0 || vc.attnum != ec.attnum {
                continue;
            }
            if st.append_rels.get(&(level, vc.rt_index)).is_some_and(|ar| ar.parent == ec.rt_index) {
                return Some(v.clone());
            }
        }
        None
    };
    let push_unique = |dst: &mut Vec<BoundExpr>, e: &BoundExpr| {
        if let Some(resolved) = resolve_var(e)
            && !dst.contains(&resolved)
        {
            dst.push(resolved);
        }
    };
    let is_child_rel = target_rt.is_some()
        && child.vars.iter().any(|v| {
            matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0
                && (st.append_rels.contains_key(&(level, vc.rt_index))
                    || st.append_rels.values().any(|ar| ar.parent == vc.rt_index))
                && (Some(vc.rt_index) == target_rt
                    || st.append_rels.get(&(level, vc.rt_index)).is_some_and(|ar| Some(ar.parent) == target_rt)))
        });
    if is_child_rel {
        // PG puts non-system join/filter columns before `tableoid`/`ctid` on inheritance child scans (`with:3637`).
        for c in needed {
            if matches!(&c.kind, ExprKind::Column(ec) if ec.attnum > 0) {
                push_unique(&mut out, c);
            }
        }
    }
    for c in needed {
        push_unique(&mut out, c);
    }
    let ec_join_col = |e: &BoundExpr| -> bool {
        let ExprKind::Column(c) = &e.kind else { return false };
        if c.levels_up != 0 || c.attnum <= 0 || c.attnum >= 64 {
            return false;
        }
        let Some(&ec_level) = st.scratch.get(crate::build_dml::DML_EC_JOIN_LEVEL) else {
            return false;
        };
        if ec_level != i64::from(level) {
            return false;
        }
        let Some(tgt_rt) = target_rt else { return false };
        let top_c = crate::explain_names::top_append_parent(&st.append_rels, level, c.rt_index);
        let top_t = crate::explain_names::top_append_parent(&st.append_rels, level, tgt_rt);
        let key = if top_c == top_t {
            crate::build_dml::DML_EC_JOIN_TARGET_COLS
        } else {
            crate::build_dml::DML_EC_JOIN_FROM_COLS
        };
        st.scratch.get(key).is_some_and(|&mask| ((mask as u64) & (1u64 << c.attnum)) != 0)
    };
    let mut own_qual_cols: Vec<BoundExpr> = Vec::new();
    let mut ec_filter_cols: Vec<BoundExpr> = Vec::new();
    let mut push_own = |e: &BoundExpr| {
        if let Some(resolved) = resolve_var(e)
            && !out.contains(&resolved)
            && !own_qual_cols.contains(&resolved)
        {
            own_qual_cols.push(resolved);
        }
    };
    let mut cur = child;
    loop {
        match &cur.kind {
            NodeKind::Filter(f) => {
                for c in columns_of(std::slice::from_ref(&f.predicate)) {
                    push_own(&c);
                }
                cur = &f.input;
            }
            NodeKind::Project(p) if p.scan.is_none() => cur = &p.input,
            NodeKind::Materialize(m) => cur = &m.input,
            NodeKind::Memoize(m) => cur = &m.input,
            NodeKind::SeqScan(s) => {
                if let Some(f) = &s.filter {
                    for c in columns_of(std::slice::from_ref(f)) {
                        if let Some(resolved) = resolve_var(&c) {
                            if !out.contains(&resolved) && !own_qual_cols.contains(&resolved) {
                                own_qual_cols.push(resolved);
                            }
                        } else if ec_join_col(&c)
                            && !out.contains(&c)
                            && !own_qual_cols.contains(&c)
                            && !ec_filter_cols.contains(&c)
                        {
                            ec_filter_cols.push(c);
                        }
                    }
                }
                break;
            }
            NodeKind::IndexScan(s) => {
                for q in s.index_cond.iter().chain(s.filter.iter()) {
                    for c in columns_of(std::slice::from_ref(q)) {
                        push_own(&c);
                    }
                }
                break;
            }
            NodeKind::HashJoin(h) => {
                for k in h.outer_keys.iter().chain(&h.inner_keys) {
                    for c in columns_of(std::slice::from_ref(k)) {
                        push_own(&c);
                    }
                }
                if let Some(q) = &h.qual {
                    for c in columns_of(std::slice::from_ref(q)) {
                        push_own(&c);
                    }
                }
                break;
            }
            NodeKind::NestedLoop(n) => {
                if let Some(q) = &n.qual {
                    for c in columns_of(std::slice::from_ref(q)) {
                        push_own(&c);
                    }
                }
                break;
            }
            NodeKind::MergeJoin(mj) => {
                for k in mj.left_keys.iter().chain(&mj.right_keys) {
                    for c in columns_of(std::slice::from_ref(&k.expr)) {
                        push_own(&c);
                    }
                }
                if let Some(q) = &mj.qual {
                    for c in columns_of(std::slice::from_ref(q)) {
                        push_own(&c);
                    }
                }
                break;
            }
            NodeKind::BitmapHeapScan(s) => {
                for q in s.recheck.iter().chain(s.filter.iter()) {
                    for c in columns_of(std::slice::from_ref(q)) {
                        push_own(&c);
                    }
                }
                break;
            }
            _ => break,
        }
    }
    if !ec_filter_cols.is_empty() {
        // Place EC-derived join-equality filter columns before `tableoid` on both target and
        // non-target scans (`returning:682`: `foo_2.f2, foo_2.f1, foo_2.tableoid, foo_2.ctid`;
        // `foo_1.ctid, foo_1.f1, foo_1.tableoid`).
        let insert_at = out
            .iter()
            .position(|c| matches!(&c.kind, ExprKind::Column(ec) if ec.levels_up == 0 && ec.attnum == crate::build_dml::TABLEOID_ATTNUM))
            .unwrap_or(out.len());
        out.splice(insert_at..insert_at, ec_filter_cols);
    }
    if !own_qual_cols.is_empty() {
        // Insert child's own join/scan qual columns before trailing non-target `tableoid` columns
        // so `Hash Join` / `Hash` outputs match PG 18.7 (`returning:722`: `foo_2.ctid, foo_2.f2,
        // foo_2.tableoid`).
        let insert_at = out
            .iter()
            .position(|c| {
                matches!(&c.kind, ExprKind::Column(ec)
                    if ec.levels_up == 0
                        && ec.attnum == crate::build_dml::TABLEOID_ATTNUM
                        && Some(ec.rt_index) != target_rt)
            })
            .unwrap_or(out.len());
        out.splice(insert_at..insert_at, own_qual_cols);
    }
    out
}
