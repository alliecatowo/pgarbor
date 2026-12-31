//! Formatting, collation stripping, sort/window key, and join-condition helpers for [`super`].
use super::*;

/// Whether `node` is an `Aggregate` with `GROUPING SETS` / `ROLLUP` / `CUBE`, walking through
/// transparent wrapper nodes (`Project` without `shown`, `BindCtes`, `Filter`).
pub(in super::super) fn under_grouping_sets(node: &PlanNode) -> bool {
    let mut cur = node;
    loop {
        match &cur.kind {
            NodeKind::Aggregate(a) => return a.grouping_sets.is_some(),
            NodeKind::Project(p) if p.shown.is_none() => cur = &p.input,
            NodeKind::BindCtes(b) => cur = &b.input,
            NodeKind::Filter(f) => cur = &f.input,
            _ => return false,
        }
    }
}

/// Whether `node`'s rows come up through a set-operation `Append` (`rels.is_empty()`), walking through
/// transparent wrapper nodes (`Project` without `shown`, `Distinct`, `Sort`, `Filter`, `BindCtes`).
pub(in super::super) fn under_setop_append(node: &PlanNode) -> bool {
    let mut cur = node;
    loop {
        match &cur.kind {
            NodeKind::Append(a) => return a.rels.is_empty(),
            NodeKind::Project(p) if p.shown.is_none() => cur = &p.input,
            NodeKind::BindCtes(b) => cur = &b.input,
            NodeKind::Distinct(d) => cur = &d.input,
            NodeKind::Sort(s) => cur = &s.input,
            NodeKind::Filter(f) => cur = &f.input,
            _ => return false,
        }
    }
}

/// A sort key (PG `show_sort_group_keys`): a plain column stays bare; any other expression is parenthesized, because PG
/// reaches it through a child output that is not a `Var`.
pub(in super::super) fn key_text(st: &PlannerState<'_>, e: &BoundExpr, sc: Scope<'_>) -> Result<String> {
    let text = render_one(st, e, sc)?;
    let known = sc.below.iter().any(|k| k.level == sc.level && k.expr == *e);
    Ok(match &pgarbor_sql::predicate::strip_relabel(key_expr(st, e)).kind {
        ExprKind::Column(_) | ExprKind::InputRef(_) => text,
        // PG prints bare constant sort keys (e.g., `Sort Key: 42, 42` in Merge Append over UNION ALL).
        ExprKind::Const(_) if !text.contains(' ') && !text.contains("::") => text,
        _ if known => text,
        _ => format!("({text})"),
    })
}

/// `text` is one parenthesized group: its first `(` closes at its last character. Quoted text is skipped.
pub(in super::super) fn encloses_whole(text: &str) -> bool {
    if !text.starts_with('(') || !text.ends_with(')') {
        return false;
    }
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (i, c) in text.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return i + c.len_utf8() == text.len();
                }
            }
            _ => {}
        }
    }
    false
}

pub(in super::super) fn column_collation(st: &PlannerState<'_>, level: u32, rt_index: u32, attnum: i16) -> u32 {
    let relation = st.range_tables.get(&(level, rt_index)).and_then(|oid| st.ctx.env.snapshot().relation(*oid));
    let column = usize::try_from(attnum).ok().and_then(|n| relation?.columns.get(n.checked_sub(1)?));
    column.map_or(0, |c| c.collation)
}

/// PG `nodeFuncs.c` `applyRelabelType`: drop stacked or redundant `Collate` nodes whose type matches and whose
/// collation already equals the operand's own collation (leaving constants untouched so `COLLATE` stays visible on
/// them), avoiding spurious `::text` relabels in EXPLAIN output.
pub(in super::super) fn strip_redundant_collate(st: &PlannerState<'_>, level: u32, e: &BoundExpr) -> Option<BoundExpr> {
    let ExprKind::Collate(c) = &e.kind else { return None };
    let mut inner = &c.arg;
    while let ExprKind::Collate(next) = &inner.kind {
        inner = &next.arg;
    }
    if inner.is_const() || inner.ty != e.ty {
        return None;
    }
    let arg_coll = match &inner.kind {
        ExprKind::Column(col) if inner.collation == 0 && col.levels_up == 0 => {
            column_collation(st, level, col.rt_index, col.attnum)
        }
        _ => inner.collation,
    };
    (arg_coll != 0 && arg_coll == c.collation).then(|| inner.clone())
}

