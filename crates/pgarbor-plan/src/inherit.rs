//! Inheritance / partition expansion of table scans (amendments pgarbor-plan-05, plan-partition-members). PG references:
//! `optimizer/util/inherit.c` (`expand_inherited_rtentry`, `make_inh_translation_list`),
//! `optimizer/path/allpaths.c` (`set_append_rel_pathlist`), `util/plancat.c` (`relation_excluded_by_constraints`).
//!
//! A range entry for a table that has inheritance children (or partitions) and was not written
//! `ONLY` scans the whole inheritance tree (`build::build_range_scan` records it in
//! `PlannerState::inherit_scans`). [`expand`] makes a range entry of its own for every member that can have rows the
//! query asks for ([`PlannerState::append_rels`]), with the conditions in terms of its columns.
//! [`plan_inherited_scan`] plans one scan per member that has storage (the parent itself first, then descendants
//! breadth-first; partitions by their bounds, each with all below it) and an `Append` over them. Each member scan is
//! projected to the PARENT's row layout: parent columns are matched by name (dropped parent columns are NULL),
//! `tableoid` becomes the member's OID, and the rowid slot (UPDATE/DELETE targets) carries
//! `ROW(member oid, rowid)` for members other than the parent itself (`pgarbor_exec::dml_inherit`
//! decodes it).
use std::rc::Rc;

use pgarbor_catalog::model::constraint::ConstraintKind;
use pgarbor_catalog::model::Relation;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::{BoolOp, BoundExpr, CastExpr, CoercionForm, ExprKind, NullTest, RowExpr};
use pgarbor_catalog::model::relation::GeneratedKind;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::cast::{lookup::plan_cast, CastContext, CastPlan, CastStep};
use pgarbor_types::{oids, Datum, TypeId};

use crate::relstats::StatReader;
use crate::bitmap::key_expr;
use crate::context::{ConstraintExclusion, PlannerState};
use crate::cost;
use crate::index;
use crate::partprune::PruneTree;
use crate::logical::{LogicalPlan, LogicalScan, Policy, ScanSource};
use crate::plan::{NodeKind, PlanNode, TableRef, UnscannedRelation};
use crate::proof;
use crate::prune;
use crate::simplify::split_conjuncts;
use crate::append::{Input, Shape};
use crate::ordered_append::{column_of, PartitionOrder};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{ScanDirection, SortKeySpec};
use crate::wanted::{Equal, Wanted};

/// Parent attnum -> member attnum (by column name), `None` for dropped parent columns.
pub fn attribute_map(parent: &Relation, member: &Relation) -> Vec<Option<i16>> {
    parent
        .columns
        .iter()
        .map(|c| if c.dropped { None } else { member.column_by_name(&c.name).map(|m| m.attnum) })
        .collect()
}

/// PG `make_inh_translation_list`: a child that was kept from an earlier look at the catalog
/// (`CatalogEnv::with_kept_members`) can have been altered since it left the parent.
fn check_translation(parent: &Relation, member: &Relation) -> Result<()> {
    for column in parent.columns.iter().filter(|c| !c.dropped) {
        let of = |what: &str| format!("{what} \"{}\" of relation \"{}\"", column.name, member.name);
        let Some(own) = member.column_by_name(&column.name) else {
            return Err(PgError::internal(format!("could not find inherited {}", of("attribute"))));
        };
        let differs = if own.type_id != column.type_id {
            "type"
        } else if own.collation != column.collation {
            "collation"
        } else {
            continue;
        };
        let message = format!("{} does not match parent's {differs}", of("attribute"));
        return Err(PgError::new(SqlState::INVALID_COLUMN_DEFINITION, message));
    }
    Ok(())
}

/// Rewrite `Column{levels_up: 0, rt_index: rt, attnum > 0}` through `map` (parent attnum -> member attnum).
pub fn map_columns(e: BoundExpr, rt: u32, map: &[Option<i16>]) -> Result<BoundExpr> {
    e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        if let ExprKind::Column(c) = &x.kind
            && c.levels_up == 0 && c.rt_index == rt && c.attnum > 0 {
                let mapped = map.get((c.attnum - 1) as usize).copied().flatten();
                return match mapped {
                    Some(a) => {
                        let mut c2 = *c;
                        c2.attnum = a;
                        Ok(BoundExpr::new(ExprKind::Column(c2), x.ty))
                    }
                    None => Ok(BoundExpr::null(x.ty)),
                };
            }
        Ok(x)
    })
}

