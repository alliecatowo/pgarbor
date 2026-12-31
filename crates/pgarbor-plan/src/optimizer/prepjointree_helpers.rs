//! Tree, expression, and self-join helper routines split from `prepjointree.rs`.
use pgarbor_catalog::index_am::opclass_family;
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{BoolExpr, BoolOp, BoundExpr, ColumnRef, ExprKind, NullTest};
use pgarbor_sql::predicate::strip_relabel;
use pgarbor_types::TypeId;

use super::super::equivclass::may_test_null;
use super::super::initsplan::{Kind, Problem, Tree};
use super::super::relids::{NullSets, Relids, LIMIT};
use crate::context::PlannerState;
use crate::join::{collations_agree, equality_families};
use crate::logical::{LogicalNode, LogicalPlan, ScanSource};
use crate::plan::PlanNode;
use crate::pushdown::is_volatile;

impl Problem {
    pub(super) fn other_entry_references(&self, target: u32) -> bool {
        for (idx, entry) in self.entries.iter().enumerate() {
            let Some(entry) = entry else { continue };
            if idx as u32 == target {
                continue;
            }
            if let Some(scan) = entry.scan() {
                if let ScanSource::Sample { sample, .. } = &scan.source
                    && sample.exprs().any(|e| entry_expr_mentions(e, target)) {
                        return true;
                    }
                if scan.quals.iter().any(|q| entry_expr_mentions(q, target)) {
                    return true;
                }
            }
            if let Some(node) = &entry.node {
                let mut found = false;
                let mut exprs = Vec::new();
                crate::setrefs::collect_exprs(&node.kind, &mut exprs);
                for e in exprs {
                    found |= entry_expr_mentions(e, target);
                }
                if found {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn rename_entry_in_tree(&mut self, st: &PlannerState, tree: &mut Tree, a: u32, b: u32) -> Result<()> {
        let rename_qual = |nulls: &mut NullSets, q: BoundExpr| -> Result<BoundExpr> {
            let mut q = q.transform(&mut |mut e: BoundExpr| {
                if let ExprKind::Column(c) = &mut e.kind
                    && c.levels_up == 0 && NullSets::entry(c.rt_index) == a {
                        let joins = nulls.joins(c.rt_index);
                        c.rt_index = nulls.index(b, joins);
                    }
                Ok(e)
            })?;
            if let Some((o, l, r)) = builtin_eq(&q)
                && plain_expr_eq(l, r) && !is_volatile(l) && may_test_null(st.ctx.env, o) {
                    let test = NullTest { arg: l.clone(), is_null: false, row_semantics: false };
                    q = BoundExpr::new(ExprKind::NullTest(Box::new(test)), TypeId::BOOL);
                }
            Ok(q)
        };
        match tree {
            Tree::Entry(_) => Ok(()),
            Tree::Where { input, quals } => {
                for q in quals.iter_mut() {
                    let old = std::mem::replace(q, BoundExpr::bool_const(true));
                    *q = rename_qual(&mut self.nulls, old)?;
                }
                self.rename_entry_in_tree(st, input, a, b)
            }
            Tree::Join { left, right, quals, .. } => {
                for q in quals.iter_mut() {
                    let old = std::mem::replace(q, BoundExpr::bool_const(true));
                    *q = rename_qual(&mut self.nulls, old)?;
                }
                self.rename_entry_in_tree(st, left, a, b)?;
                self.rename_entry_in_tree(st, right, a, b)
            }
        }
    }

    pub(super) fn dedup_tree_quals(&self, _st: &PlannerState, tree: &mut Tree, seen: &mut Vec<ExprKind>) {
        match tree {
            Tree::Entry(_) => {}
            Tree::Where { input, quals } => {
                quals.retain(|q| {
                    if is_volatile(q) {
                        return true;
                    }
                    let key = q.kind.clone();
                    let keep = !seen.contains(&key);
                    if keep {
                        seen.push(key);
                    }
                    keep
                });
                self.dedup_tree_quals(_st, input, seen);
            }
            Tree::Join { kind, left, right, quals, .. } => {
                if *kind == Kind::Inner {
                    self.dedup_tree_quals(_st, left, seen);
                    self.dedup_tree_quals(_st, right, seen);
                    quals.retain(|q| {
                        if is_volatile(q) {
                            return true;
                        }
                        let key = q.kind.clone();
                        let keep = !seen.contains(&key);
                        if keep {
                            seen.push(key);
                        }
                        keep
                    });
                } else {
                    self.dedup_tree_quals(_st, left, &mut Vec::new());
                    self.dedup_tree_quals(_st, right, &mut Vec::new());
                }
            }
        }
    }
}

pub(super) fn is_simple_tableless_logical(mut lp: &LogicalPlan) -> bool {
    if let LogicalNode::Limit(l) = &lp.node {
        lp = &l.input;
    }
    if let LogicalNode::Project(p) = &lp.node {
        lp = &p.input;
    }
    matches!(&lp.node, LogicalNode::Scan(s) if matches!(s.source, ScanSource::OneRow) && s.quals.is_empty())
}

fn reads_outer_col(e: &BoundExpr) -> bool {
    e.any(&mut |x| matches!(&x.kind, ExprKind::Column(c) if c.levels_up > 0))
}

fn null_unread_exprs(
    exprs: &mut [BoundExpr],
    vars: &mut [BoundExpr],
    id: u32,
    needed: &std::collections::HashMap<(u32, i16), Relids>,
) -> Vec<(usize, BoundExpr)> {
    let mut nulled = Vec::new();
    for (i, e) in exprs.iter_mut().enumerate() {
        let attnum = (i + 1) as i16;
        if !needed.contains_key(&(id, attnum))
            && !matches!(&e.kind, ExprKind::Const(pgarbor_types::Datum::Null))
            && !e.contains_srf()
            && !crate::cte::calls_volatile(e)
            && reads_outer_col(e)
        {
            let null_expr = BoundExpr::null(e.ty);
            *e = null_expr.clone();
            if let Some(v) = vars.get_mut(i) {
                *v = null_expr.clone();
            }
            nulled.push((i, null_expr));
        }
    }
    nulled
}

pub(super) fn null_unread_in_tableless(
    node: &mut PlanNode,
    id: u32,
    needed: &std::collections::HashMap<(u32, i16), Relids>,
) -> Vec<(usize, BoundExpr)> {
    match &mut node.kind {
        crate::plan::NodeKind::Project(p) if p.scan.is_some() => {
            let nulled = null_unread_in_tableless(&mut p.input, id, needed);
            for (i, null_expr) in &nulled {
                if let Some(e) = p.exprs.get_mut(*i) && !matches!(e.kind, ExprKind::InputRef(_)) {
                    *e = null_expr.clone();
                }
            }
            nulled
        }
        crate::plan::NodeKind::Limit(l) => {
            let nulled = null_unread_in_tableless(&mut l.input, id, needed);
            for (i, null_expr) in &nulled {
                if let Some(v) = node.vars.get_mut(*i) {
                    *v = null_expr.clone();
                }
            }
            nulled
        }
        crate::plan::NodeKind::Project(p) => {
            let is_one_row = matches!(&p.input.kind, crate::plan::NodeKind::Result(r) if r.one_time_filter.is_none() && r.exprs.is_empty());
            if !is_one_row {
                return Vec::new();
            }
            null_unread_exprs(&mut p.exprs, &mut node.vars, id, needed)
        }
        crate::plan::NodeKind::Result(r) if r.one_time_filter.is_none() && !r.exprs.is_empty() => {
            null_unread_exprs(&mut r.exprs, &mut node.vars, id, needed)
        }
        _ => Vec::new(),
    }
}

pub(super) fn array_provably_nonempty(e: &BoundExpr) -> bool {
    match &strip_relabel(e).kind {
        ExprKind::Const(pgarbor_types::Datum::Array(a)) => !a.items.is_empty(),
        ExprKind::Array(a) => !a.elements.is_empty(),
        _ => false,
    }
}

pub(super) fn null_column(e: &BoundExpr) -> Option<ColumnRef> {
    let mut columns = Vec::new();
    e.collect_columns(0, &mut columns);
    columns.first().copied()
}

pub(super) fn members(tree: &Tree) -> Relids {
    match tree {
        Tree::Entry(id) => Relids::one(*id),
        Tree::Where { input, .. } => members(input),
        Tree::Join { left, right, .. } => members(left).or(members(right)),
    }
}

/// The columns of `of` at query level `owner` that the nodes of the plan of another range entry read.
pub(super) fn outer_columns(st: &PlannerState, node: &PlanNode, owner: u32, of: &dyn Fn(u32) -> bool, out: &mut Vec<BoundExpr>) {
    let mut exprs = Vec::new();
    crate::setrefs::collect_exprs(&node.kind, &mut exprs);
    for e in exprs {
        outer_columns_in_expr(st, e, node.level, owner, of, out);
    }
    for child in node.children() {
        outer_columns(st, child, owner, of, out);
    }
}

pub(super) fn outer_columns_in_expr(st: &PlannerState, e: &BoundExpr, level: u32, owner: u32, of: &dyn Fn(u32) -> bool, out: &mut Vec<BoundExpr>) {
    e.any(&mut |x| {
        if let ExprKind::Column(c) = &x.kind
            && st.level_above(level, c.levels_up) == Some(owner) && c.rt_index < LIMIT && of(c.rt_index) {
                let column = BoundExpr { kind: ExprKind::Column(ColumnRef { levels_up: 0, ..*c }), ..x.clone() };
                if !out.contains(&column) {
                    out.push(column);
                }
            }
        false
    });
}

pub(super) fn collect_anti_ids(tree: &Tree) -> Relids {
    match tree {
        Tree::Entry(_) => Relids::EMPTY,
        Tree::Where { input, .. } => collect_anti_ids(input),
        Tree::Join { kind, left, right, id, .. } => {
            let mut out = collect_anti_ids(left).or(collect_anti_ids(right));
            if *kind == Kind::Anti && *id != 0 {
                out = out.with(*id);
            }
            out
        }
    }
}

pub(super) fn top_above_cols(mut lp: &LogicalPlan) -> Option<&[(u32, i16)]> {
    while let LogicalNode::Filter(f) = &lp.node {
        if f.above.is_some() {
            return f.above.as_deref();
        }
        lp = &f.input;
    }
    match &lp.node {
        LogicalNode::Join(j) => j.above.as_deref(),
        _ => None,
    }
}

pub(super) fn single_entry_rhs(tree: &Tree) -> Option<(u32, &[BoundExpr])> {
    match tree {
        Tree::Entry(rt) => Some((*rt, &[])),
        Tree::Where { input, quals } => match input.as_ref() {
            Tree::Entry(rt) => Some((*rt, quals.as_slice())),
            _ => None,
        },
        Tree::Join { .. } => None,
    }
}

fn qual_relids(quals: &[BoundExpr]) -> Relids {
    let mut out = Relids::EMPTY;
    for q in quals {
        let mut cols = Vec::new();
        q.collect_columns(0, &mut cols);
        for c in cols {
            out = out.with(NullSets::entry(c.rt_index));
        }
    }
    out
}

pub(super) fn tree_quals_refs(tree: &Tree) -> Vec<(usize, Relids)> {
    fn visit(tree: &Tree, cursor: &mut usize, out: &mut Vec<(usize, Relids)>) {
        let idx = *cursor;
        *cursor += 1;
        match tree {
            Tree::Entry(_) => {}
            Tree::Where { input, quals } => {
                out.push((idx, qual_relids(quals)));
                visit(input, cursor, out);
            }
            Tree::Join { left, right, quals, .. } => {
                out.push((idx, qual_relids(quals)));
                visit(left, cursor, out);
                visit(right, cursor, out);
            }
        }
    }
    let mut out = Vec::new();
    let mut cursor = 0usize;
    visit(tree, &mut cursor, &mut out);
    out
}

pub(super) fn builtin_eq(q: &BoundExpr) -> Option<(&pgarbor_sql::ir::OpExpr, &BoundExpr, &BoundExpr)> {
    let ExprKind::Op(o) = &q.kind else { return None };
    if o.op.name != "=" || o.op.op >= FIRST_NORMAL_OID {
        return None;
    }
    match o.args.as_slice() {
        [a, b] => Some((o, a, b)),
        _ => None,
    }
}

pub(super) fn plain_expr_eq(a: &BoundExpr, b: &BoundExpr) -> bool {
    let (a, b) = (strip_relabel(a), strip_relabel(b));
    match (&a.kind, &b.kind) {
        (ExprKind::Column(ca), ExprKind::Column(cb)) => {
            ca.levels_up == cb.levels_up
                && NullSets::entry(ca.rt_index) == NullSets::entry(cb.rt_index)
                && ca.attnum == cb.attnum
        }
        (ExprKind::Op(oa), ExprKind::Op(ob)) => {
            oa.op.op == ob.op.op
                && oa.op.collation == ob.op.collation
                && oa.args.len() == ob.args.len()
                && oa.args.iter().zip(&ob.args).all(|(x, y)| plain_expr_eq(x, y))
        }
        (ExprKind::FuncCall(fa), ExprKind::FuncCall(fb)) => {
            fa.func == fb.func
                && fa.input_collation == fb.input_collation
                && fa.args.len() == fb.args.len()
                && fa.args.iter().zip(&fb.args).all(|(x, y)| plain_expr_eq(x, y))
        }
        _ => a.kind == b.kind,
    }
}

pub(super) fn entry_expr_mentions(e: &BoundExpr, target: u32) -> bool {
    let mut cols = Vec::new();
    e.collect_columns(0, &mut cols);
    cols.iter().any(|c| NullSets::entry(c.rt_index) == target)
}

pub(super) fn quals_prove_unique_entry(
    st: &PlannerState,
    table_oid: Oid,
    rt: u32,
    join_quals: &[BoundExpr],
    rhs_quals: &[BoundExpr],
) -> bool {
    let is_col = |e: &BoundExpr, attnum: i16| {
        let e = match &strip_relabel(e).kind {
            ExprKind::Collate(c) => strip_relabel(&c.arg),
            _ => strip_relabel(e),
        };
        matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && NullSets::entry(c.rt_index) == rt && c.attnum == attnum)
    };
    let snap = st.ctx.env.snapshot();
    snap.indexes_of(table_oid).iter().any(|idx| {
        let keys = idx.key_columns();
        idx.unique
            && idx.valid
            && idx.immediate
            && idx.predicate.is_none()
            && !keys.is_empty()
            && keys.iter().all(|k| {
                let Some(attnum) = k.column else { return false };
                let Some(family) = opclass_family(st.ctx.env, k.opclass) else { return false };
                join_quals.iter().chain(rhs_quals).any(|q| {
                    let Some((o, a, b)) = builtin_eq(q) else { return false };
                    if is_volatile(q)
                        || !collations_agree(st, k.collation, o.op.collation)
                        || !equality_families(st, o.op.op).contains(&family)
                    {
                        return false;
                    }
                    (is_col(a, attnum) && !entry_expr_mentions(b, rt))
                        || (is_col(b, attnum) && !entry_expr_mentions(a, rt))
                })
            })
    })
}

#[derive(Default)]
pub(super) struct SjGroup {
    pub(super) members: Vec<u32>,
    pub(super) quals: Vec<BoundExpr>,
}

pub(super) fn gather_sj_groups(tree: &Tree, group: usize, groups: &mut Vec<SjGroup>) {
    match tree {
        Tree::Entry(rt) => {
            if let Some(here) = groups.get_mut(group) {
                here.members.push(*rt);
            }
        }
        Tree::Where { input, quals } => {
            if let Some(here) = groups.get_mut(group) {
                here.quals.extend(quals.iter().cloned());
            }
            gather_sj_groups(input, group, groups);
        }
        Tree::Join { kind, left, right, quals, .. } => match kind {
            Kind::Inner => {
                if let Some(here) = groups.get_mut(group) {
                    here.quals.extend(quals.iter().cloned());
                }
                gather_sj_groups(left, group, groups);
                gather_sj_groups(right, group, groups);
            }
            Kind::Left | Kind::Semi | Kind::Anti => {
                gather_sj_groups(left, group, groups);
                let next = groups.len();
                groups.push(SjGroup::default());
                gather_sj_groups(right, next, groups);
            }
            Kind::Full => {}
        },
    }
}

pub(super) fn tree_same_side(tree: &Tree, a: u32, b: u32) -> bool {
    match tree {
        Tree::Entry(_) => true,
        Tree::Where { input, .. } => tree_same_side(input, a, b),
        Tree::Join { kind, left, right, .. } => {
            let (lm, rm) = (members(left), members(right));
            let ok = *kind == Kind::Inner || (lm.has(a) == lm.has(b) && rm.has(a) == rm.has(b));
            ok && tree_same_side(left, a, b) && tree_same_side(right, a, b)
        }
    }
}

fn peel_single_entry(node: &Tree, target: u32, hoisted: &mut Vec<BoundExpr>) -> bool {
    match node {
        Tree::Entry(rt) => *rt == target,
        Tree::Where { input, quals }
            if peel_single_entry(input, target, hoisted) => {
                hoisted.extend(quals.iter().cloned());
                true
            }
        _ => false,
    }
}

pub(super) fn remove_entry_from_tree(tree: &mut Tree, target: u32, hoisted: &mut Vec<BoundExpr>) -> bool {
    match tree {
        Tree::Entry(_) => false,
        Tree::Where { input, .. } => remove_entry_from_tree(input, target, hoisted),
        Tree::Join { kind, left, right, quals, .. } if *kind == Kind::Inner => {
            let mut peeled = Vec::new();
            let left_hit = peel_single_entry(left, target, &mut peeled);
            let right_hit = !left_hit && peel_single_entry(right, target, &mut peeled);
            if left_hit || right_hit {
                hoisted.extend(peeled);
                hoisted.extend(std::mem::take(quals));
                let kept = if left_hit {
                    std::mem::replace(right.as_mut(), Tree::Entry(0))
                } else {
                    std::mem::replace(left.as_mut(), Tree::Entry(0))
                };
                *tree = kept;
                return true;
            }
            remove_entry_from_tree(left, target, hoisted)
                || remove_entry_from_tree(right, target, hoisted)
        }
        Tree::Join { left, right, .. } => {
            remove_entry_from_tree(left, target, hoisted)
                || remove_entry_from_tree(right, target, hoisted)
        }
    }
}

pub(super) fn bool_of(op: BoolOp, args: Vec<BoundExpr>) -> BoundExpr {
    BoundExpr::new(ExprKind::Bool(Box::new(BoolExpr { op, args })), TypeId::BOOL)
}