/// Derive an expression's implicit/explicit collation for EXPLAIN `COLLATE` display, preserving
/// non-ICU code-point collations such as `"C"` (e.g. from `name` columns like `tenk1.stringu1`)
/// that binder `collation.rs` normalizes to 0 in IR.
fn explain_expr_collation(st: &PlannerState<'_>, level: u32, e: &BoundExpr) -> u32 {
    use pgarbor_types::oids;
    let type_coll = |oid| st.ctx.env.type_info(oid).map_or(0, |t| t.collation);
    let merge = |a: (u32, bool), b: (u32, bool)| -> (u32, bool) {
        match (a, b) {
            ((0, _), x) | (x, (0, _)) => x,
            ((x, true), _) => (x, true),
            (_, (y, true)) => (y, true),
            ((x, false), (y, false)) if x == y || y == oids::DEFAULT_COLLATION => (x, false),
            ((oids::DEFAULT_COLLATION, false), (y, false)) => (y, false),
            ((x, false), _) => (x, false),
        }
    };
    fn walk(st: &PlannerState<'_>, level: u32, e: &BoundExpr, type_coll: &dyn Fn(u32) -> u32, merge: &dyn Fn((u32, bool), (u32, bool)) -> (u32, bool)) -> (u32, bool) {
        let tc = type_coll(e.ty.oid);
        if tc == 0 {
            return (0, false);
        }
        match &e.kind {
            ExprKind::Collate(c) => (c.collation, true),
            ExprKind::Column(c) if c.levels_up == 0 => {
                let col = column_collation(st, level, c.rt_index, c.attnum);
                (if col != 0 { col } else { tc }, false)
            }
            ExprKind::Cast(c) => {
                if e.collation != 0 {
                    (e.collation, false)
                } else {
                    let inner = walk(st, level, &c.arg, type_coll, merge);
                    if inner.0 != 0 { inner } else { (tc, false) }
                }
            }
            ExprKind::FuncCall(f) => {
                let acc = f.args.iter().fold((0, false), |a, x| merge(a, walk(st, level, x, type_coll, merge)));
                if acc.0 != 0 { acc } else { (if e.collation != 0 { e.collation } else { tc }, false) }
            }
            ExprKind::Op(o) => {
                let acc = o.args.iter().fold((0, false), |a, x| merge(a, walk(st, level, x, type_coll, merge)));
                if acc.0 != 0 { acc } else { (if e.collation != 0 { e.collation } else { tc }, false) }
            }
            ExprKind::Case(c) => {
                let mut acc = c.arms.iter().fold((0, false), |a, w| merge(a, walk(st, level, &w.result, type_coll, merge)));
                if let Some(el) = &c.default {
                    acc = merge(acc, walk(st, level, el, type_coll, merge));
                }
                if acc.0 != 0 { acc } else { (tc, false) }
            }
            ExprKind::Coalesce(c) => {
                let acc = c.iter().fold((0, false), |a, x| merge(a, walk(st, level, x, type_coll, merge)));
                if acc.0 != 0 { acc } else { (tc, false) }
            }
            ExprKind::NullIf(n) => {
                let inner = walk(st, level, &n.left, type_coll, merge);
                if inner.0 != 0 { inner } else { (tc, false) }
            }
            _ => (if e.collation != 0 { e.collation } else { tc }, false),
        }
    }
    walk(st, level, e, &type_coll, &merge).0
}