/// A table below another in an inheritance tree, as a range entry of its own (PG `AppendRelInfo`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AppendRel {
    /// Range entry of the table it was reached from, in the same query level.
    pub parent: u32,
    pub table: Oid,
}

/// The columns of one range entry in terms of a member of its tree.
#[derive(Clone, Debug)]
pub(crate) struct Translation {
    from: u32,
    to: u32,
    /// Attribute numbers of the member by those of the other table less one.
    map: Vec<Option<i16>>,
    /// The conversion of the member's whole row to the row type of the other table, when the two differ (PG
    /// `ConvertRowtypeExpr`): the member may have more columns, or in another order.
    row: Option<CastPlan>,
}

/// Whether `c` converts a row to the row type of a table it inherits from: the only implicit conversion
/// between two row types (a cast that names another row type converts by position).
fn is_row_conversion(c: &CastExpr) -> bool {
    c.form == CoercionForm::Implicit && c.plan.to.oid != oids::RECORD && matches!(c.plan.steps.as_slice(), [CastStep::RecordCoerce { .. }])
}

impl Translation {
    /// The first `columns` columns of the entry `from` as those of the entry `to`.
    pub(crate) fn renamed(from: u32, to: u32, columns: i16) -> Translation {
        Translation { from, to, map: (1..=columns).map(Some).collect(), row: None }
    }

    pub(crate) fn entry(&self) -> u32 {
        self.to
    }

    pub(crate) fn apply(&self, e: BoundExpr) -> Result<BoundExpr> {
        e.transform(&mut |mut x: BoundExpr| -> Result<BoundExpr> {
            // A row that a level above converted: convert once, straight to that type (as PG does). Only
            // into such a conversion: any other cast of the row (`::text`) reads the converted row.
            if let (ExprKind::Cast(outer), Some(_)) = (&mut x.kind, &self.row) {
                if let (true, ExprKind::Cast(inner)) = (is_row_conversion(outer), &outer.arg.kind)
                    && matches!(&inner.arg.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == self.to && c.attnum == 0)
                        && inner.plan.to == outer.plan.from
                    {
                        outer.plan.from = inner.plan.from;
                        outer.arg = inner.arg.clone();
                    }
                return Ok(x);
            }
            let ExprKind::Column(c) = &x.kind else { return Ok(x) };
            if c.levels_up != 0 || c.rt_index != self.from {
                return Ok(x);
            }
            let mut to = *c;
            to.rt_index = self.to;
            if let (0, Some(plan)) = (c.attnum, &self.row) {
                let own = BoundExpr { kind: ExprKind::Column(to), ty: plan.from, ..x };
                let cast = CastExpr { arg: own, plan: plan.clone(), form: CoercionForm::Implicit };
                return Ok(BoundExpr::new(ExprKind::Cast(Box::new(cast)), plan.to));
            }
            if c.attnum > 0 {
                let Some(attnum) = usize::try_from(c.attnum - 1).ok().and_then(|i| self.map.get(i).copied().flatten()) else {
                    return Ok(BoundExpr::null(x.ty));
                };
                to.attnum = attnum;
            }
            Ok(BoundExpr { kind: ExprKind::Column(to), ..x })
        })
    }

    /// `e`, in the terms of the member, in those of the other table. `None` if it reads a column that this does not have.
    pub(crate) fn back(&self, e: BoundExpr) -> Result<Option<BoundExpr>> {
        let mut known = true;
        let e = e.transform(&mut |mut x: BoundExpr| -> Result<BoundExpr> {
            if let ExprKind::Column(c) = &mut x.kind
                && c.levels_up == 0 && c.rt_index == self.to {
                    c.rt_index = self.from;
                    if c.attnum > 0 {
                        match self.map.iter().position(|a| *a == Some(c.attnum)) {
                            Some(at) => c.attnum = at as i16 + 1,
                            None => known = false,
                        }
                    }
                }
            Ok(x)
        })?;
        Ok(known.then_some(e))
    }

