//! Outer-join reduction and useless left-join removal split from `prepjointree.rs`.
use pgarbor_catalog::model::{acl_mode, RelKind};
use pgarbor_common::{Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{BoolOp, BoolTestKind, BoundExpr, ExprKind, RulePrivilege, SubLinkKind};

use super::super::initsplan::{forced_null, Entry, Kind, Problem, Tree, Visible};
use super::super::relids::{NullSets, Relids};
use super::prepjointree_helpers::{
    array_provably_nonempty, members, null_column, quals_prove_unique_entry,
    single_entry_rhs, top_above_cols, tree_quals_refs,
};
use crate::context::PlannerState;
use crate::logical::{LogicalPlan, ScanSource};
use crate::pushdown::{is_strict_for_rels, is_volatile};

impl Problem {
    /// PG 18.7 `reduce_outer_joins_pass2`: reduce outer joins to inner joins (or full joins to
    /// left/right joins) when upper/enclosing quals reject null-extended rows, and reduce left
    /// joins to antijoins when upper quals force a RHS column NULL that the join's own quals (or
    /// pushed-down RHS filter quals) force non-null.
    ///
    /// Returns `(inner_reduced, partial_reduced)` so callers can strip removed outer-join relids
    /// from `NullSets` indices across the tree, computed PHVs, `visible`, and `join_scopes`.
    pub(super) fn reduce_outer_joins(&self, tree: &mut Tree) -> Result<(Relids, Vec<(u32, Relids)>)> {
        let mut inner_reduced = Relids::EMPTY;
        let mut partial_reduced = Vec::new();
        self.reduce_outer_joins_pass2(
            tree,
            Relids::EMPTY,
            &[],
            &mut inner_reduced,
            &mut partial_reduced,
        )?;
        Ok((inner_reduced, partial_reduced))
    }

    fn reduce_outer_joins_pass2(
        &self,
        tree: &mut Tree,
        nonnullable_rels: Relids,
        forced_null_vars: &[(u32, i16)],
        inner_reduced: &mut Relids,
        partial_reduced: &mut Vec<(u32, Relids)>,
    ) -> Result<()> {
        pgarbor_common::stack::check()?;
        let collect_forced_nulls = |quals: &[BoundExpr], out: &mut Vec<(u32, i16)>| {
            for q in quals {
                if let (Some(rt), Some(c)) = (forced_null(q), null_column(q)) {
                    out.push((NullSets::entry(rt), c.attnum));
                }
            }
        };
        let collect_nonnullable = |quals: &[BoundExpr]| {
            quals.iter().fold(Relids::EMPTY, |acc, q| acc.or(self.find_nonnullable_rels(q, true)))
        };
        match tree {
            Tree::Entry(_) => Ok(()),
            Tree::Where { input, quals } => {
                let pass_nonnull = nonnullable_rels.or(collect_nonnullable(quals));
                let mut pass_forced = forced_null_vars.to_vec();
                collect_forced_nulls(quals, &mut pass_forced);
                self.reduce_outer_joins_pass2(
                    input,
                    pass_nonnull,
                    &pass_forced,
                    inner_reduced,
                    partial_reduced,
                )
            }
            Tree::Join { kind, left, right, quals, id, list } => {
                let orig_kind = *kind;
                let left_rels = members(left);
                let right_rels = members(right);
                match *kind {
                    Kind::Inner | Kind::Semi | Kind::Anti => {}
                    Kind::Left => {
                        if nonnullable_rels.meets(right_rels) {
                            *kind = Kind::Inner;
                        }
                    }
                    Kind::Full => {
                        let kill_left = nonnullable_rels.meets(left_rels);
                        let kill_right = nonnullable_rels.meets(right_rels);
                        match (kill_left, kill_right) {
                            (true, true) => {
                                *kind = Kind::Inner;
                            }
                            (true, false) => {
                                *kind = Kind::Left;
                                if *id != 0 {
                                    partial_reduced.push((*id, left_rels));
                                }
                            }
                            (false, true) => {
                                std::mem::swap(left, right);
                                *list = None;
                                *kind = Kind::Left;
                                if *id != 0 {
                                    partial_reduced.push((*id, right_rels));
                                }
                            }
                            (false, false) => {}
                        }
                    }
                }
                let right_rels = if orig_kind == Kind::Full && *kind == Kind::Left && !partial_reduced.is_empty() {
                    members(right)
                } else {
                    right_rels
                };
                if *kind == Kind::Left && !forced_null_vars.is_empty() {
                    for (entry, attnum) in forced_null_vars.iter().filter(|(e, _)| right_rels.has(*e)) {
                        if self.never_null_in(quals, *entry, *attnum)?
                            || self.right_never_null(right, *entry, *attnum)?
                        {
                            *kind = Kind::Anti;
                            break;
                        }
                    }
                }
                if *kind == Kind::Inner && orig_kind != Kind::Inner && *id != 0 {
                    *inner_reduced = inner_reduced.with(*id);
                    *id = 0;
                }
                match *kind {
                    Kind::Full => {
                        self.reduce_outer_joins_pass2(left, Relids::EMPTY, &[], inner_reduced, partial_reduced)?;
                        self.reduce_outer_joins_pass2(right, Relids::EMPTY, &[], inner_reduced, partial_reduced)
                    }
                    Kind::Inner | Kind::Semi => {
                        let pass_nonnull = nonnullable_rels.or(collect_nonnullable(quals));
                        let mut pass_forced = forced_null_vars.to_vec();
                        collect_forced_nulls(quals, &mut pass_forced);
                        self.reduce_outer_joins_pass2(
                            left,
                            pass_nonnull,
                            &pass_forced,
                            inner_reduced,
                            partial_reduced,
                        )?;
                        self.reduce_outer_joins_pass2(
                            right,
                            pass_nonnull,
                            &pass_forced,
                            inner_reduced,
                            partial_reduced,
                        )
                    }
                    Kind::Left | Kind::Anti => {
                        let local_nonnull = collect_nonnullable(quals);
                        let mut local_forced = Vec::new();
                        collect_forced_nulls(quals, &mut local_forced);
                        self.reduce_outer_joins_pass2(
                            left,
                            nonnullable_rels,
                            forced_null_vars,
                            inner_reduced,
                            partial_reduced,
                        )?;
                        self.reduce_outer_joins_pass2(
                            right,
                            local_nonnull,
                            &local_forced,
                            inner_reduced,
                            partial_reduced,
                        )
                    }
                }
            }
        }
    }

    /// PG 18.7 `find_nonnullable_rels_walker` (`src/backend/optimizer/util/clauses.c`).
    fn find_nonnullable_rels(&self, e: &BoundExpr, top_level: bool) -> Relids {
        match &e.kind {
            ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 => {
                let entry = NullSets::entry(c.rt_index);
                if let Some(comp) = self.computed(entry, c.attnum) {
                    let mut out = self.find_nonnullable_rels(&comp.expr, top_level);
                    if !comp.multi_member && comp.within.single().is_some() {
                        out = out.or(comp.within);
                    }
                    out
                } else {
                    Relids::one(entry)
                }
            }
            ExprKind::Op(o) if o.op.strict => o
                .args
                .iter()
                .fold(Relids::EMPTY, |acc, a| acc.or(self.find_nonnullable_rels(a, false))),
            ExprKind::FuncCall(f) if f.strict && !f.retset => f
                .args
                .iter()
                .fold(Relids::EMPTY, |acc, a| acc.or(self.find_nonnullable_rels(a, false))),
            ExprKind::ScalarArrayOp(s)
                if s.op.strict && ((s.use_or && top_level) || array_provably_nonempty(&s.right)) =>
            {
                self.find_nonnullable_rels(&s.left, false)
                    .or(self.find_nonnullable_rels(&s.right, false))
            }
            ExprKind::Bool(b) => match b.op {
                BoolOp::And if top_level => b
                    .args
                    .iter()
                    .fold(Relids::EMPTY, |acc, a| acc.or(self.find_nonnullable_rels(a, true))),
                BoolOp::And | BoolOp::Or => {
                    let mut iter = b.args.iter().map(|a| self.find_nonnullable_rels(a, top_level));
                    let Some(mut acc) = iter.next() else { return Relids::EMPTY };
                    for r in iter {
                        acc = acc.and(r);
                        if acc.is_empty() {
                            break;
                        }
                    }
                    acc
                }
                BoolOp::Not => b
                    .args
                    .first()
                    .map_or(Relids::EMPTY, |a| self.find_nonnullable_rels(a, false)),
            },
            ExprKind::Cast(c) if crate::pushdown::strict_cast(&c.plan, |_| false) => {
                self.find_nonnullable_rels(&c.arg, top_level)
            }
            ExprKind::Collate(c) => self.find_nonnullable_rels(&c.arg, top_level),
            ExprKind::NullTest(t) if top_level && !t.is_null && !t.row_semantics => {
                self.find_nonnullable_rels(&t.arg, false)
            }
            ExprKind::BooleanTest(t)
                if top_level
                    && matches!(
                        t.test,
                        BoolTestKind::IsTrue | BoolTestKind::IsFalse | BoolTestKind::IsNotUnknown
                    ) =>
            {
                self.find_nonnullable_rels(&t.arg, false)
            }
            ExprKind::SubPlan(sp)
                if (top_level && sp.kind == SubLinkKind::Any)
                    || sp.kind == SubLinkKind::Row =>
            {
                let Some(test) = sp.test.as_deref() else { return Relids::EMPTY };
                match &test.kind {
                    ExprKind::Row(r) if !sp.ops.is_empty() => r
                        .args
                        .iter()
                        .zip(&sp.ops)
                        .fold(Relids::EMPTY, |acc, (a, op)| {
                            if op.strict {
                                acc.or(self.find_nonnullable_rels(a, false))
                            } else {
                                acc
                            }
                        }),
                    ExprKind::Row(_) => Relids::EMPTY,
                    _ if sp.ops.len() == 1 => {
                        if sp.ops[0].strict {
                            self.find_nonnullable_rels(test, false)
                        } else {
                            Relids::EMPTY
                        }
                    }
                    _ => self.find_nonnullable_rels(test, top_level),
                }
            }
            _ => Relids::EMPTY,
        }
    }

    /// Strip outer-join nulling relids removed by `reduce_outer_joins_pass2` from `tree`,
    /// `self.computed`, `visible`, and `self.join_scopes`.
    pub(super) fn strip_reduced_nulls(
        &mut self,
        tree: &mut Tree,
        visible: &mut Visible,
        inner_reduced: Relids,
        partial_reduced: &[(u32, Relids)],
    ) -> Result<()> {
        let computed_within: Vec<(u32, i16, Relids)> = self
            .computed
            .iter()
            .map(|c| (c.entry, c.attnum, c.within))
            .collect();
        let strip_expr = |nulls: &mut NullSets, e: BoundExpr| -> Result<BoundExpr> {
            e.transform(&mut |mut e: BoundExpr| {
                if let ExprKind::Column(c) = &mut e.kind
                    && c.levels_up == 0 {
                        let entry = NullSets::entry(c.rt_index);
                        let mut joins = nulls.joins(c.rt_index).minus(inner_reduced);
                        for &(oj_id, side) in partial_reduced {
                            let on_side = side.has(entry)
                                || computed_within
                                    .iter()
                                    .find(|x| x.0 == entry && x.1 == c.attnum)
                                    .is_some_and(|x| x.2.within(side));
                            if on_side {
                                joins = joins.without(oj_id);
                            }
                        }
                        c.rt_index = nulls.index(entry, joins);
                    }
                Ok(e)
            })
        };
        fn strip_tree(
            nulls: &mut NullSets,
            tree: &mut Tree,
            f: &dyn Fn(&mut NullSets, BoundExpr) -> Result<BoundExpr>,
        ) -> Result<()> {
            match tree {
                Tree::Entry(_) => Ok(()),
                Tree::Where { input, quals } => {
                    for q in quals.iter_mut() {
                        let old = std::mem::replace(q, BoundExpr::bool_const(true));
                        *q = f(nulls, old)?;
                    }
                    strip_tree(nulls, input, f)
                }
                Tree::Join { left, right, quals, .. } => {
                    for q in quals.iter_mut() {
                        let old = std::mem::replace(q, BoundExpr::bool_const(true));
                        *q = f(nulls, old)?;
                    }
                    strip_tree(nulls, left, f)?;
                    strip_tree(nulls, right, f)
                }
            }
        }
        strip_tree(&mut self.nulls, tree, &strip_expr)?;
        for c in &mut self.computed {
            let old = std::mem::replace(&mut c.expr, BoundExpr::bool_const(true));
            c.expr = strip_expr(&mut self.nulls, old)?;
            c.within = c.within.minus(inner_reduced);
            c.at = c.at.minus(inner_reduced);
        }
        for (rt, joins) in visible.iter_mut() {
            *joins = joins.minus(inner_reduced);
            for &(oj_id, side) in partial_reduced {
                let on_side = side.has(*rt)
                    || computed_within
                        .iter()
                        .any(|x| x.0 == *rt && x.2.within(side));
                if on_side {
                    *joins = joins.without(oj_id);
                }
            }
        }
        if !inner_reduced.is_empty() {
            self.join_scopes.retain(|(_, jid)| !inner_reduced.has(*jid));
        }
        Ok(())
    }

    /// Whether any non-nullable filter qual inside a LEFT JOIN's right subtree guarantees
    /// `(entry, attnum)` is non-null on every matched row (e.g. `t2.a = 1` pushed down into `t2`).
    fn right_never_null(&self, tree: &Tree, entry: u32, attnum: i16) -> Result<bool> {
        match tree {
            Tree::Entry(_) => Ok(false),
            Tree::Where { input, quals } => {
                if self.never_null_in(quals, entry, attnum)? {
                    return Ok(true);
                }
                self.right_never_null(input, entry, attnum)
            }
            Tree::Join { kind, left, right, quals, .. } => match kind {
                Kind::Inner | Kind::Semi => {
                    if self.never_null_in(quals, entry, attnum)? {
                        return Ok(true);
                    }
                    Ok(self.right_never_null(left, entry, attnum)?
                        || self.right_never_null(right, entry, attnum)?)
                }
                Kind::Left | Kind::Anti => self.right_never_null(left, entry, attnum),
                Kind::Full => Ok(false),
            },
        }
    }

    /// Whether one of `quals` fails when the column is NULL, whatever the others are.
    fn never_null_in(&self, quals: &[BoundExpr], entry: u32, attnum: i16) -> Result<bool> {
        const ONLY: u32 = u32::MAX;
        for q in quals {
            let q = q.clone().transform(&mut |mut e: BoundExpr| {
                if let ExprKind::Column(c) = &mut e.kind
                    && c.levels_up == 0 && NullSets::entry(c.rt_index) == entry && c.attnum == attnum {
                        c.rt_index = ONLY;
                    }
                Ok(e)
            })?;
            if is_strict_for_rels(&q, &[ONLY])? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Drop `x IS NULL` / `x IS UNKNOWN` quals made redundant by an antijoin strictly below them
    /// (PG `check_redundant_nullability_qual`, fallout from bug #19560).
    pub(super) fn drop_redundant_nullability_quals(&self, tree: &mut Tree, anti: Relids) {
        let keep = |q: &BoundExpr| {
            !forced_null(q).is_some_and(|rt| self.nulls.joins(rt).meets(anti))
        };
        match tree {
            Tree::Entry(_) => {}
            Tree::Where { input, quals } => {
                quals.retain(keep);
                self.drop_redundant_nullability_quals(input, anti);
                if quals.is_empty() {
                    let inner = std::mem::replace(input.as_mut(), Tree::Entry(0));
                    *tree = inner;
                }
            }
            Tree::Join { left, right, quals, .. } => {
                quals.retain(keep);
                self.drop_redundant_nullability_quals(left, anti);
                self.drop_redundant_nullability_quals(right, anti);
            }
        }
    }

    /// Remove left joins whose right side is a single plain table proved unique by the join
    /// quals and unreferenced outside the join (PG `remove_useless_joins`). Running this after
    /// `reduce_to_anti` and `drop_redundant_nullability_quals` handles joins exposed by bug #19560
    /// (`join.out` 3279, 3294).
    pub(super) fn remove_useless_left_joins(&mut self, st: &mut PlannerState, tree: &mut Tree, lp: &LogicalPlan) -> Result<()> {
        let Some(above_cols) = top_above_cols(lp) else { return Ok(()) };
        while self.remove_one_left_join(st, tree, above_cols)? {}
        Ok(())
    }

    fn remove_one_left_join(&mut self, st: &mut PlannerState, tree: &mut Tree, above_cols: &[(u32, i16)]) -> Result<bool> {
        let snapshot_tree = tree_quals_refs(tree);
        self.remove_one_left_join_at(st, tree, above_cols, &snapshot_tree)
    }

    fn remove_one_left_join_at(
        &mut self,
        st: &mut PlannerState,
        tree: &mut Tree,
        above_cols: &[(u32, i16)],
        all_refs: &[(usize, Relids)],
    ) -> Result<bool> {
        // Track node preorder index to exclude the candidate join's own quals and right subtree.
        let mut cursor = 0usize;
        self.remove_one_left_join_walk(st, tree, above_cols, all_refs, &mut cursor)
    }

    fn remove_one_left_join_walk(
        &mut self,
        st: &mut PlannerState,
        tree: &mut Tree,
        above_cols: &[(u32, i16)],
        all_refs: &[(usize, Relids)],
        cursor: &mut usize,
    ) -> Result<bool> {
        pgarbor_common::stack::check()?;
        let here = *cursor;
        *cursor += 1;
        let remove = match tree {
            Tree::Entry(_) => return Ok(false),
            Tree::Where { input, .. } => {
                return self.remove_one_left_join_walk(st, input, above_cols, all_refs, cursor);
            }
            Tree::Join { kind, left, right, quals, id, .. } => {
                let left_start = *cursor;
                if self.remove_one_left_join_walk(st, left, above_cols, all_refs, cursor)? {
                    return Ok(true);
                }
                let right_start = *cursor;
                if self.remove_one_left_join_walk(st, right, above_cols, all_refs, cursor)? {
                    return Ok(true);
                }
                let right_end = *cursor;
                let _ = left_start;
                if *kind != Kind::Left {
                    return Ok(false);
                }
                let Some((r, right_quals)) = single_entry_rhs(right) else { return Ok(false) };
                if above_cols.iter().any(|(rt, _)| *rt == r) {
                    return Ok(false);
                }
                // Any qual outside this join's own ON clause and RHS subtree referencing `r` blocks removal.
                if all_refs.iter().any(|(idx, rels)| *idx != here && !(*idx >= right_start && *idx < right_end) && rels.has(r)) {
                    return Ok(false);
                }
                if self.other_entry_references(r) {
                    return Ok(false);
                }
                let left_rels = members(left);
                if self.computed.iter().any(|c| {
                    if c.reads.has(r) || self.relids(&c.expr).has(r) {
                        return true;
                    }
                    c.within.has(r) && (!c.within.has(*id) || !left_rels.meets(c.within))
                }) {
                    return Ok(false);
                }
                if quals.iter().chain(right_quals).any(|q| is_volatile(q) || q.contains_sublink()) {
                    return Ok(false);
                }
                let Some(scan) = self.entry(r).and_then(Entry::scan).cloned() else { return Ok(false) };
                let ScanSource::Table { table, is_virtual: false } = &scan.source else { return Ok(false) };
                if scan.with_rowid
                    || st.is_inherit_scan(self.level, r)
                    || table.oid < FIRST_NORMAL_OID
                    || !st.ctx.env.snapshot().relation(table.oid).is_some_and(|rel| rel.kind == RelKind::Table)
                {
                    return Ok(false);
                }
                if scan.policies.iter().any(|p| {
                    is_volatile(&p.qual)
                        || p.qual.any(&mut |e| matches!(e.kind, ExprKind::SubPlan(_)))
                }) {
                    return Ok(false);
                }
                if !quals_prove_unique_entry(st, table.oid, r, quals, right_quals) {
                    return Ok(false);
                }
                Some((r, *id, table.clone(), scan.policies.clone()))
            }
        };
        let Some((r, oj_id, table, policies)) = remove else { return Ok(false) };
        if let Some(oid) = table.select_acl {
            st.unscanned.push(RulePrivilege {
                table: oid,
                mode: acl_mode::SELECT,
                columns: table.select_cols.clone(),
                check_as: table.check_as,
            });
        }
        st.note_relation(table.oid)?;
        for p in &policies {
            crate::join_removal::preserve_uncorrelated_sublinks(st, &p.qual)?;
        }
        self.base = self.base.without(r);
        if let Some(slot) = self.entries.get_mut(r as usize) {
            *slot = None;
        }
        self.join_scopes.retain(|(_, jid)| *jid != oj_id);
        for (scope, _) in &mut self.join_scopes {
            *scope = scope.without(r);
        }
        for c in &mut self.computed {
            if c.within.has(r) && c.within.has(oj_id) {
                c.within = c.within.without(r).without(oj_id);
                c.at = c.at.without(r).without(oj_id);
            }
        }
        if let Tree::Join { left, .. } = tree {
            let kept = std::mem::replace(left.as_mut(), Tree::Entry(0));
            *tree = kept;
        }
        Ok(true)
    }
}