/// `expr [DESC] [USING op] [NULLS FIRST|LAST]`, non-default parts only (PG `show_sortorder_options`).
pub(in super::super) fn sort_key_text(st: &PlannerState<'_>, k: &SortKeySpec, sc: Scope<'_>, wrap_const: bool) -> Result<String> {
    // A `COLLATE` written on the key is its sort collation: PG keeps the collation beside the expression.
    // A collation that orders as the default is named by the clause alone: the expression does not carry it.
    let (base, written) = match &k.expr.kind {
        ExprKind::Collate(c) => (&c.arg, c.collation),
        _ => (&k.expr, k.expr.collation),
    };
    // A column expression does not carry the collation of its column.
    let written = match &base.kind {
        ExprKind::Column(c) if written == 0 && c.levels_up == 0 => column_collation(st, sc.level, c.rt_index, c.attnum),
        _ if written == 0 => explain_expr_collation(st, sc.level, base),
        _ => written,
    };
    let collation = if k.collation != 0 { k.collation } else { written };
    // If a lower aggregate/group node computed a collated expression (e.g. `Group Key: (c)::text`),
    // keep its exact text; bare columns sorted directly with COLLATE (e.g. `Sort Key: x COLLATE "C"`) stay uncast.
    // A `Unique -> Sort` (no `group_keys` on this level) also computes `(col)::text` when sorting under a
    // different collation, whereas `GROUP BY 1 ORDER BY t1.c COLLATE "C"` keeps `t1.c COLLATE "C"`.
    let group_keys = st.group_keys.get(&sc.level).filter(|ks| !ks.is_empty());
    let in_group_keys = group_keys.is_some_and(|ks| ks.contains(&k.expr));
    let relabeled_col = group_keys.is_none()
        && matches!(&k.expr.kind, ExprKind::Collate(c) if match &c.arg.kind {
            ExprKind::Column(col) if col.levels_up == 0 => {
                let cc = column_collation(st, sc.level, col.rt_index, col.attnum);
                cc != 0 && cc != c.collation && c.arg.collation == cc
            }
            _ => false,
        });
    let has_computed = matches!(&k.expr.kind, ExprKind::Collate(_))
        && (in_group_keys || relabeled_col || !matches!(key_expr(st, base).kind, ExprKind::Column(_) | ExprKind::InputRef(_)))
        && sc.below.iter().any(|known| known.level == sc.level && known.expr == k.expr);
    let mut text = key_text(st, if has_computed { &k.expr } else { base }, sc)?;
    if wrap_const && matches!(key_expr(st, base).kind, ExprKind::Const(_)) && !encloses_whole(&text) {
        text = format!("({text})");
    }
    // PG `show_sortorder_options`: COLLATE unless the collation is the default of the key's type.
    let type_collation = st.ctx.env.type_info(k.expr.ty.oid).map_or(0, |t| t.collation);
    if collation != 0 && collation != type_collation {
        if !matches!(key_expr(st, base).kind, ExprKind::Column(_) | ExprKind::InputRef(_)) && !encloses_whole(&text) {
            text = format!("({text})");
        }
        let name = st.ctx.env.format_collation(collation).ok_or_else(|| PgError::internal("collation not found"))?;
        text.push_str(" COLLATE ");
        text.push_str(&name);
    }
    let op_name: &str = match &k.using_op {
        Some(op) => op.name.as_str(),
        None => {
            if k.descending {
                ">"
            } else {
                "<"
            }
        }
    };
    let reverse = op_name == ">";
    let show_using_lt = op_name == "<"
        && k.using_op.is_some()
        && k.expr.ty.oid >= pgarbor_common::FIRST_NORMAL_OID
        && pgarbor_catalog::index_am::default_opclass(st.ctx.env, k.expr.ty.oid, pgarbor_catalog::model::IndexMethod::Btree).is_none();
    if reverse {
        text.push_str(" DESC");
    } else if op_name != "<" || show_using_lt {
        text.push_str(" USING ");
        text.push_str(op_name);
    }
    if k.nulls_first && !reverse {
        text.push_str(" NULLS FIRST");
    } else if !k.nulls_first && reverse {
        text.push_str(" NULLS LAST");
    }
    Ok(text)
}

fn frame_bound_text(st: &PlannerState<'_>, b: &FrameBound, sc: Scope<'_>) -> Result<String> {
    Ok(match b {
        FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".to_string(),
        FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".to_string(),
        FrameBound::CurrentRow => "CURRENT ROW".to_string(),
        FrameBound::Preceding(e) => format!("{} PRECEDING", render_one(st, e, sc)?),
        FrameBound::Following(e) => format!("{} FOLLOWING", render_one(st, e, sc)?),
    })
}

/// Frame clause as it was written (PG `get_window_frame_options`).
fn frame_text(st: &PlannerState<'_>, f: &FrameSpec, sc: Scope<'_>) -> Result<String> {
    let units = match f.units {
        FrameUnits::Rows => "ROWS",
        FrameUnits::Range => "RANGE",
        FrameUnits::Groups => "GROUPS",
    };
    let start = frame_bound_text(st, &f.start, sc)?;
    let mut text = if f.between {
        format!("{units} BETWEEN {start} AND {}", frame_bound_text(st, &f.end, sc)?)
    } else {
        format!("{units} {start}")
    };
    match f.exclusion {
        FrameExclusion::NoOthers => {}
        FrameExclusion::CurrentRow => text.push_str(" EXCLUDE CURRENT ROW"),
        FrameExclusion::Group => text.push_str(" EXCLUDE GROUP"),
        FrameExclusion::Ties => text.push_str(" EXCLUDE TIES"),
    }
    Ok(text)
}