    pub(crate) fn all(&self, exprs: &[BoundExpr]) -> Result<Vec<BoundExpr>> {
        exprs.iter().map(|e| self.apply(e.clone())).collect()
    }

    /// First by `self`, then by `next`.
    pub(crate) fn then(&self, next: &Translation) -> Translation {
        let through = |a: &Option<i16>| a.and_then(|a| next.map.get(usize::try_from(a - 1).ok()?).copied().flatten());
        let row = match (&self.row, &next.row) {
            (Some(up), Some(down)) => Some(CastPlan { from: down.from, ..up.clone() }),
            (up, down) => up.clone().or_else(|| down.clone()),
        };
        Translation { from: self.from, to: next.to, map: self.map.iter().map(through).collect(), row }
    }
}

/// A member of an inheritance tree that can have rows the query asks for.
#[derive(Clone, Debug)]
pub(crate) struct Member {
    pub rt: u32,
    pub table: Oid,
    /// Place among the partitions of the table above it (`PartitionBounds::parts`).
    pub place: usize,
    /// The conditions on the scan in terms of the member.
    pub quals: Vec<BoundExpr>,
    policies: Vec<Policy>,
    /// From the columns of the table the query names.
    pub columns: Translation,
    /// The partitions of a partitioned member.
    pub parts: Vec<Member>,
    /// From the columns of the table above it.
    pub from_parent: Translation,
    /// What the executor can do about the partitions of a partitioned member.
    run: prune::RunTimeSteps,
}

impl Member {
    /// The members with rows of their own, in the order PostgreSQL reads them.
    pub(crate) fn leaves<'m>(members: &'m [Member], out: &mut Vec<&'m Member>, snap: &CatalogSnapshot) {
        for m in members {
            if snap.is_partitioned(m.table) {
                Member::leaves(&m.parts, out, snap);
            } else {
                out.push(m);
            }
        }
    }
}

/// The range entry of `child`, a member of the tree of entry `parent` of the current query level.
fn member_entry(st: &mut PlannerState, parent: u32, child: &Relation, map: &[Option<i16>]) -> u32 {
    let level = st.cur_level;
    let known = st.append_rels.iter().find(|((l, _), r)| *l == level && r.parent == parent && r.table == child.oid);
    if let Some(((_, rt), _)) = known {
        return *rt;
    }
    let explain = st.ctx.options.for_explain;
    let Some(names) = st.range_names.get_mut(level as usize) else { return parent };
    let name = match usize::try_from(parent).ok().and_then(|p| names.get(p.checked_sub(1)?)).filter(|_| explain) {
        Some((alias, columns)) => {
            // A column goes by the name the query gives it.
            let given = |attnum: i16| map.iter().position(|a| *a == Some(attnum)).and_then(|i| columns.get(i));
            let columns = child.columns.iter().map(|c| given(c.attnum).unwrap_or(&c.name).clone()).collect();
            (alias.clone(), columns)
        }
        None => Default::default(),
    };
    names.push(name);
    let rt = names.len() as u32;
    st.append_rels.insert((level, rt), AppendRel { parent, table: child.oid });
    rt
}

/// The members of the tree of `rel`, range entry `rt` with the conditions `quals`, that can have rows passing them.
/// `columns` leads from the table the query names to `rel`.
fn expand(st: &mut PlannerState, rel: &Relation, rt: u32, quals: &[BoundExpr], policies: &[Policy], columns: Option<&Translation>) -> Result<Vec<Member>> {
    pgarbor_common::stack::check()?;
    let snap = st.ctx.env.snapshot().clone();
    let partitioned = snap.is_partitioned(rel.oid);
    let mut tables: Vec<(usize, Oid)> = Vec::new();
    if partitioned {
        let bounds = st.partition_bounds(rel)?;
        let live = prune::matching(st, rel, rt, &bounds, quals)?;
        for (place, part) in bounds.parts.iter().enumerate() {
            if live.contains(&place) {
                tables.push((place, *part));
            } else {
                note_tree(st, &snap, *part)?;
            }
        }
    } else {
        tables.extend(st.ctx.env.without_other_temp(st.ctx.env.inheritance_members(rel.oid)).into_iter().enumerate());
    }
    let mut out = Vec::with_capacity(tables.len());
    for (place, table) in tables {
        let Some(child) = snap.relation(table) else { continue };
        st.note_relation(table)?;
        note_reader(st, rel.oid, table);
        if !partitioned {
            check_translation(rel, child)?;
        }
        let map = attribute_map(rel, child);
        let row = match child.rowtype == rel.rowtype {
            true => None,
            false => plan_cast(st.ctx.env, TypeId::of(child.rowtype), TypeId::of(rel.rowtype), CastContext::Implicit).ok(),
        };
        let own = Translation { from: rt, to: member_entry(st, rt, child, &map), map, row };
        let mut member = Member {
            rt: own.to,
            table,
            place,
            quals: own.all(quals)?,
            policies: policies.iter().map(|p| Ok(Policy { level: p.level, qual: own.apply(p.qual.clone())?, merged: p.merged })).collect::<Result<_>>()?,
            columns: columns.map_or_else(|| own.clone(), |c| c.then(&own)),
            from_parent: own.clone(),
            parts: Vec::new(),
            run: prune::RunTimeSteps::default(),
        };
        crate::planner::decide_null_tests(st, &[(member.rt, table)], &mut member.quals);
        if member.quals.iter().any(|q| q.is_false_const() || q.is_null_const()) || contradicts_constraints(st, child, &member)? {
            continue;
        }
        if snap.is_partitioned(table) {
            note_partitioned(st, &snap, table);
            member.parts = expand(st, child, member.rt, &member.quals, &member.policies, Some(&member.columns))?;
            let bounds = st.partition_bounds(child)?;
            // Conditions that contradict each other when the parameters have values leave nothing to do at run time.
            member.run = prune::run_time(st, child, member.rt, &bounds, &member.quals)?.unwrap_or_default();
        } else if !child.kind.has_storage() && child.kind != pgarbor_catalog::model::RelKind::ForeignTable {
            continue;
        }
        out.push(member);
    }
    Ok(out)
}

/// The plan reads partitions of `table`, so running it locks the list of them.
fn note_partitioned(st: &mut PlannerState, snap: &CatalogSnapshot, table: Oid) {
    if snap.is_partitioned(table) && !st.partitioned.contains(&table) {
        st.partitioned.push(table);
    }
}

/// A table that is left out may have rows for the query after its bound was changed.
fn note_tree(st: &mut PlannerState, snap: &CatalogSnapshot, table: Oid) -> Result<()> {
    for member in snap.inheritance_tree(table) {
        st.note_dependency(member);
    }
    Ok(())
}

/// Whether the CHECK and NOT NULL constraints of a member say that it has no row for the query (PG
/// `relation_excluded_by_constraints`).
fn contradicts_constraints(st: &mut PlannerState, rel: &Relation, member: &Member) -> Result<bool> {
    if st.ctx.options.constraint_exclusion == ConstraintExclusion::Off {
        return Ok(false);
    }
    excluded(st, rel, member.rt, &member.quals, false)
}