/// `w1 AS (PARTITION BY b ORDER BY a ROWS UNBOUNDED PRECEDING)` (PG `show_window_def`). Window keys carry
/// no direction or NULLS information.
pub(in super::super) fn window_text(st: &PlannerState<'_>, w: &WindowAggNode, sc: Scope<'_>) -> Result<String> {
    let mut parts: Vec<String> = Vec::new();
    if !w.partition_by.is_empty() {
        let items = render_all(st, &w.partition_by, sc)?;
        parts.push(format!("PARTITION BY {}", items.join(", ")));
    }
    if !w.order_by.is_empty() {
        let mut items = Vec::with_capacity(w.order_by.len());
        for k in &w.order_by {
            items.push(render_one(st, &k.expr, sc)?);
        }
        parts.push(format!("ORDER BY {}", items.join(", ")));
    }
    if !w.frame.is_default {
        parts.push(frame_text(st, &w.frame, sc)?);
    }
    Ok(format!("{} AS ({})", quote_identifier(&w.window_name)?, parts.join(" ")))
}

/// `(l op r)` for each key pair; one pair stays bare, several are AND-ed (PG `Hash Cond`).
fn strip_binary_alias_cast<'a>(st: &PlannerState<'_>, e: &'a BoundExpr) -> &'a BoundExpr {
    if let ExprKind::Cast(c) = &e.kind
        && c.form == pgarbor_sql::ir::CoercionForm::Implicit
        && c.arg.ty.oid >= pgarbor_common::FIRST_NORMAL_OID
        && pgarbor_types::TypeEnv::user_cast(st.ctx.env, c.arg.ty.oid, e.ty.oid)
            .is_some_and(|r| r.method == pgarbor_types::catalog_data::CastMethod::Binary)
    {
        return &c.arg;
    }
    e
}

pub(in super::super) fn hash_cond_text(st: &PlannerState<'_>, h: &HashJoinNode, sc: Scope<'_>) -> Result<Option<String>> {
    let mut conds: Vec<BoundExpr> = Vec::new();
    for ((l, r), op) in h.outer_keys.iter().zip(h.inner_keys.iter()).zip(h.eq_ops.iter()) {
        // Strip implicit binary-coercible user-alias casts inserted for executor key matching
        // (`createplan.rs::get_switched_clauses`) so EXPLAIN prints `t2.a = t1.b` without `OPERATOR(...)`.
        let args = vec![strip_binary_alias_cast(st, l).clone(), strip_binary_alias_cast(st, r).clone()];
        conds.push(BoundExpr::new(ExprKind::Op(Box::new(OpExpr { op: op.clone(), args })), TypeId::BOOL));
    }
    if conds.is_empty() {
        return Ok(None);
    }
    Ok(Some(render_one(st, &BoundExpr::and_all(conds), sc)?))
}

/// `(l = r)` for each merge key pair (MergeKey has no operator reference, so the text is built here).
pub(in super::super) fn merge_cond_text(st: &PlannerState<'_>, m: &MergeJoinNode, sc: Scope<'_>) -> Result<Option<String>> {
    let mut parts: Vec<String> = Vec::new();
    for (l, r) in m.left_keys.iter().zip(m.right_keys.iter()) {
        let side = |e: &BoundExpr| -> Result<String> {
            let text = render_one(st, e, sc)?;
            let known = sc.below.iter().any(|k| k.level == sc.level && k.expr == *e);
            Ok(match &pgarbor_sql::predicate::strip_relabel(key_expr(st, e)).kind {
                ExprKind::Column(_) | ExprKind::InputRef(_) => text,
                _ if known => text,
                _ => format!("({text})"),
            })
        };
        let left = side(&l.expr)?;
        let right = side(&r.expr)?;
        parts.push(format!("({left} = {right})"));
    }
    Ok(match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(format!("({})", parts.join(" AND "))),
    })
}