/// Whether `quals` on `rel` as range entry `rt` contradict each other or its constraints. With `bound`, the bound of a
/// partition is one of them: PG looks at it for a partition the query names, not for one it reaches through its parent.
pub(crate) fn excluded(st: &mut PlannerState, rel: &Relation, rt: u32, quals: &[BoundExpr], bound: bool) -> Result<bool> {
    if quals.is_empty() {
        return Ok(false);
    }
    // A condition that may have another result when it is evaluated proves nothing.
    let fixed = |q: &&BoundExpr| {
        !q.any(&mut |e| match &e.kind {
            ExprKind::FuncCall(f) => f.volatility != Volatility::Immutable,
            ExprKind::Op(o) => o.op.volatility != Volatility::Immutable,
            ExprKind::ScalarArrayOp(o) => o.op.volatility != Volatility::Immutable,
            ExprKind::Param(_) | ExprKind::SubPlan(_) | ExprKind::SubLink(_) | ExprKind::OuterRef(_) | ExprKind::SqlValue(_) => true,
            _ => false,
        })
    };
    let asked: Vec<BoundExpr> = quals.iter().filter(fixed).cloned().collect();
    let env = st.ctx.env;
    if proof::refuted(env, &asked, &asked, true) {
        return Ok(true);
    }
    let snap = env.snapshot().clone();
    let checks = snap.constraints_of(rel.oid).into_iter().filter(|c| c.kind == ConstraintKind::Check && c.validated && c.enforced);
    let mut known = Vec::new();
    for check in checks.filter_map(|c| c.check.as_ref()) {
        known.extend(key_expr(st, check, rel.oid, rt)?.map(split_conjuncts).unwrap_or_default());
    }
    if bound && rel.partition_of.is_some() {
        known.extend(prune::partition_qual(st, rel, rt)?);
    }
    // A constraint names a VIRTUAL column, where the conditions of the query have its expression.
    let mut generated = Vec::new();
    for column in rel.columns.iter().filter(|c| !c.dropped && c.generated == Some(GeneratedKind::Virtual)) {
        let Some(generation) = &column.default else { continue };
        let Some(expr) = key_expr(st, &generation.expr, rel.oid, rt)? else { continue };
        generated.push((column.attnum, column.not_null, expr));
    }
    if !generated.is_empty() {
        for check in &mut known {
            let named = std::mem::replace(check, BoundExpr::bool_const(true));
            *check = named.transform(&mut |e: BoundExpr| -> Result<BoundExpr> {
                if let ExprKind::Column(c) = &e.kind
                    && c.levels_up == 0 && c.rt_index == rt
                        && let Some((.., expr)) = generated.iter().find(|(attnum, ..)| *attnum == c.attnum) {
                            return Ok(expr.clone());
                        }
                Ok(e)
            })?;
        }
    }
    // NOT NULL of a VIRTUAL column says so of its expression. Plain columns are decided by their null tests.
    for (_, _, arg) in generated.into_iter().filter(|(_, not_null, _)| *not_null) {
        let test = NullTest { arg, is_null: false, row_semantics: false };
        known.push(BoundExpr::new(ExprKind::NullTest(Box::new(test)), TypeId::BOOL));
    }
    known.retain(|q| fixed(&q));
    Ok(proof::refuted(env, &known, quals, false))
}

/// The scan of one member for `scan` of the table the query names.
pub(crate) fn member_scan(st: &PlannerState, scan: &LogicalScan, parent: &TableRef, member: &Member) -> Result<LogicalScan> {
    let snap = st.ctx.env.snapshot();
    let rel = snap.relation(member.table).ok_or_else(|| PgError::internal(format!("could not open relation with OID {}", member.table)))?;
    let table = TableRef {
        check_as: parent.check_as,
        select_cols: parent.select_cols.clone(),
        select_acl: parent.select_acl,
        oid: member.table,
        schema: snap.namespace(rel.namespace).map(|n| n.name.clone()).unwrap_or_default(),
        name: rel.name.clone(),
        alias: parent.alias.clone(),
        ncols: rel.columns.len() as u32,
        col_types: rel.columns.iter().map(|c| if c.dropped { TypeId::of(0) } else { c.type_id }).collect(),
    };
    let mut member_scan = LogicalScan {
        rt_index: member.rt,
        source: match &scan.source {
            ScanSource::Sample { sample, .. } => ScanSource::Sample { table, sample: sample.clone() },
            _ => ScanSource::Table { table, is_virtual: false },
        },
        quals: member.quals.clone(),
        with_rowid: scan.with_rowid,
        system: scan.system.clone(),
        policies: member.policies.clone(),
        reads: scan.reads.as_ref().map(|reads| member_reads(reads, &member.columns)).transpose()?,
    };
    // A null test that the NOT NULL constraints of this member decide (PG `apply_child_basequals`).
    let mut quals = std::mem::take(&mut member_scan.quals);
    crate::planner::drop_null_tests(st, &member_scan, &mut quals);
    member_scan.quals = quals;
    Ok(member_scan)
}

/// The members that the scan `scan` of the tree of `parent` reads.
/// The statistics of `child`, scanned as part of `parent`, are read with what may be read of the table the query names.
fn note_reader(st: &mut PlannerState, parent: Oid, child: Oid) {
    let of_parent: Vec<_> = st.stat_readers.iter().filter(|r| r.table == parent).copied().collect();
    for reader in of_parent {
        let reader = StatReader { table: child, root: reader.root.or(Some(parent)).filter(|root| *root != child), ..reader };
        if !st.stat_readers.contains(&reader) {
            st.stat_readers.push(reader);
        }
    }
}

pub(crate) fn members(st: &mut PlannerState, scan: &LogicalScan, parent: &TableRef) -> Result<Vec<Member>> {
    Ok(members_and_conditions(st, scan, parent)?.0)
}

/// [`members`], and the conditions by which they were chosen. These are made only once: they plan their sub-queries.
pub(crate) fn members_and_conditions(st: &mut PlannerState, scan: &LogicalScan, parent: &TableRef) -> Result<(Vec<Member>, Vec<BoundExpr>)> {
    let snap = st.ctx.env.snapshot().clone();
    let rel = snap.relation(parent.oid).ok_or_else(|| PgError::internal(format!("could not open relation with OID {}", parent.oid)))?;
    let (policies, quals) = crate::planner::scan_conditions(st, st.cur_level, scan)?;
    note_partitioned(st, &snap, parent.oid);
    if quals.iter().any(BoundExpr::is_false_const) {
        note_tree(st, &snap, parent.oid)?;
        return Ok((Vec::new(), quals));
    }
    let members = expand(st, rel, scan.rt_index, &quals, &policies, None)?;
    Ok((members, quals))
}

/// The ways to scan an inheritance tree (module docs).
pub(crate) fn scan_paths(st: &mut PlannerState, lp: &LogicalPlan, scan: &LogicalScan, parent: &TableRef, goal: &Goal, equal: Rc<Equal>) -> Result<Rel> {
    let snap = st.ctx.env.snapshot().clone();
    let (tree, quals) = members_and_conditions(st, scan, parent)?;
    let mut leaves = Vec::new();
    Member::leaves(&tree, &mut leaves, &snap);
    let whole = Rc::new((lp.clone(), scan.clone(), parent.clone()));
    let mut inputs = Vec::with_capacity(leaves.len());
    for member in leaves {
        inputs.push(member_paths(st, &whole, member, goal, &equal)?);
    }
    let (vars, out) = layout(lp, scan);
    if inputs.is_empty() {
        crate::unscanned::require_scan(st, parent);
        let mut node = no_rows(st, vars, out);
        // A partitioned table without partitions has no scan, but is still read.
        if let NodeKind::Result(result) = &mut node.kind {
            result.unscanned = vec![UnscannedRelation { table: parent.clone(), is_virtual: false }];
        }
        return Ok(Rel::of_node(st, node, equal));
    }
    if st.ctx.options.enable_partitionwise_aggregate && snap.is_partitioned(parent.oid) {
        crate::partition_agg::note_scan(st, lp.level, scan.rt_index, parent.oid, &tree)?;
    }
    let mut prune = if inputs.len() > 1 { prune_tree_of(st, scan.rt_index, parent, &quals, &tree)? } else { None };
    let partition_order = partition_order_of(
        st,
        PartitionOrderInput { rt: scan.rt_index, parent, tree: &tree, vars: &vars, quals: &quals },
        goal,
        &equal,
    )?;
    let (inputs, partition_order) = match partition_order {
        Some(order) => {
            let shape = Shape { vars: vars.clone(), out: out.clone(), rels: vec![scan.rt_index], ..Shape::default() };
            match by_partition(st, &tree, inputs, goal, &equal, &shape, &mut prune)? {
                Grouped::Yes(inputs) => (inputs, Some(order)),
                Grouped::No(inputs) => (inputs, None),
            }
        }
        None => (inputs, None),
    };
    let rel = crate::append::paths(st, &inputs, goal, Shape { vars, out, rels: vec![scan.rt_index], prune, partition_order })?;
    Ok(rel.with_equal(equal))
}

/// The rows of the tree of `parent` from the first one in the order `key`, if its members have indexes for that (PG
/// `build_minmax_path` over an append relation).
pub(crate) fn first_in_order(
    st: &mut PlannerState,
    lp: &LogicalPlan,
    scan: &LogicalScan,
    parent: &TableRef,
    key: SortKeySpec,
) -> Result<Option<PlanNode>> {
    let goal = Goal { order: vec![key.clone()], fraction: 1.0, ..Goal::default() };
    let rel = scan_paths(st, lp, scan, parent, &goal, Rc::new(Equal::of(&scan.quals)))?;
    let Some(path) = rel.sorted(std::slice::from_ref(&key), true).cloned() else { return Ok(None) };
    Ok(Some(path.build(st)?))
}

/// The ways to scan one member that are of use for `goal`. The rows have the columns of the parent, and so their orders are
/// in its terms.
fn member_paths(
    st: &mut PlannerState,
    whole: &Rc<(LogicalPlan, LogicalScan, TableRef)>,
    member: &Member,
    goal: &Goal,
    equal: &Rc<Equal>,
) -> Result<Input> {
    let scan = member_scan(st, &whole.1, &whole.2, member)?;
    let key = |k: &SortKeySpec| member.columns.apply(k.expr.clone()).ok().map(|expr| SortKeySpec { expr, ..k.clone() });
    let keys: Vec<SortKeySpec> = goal.order.iter().map_while(key).collect();
    let in_member = Equal::of(&scan.quals);
    let mut rel = Rel::new(goal.first_rows(), Rc::clone(equal));
    let table = match &scan.source {
        ScanSource::Table { table, .. } if !crate::planner::is_const_false(&scan.quals) => table.clone(),
        _ => {
            let node = plan_member(st, whole, member, Wanted { loops: goal.loops, ..Wanted::default() })?;
            return Ok(Input { rel: Rel::of_node(st, node, Rc::clone(equal)), keys: Vec::new() });
        }
    };
    let rows = cost::estimate_scan_rows(st, &scan)?;
    let read = scan.reads.as_ref().map(|r| r.columns.as_slice());
    let width = crate::relstats::RelEstimate::of(st, table.oid)?.map_or(0.0, |r| r.width(read));
    for choice in index::choices(st, &scan, &table, &keys, goal.loops)? {
        let order: Vec<SortKeySpec> = if goal.any_sequence {
            in_member.leading_in_any_sequence(&choice.order, &keys).into_iter().map(|i| goal.order[i].clone()).collect()
        } else {
            goal.order[..in_member.leading(&choice.order, &keys)].to_vec()
        };
        if let index::Pick::Index(_, dir) = &choice.pick
            && order.is_empty() && (*dir == ScanDirection::Backward || !choice.narrows) {
                continue;
            }
        let (whole, member) = (Rc::clone(whole), member.clone());
        let wanted = Wanted { keys: keys.clone(), loops: goal.loops, pick: Some(choice.pick), ..Wanted::default() };
        let path = Path::new(st, choice.cost, rows, width, move |st| plan_member(st, &whole, &member, wanted.clone()));
        rel.add(Path { disabled: choice.disabled, order, ..path });
    }
    Ok(Input { rel, keys: goal.order[..keys.len()].to_vec() })
}

enum Grouped {
    /// One input for each partition of the table.
    Yes(Vec<Input>),
    No(Vec<Input>),
}

/// Make one input of the leaves of each partition that is partitioned itself, which the order of the table above does not
/// reach into. The node of such a partition takes its levels of run-time pruning along.
fn by_partition(
    st: &mut PlannerState,
    tree: &[Member],
    inputs: Vec<Input>,
    goal: &Goal,
    equal: &Rc<Equal>,
    shape: &Shape,
    prune: &mut Option<Box<PruneTree>>,
) -> Result<Grouped> {
    let snap = st.ctx.env.snapshot().clone();
    let counts: Vec<usize> = tree
        .iter()
        .map(|m| {
            let mut leaves = Vec::new();
            Member::leaves(std::slice::from_ref(m), &mut leaves, &snap);
            leaves.len()
        })
        .collect();
    if counts.iter().all(|c| *c <= 1) {
        return Ok(Grouped::Yes(inputs));
    }
    if counts.iter().sum::<usize>() != inputs.len() {
        return Ok(Grouped::No(inputs));
    }
    let mut rest = inputs.into_iter();
    let mut own_prune = prune.as_mut().map(|p| p.group(&counts)).unwrap_or_default().into_iter();
    let mut out = Vec::with_capacity(tree.len());
    for (member, count) in tree.iter().zip(counts) {
        let pruning = own_prune.next().flatten();
        let mut own: Vec<Input> = rest.by_ref().take(count).collect();
        if own.len() < 2 {
            out.append(&mut own);
            continue;
        }
        let keys = own.iter().map(|i| i.keys.len()).min().unwrap_or(0);
        let keys = goal.order[..keys].to_vec();
        let inner = Shape { vars: shape.vars.clone(), out: shape.out.clone(), rels: vec![member.rt], prune: pruning, ..Shape::default() };
        let rel = crate::append::paths(st, &own, goal, inner)?.with_equal(Rc::clone(equal));
        out.push(Input { rel, keys });
    }
    Ok(Grouped::Yes(out))
}

/// Whether the condition `q` leaves only one value of the boolean `key`.
pub(crate) fn fixes_boolean(q: &BoundExpr, key: &BoundExpr) -> bool {
    let q = match &q.kind {
        ExprKind::Bool(b) if b.op == BoolOp::Not => b.args.first().unwrap_or(q),
        _ => q,
    };
    key.ty == TypeId::BOOL && crate::partitionwise::same(q, key)
}

struct PartitionOrderInput<'a> {
    rt: u32,
    parent: &'a TableRef,
    tree: &'a [Member],
    vars: &'a [BoundExpr],
    quals: &'a [BoundExpr],
}

/// The order in which the partitions `tree` follow each other, if their bounds do not interleave.
fn partition_order_of(
    st: &mut PlannerState,
    input: PartitionOrderInput<'_>,
    goal: &Goal,
    equal: &Rc<Equal>,
) -> Result<Option<PartitionOrder>> {
    let PartitionOrderInput { rt, parent, tree, vars, quals } = input;
    let snap = st.ctx.env.snapshot().clone();
    if goal.order.is_empty() {
        return Ok(None);
    }
    let Some(rel) = snap.relation(parent.oid) else { return Ok(None) };
    let Some(key) = &rel.partition_key else { return Ok(None) };
    let bounds = st.partition_bounds(rel)?;
    if !bounds.by_type() || !bounds.in_order(&tree.iter().map(|m| m.place).collect::<Vec<_>>()) {
        return Ok(None);
    }
    let mut exprs = key.exprs.iter();
    let mut keys = Vec::with_capacity(key.columns.len());
    for (attnum, collation) in key.columns.iter().zip(bounds.collations()) {
        let expr = match *attnum {
            0 => match exprs.next() {
                Some(stored) => crate::bitmap::key_expr(st, stored, parent.oid, rt)?,
                None => None,
            },
            attnum => column_of(vars.iter().chain(goal.order.iter().map(|k| &k.expr)).chain(quals), rt, attnum),
        };
        // A condition that is the key, or its negation, makes it a constant (PG `partkey_is_bool_constant_for_query`).
        if expr.as_ref().is_some_and(|e| !goal.order.iter().any(|k| k.orders(e)) && quals.iter().any(|q| fixes_boolean(q, e))) {
            continue;
        }
        keys.push((expr, collation));
    }
    Ok(Some(PartitionOrder { keys, equal: Rc::clone(equal) }))
}

/// What a table with members is in the query: its plan, its scan and its name.
pub(crate) type Whole = (LogicalPlan, LogicalScan, TableRef);

#[path = "inherit_plan.rs"]
mod plan_members;

use plan_members::{member_reads, plan_member};
pub(crate) use plan_members::{
    changed_members, in_parent_layout, layout, member_node, no_rows, prune_tree_of, with_conditions,
};

/// `ROW(member oid, rowid)`: the identity of a row of an inheritance member.
pub fn member_rowid(member: Oid, rowid: BoundExpr) -> BoundExpr {
    BoundExpr::new(
        ExprKind::Row(Box::new(RowExpr {
            args: vec![BoundExpr::constant(Datum::Oid(member), TypeId::OID), rowid],
            names: vec!["f1".to_string(), "f2".to_string()],
            explicit_cast: false,
            join_alias: None,
            version: None,
        })),
        TypeId::of(pgarbor_types::oids::RECORD),
    )
}
