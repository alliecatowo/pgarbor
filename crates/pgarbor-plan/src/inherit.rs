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
use crate::narrow;
use crate::partprune::{PartitionBounds, PruneMember, PruneTree};
use crate::logical::{LogicalPlan, LogicalScan, Policy, ScanReads, ScanSource};
use crate::plan::{ChangedMember, NodeKind, OutCol, PlanNode, ProjectNode, ResultNode, TableRef, UnscannedRelation};
use crate::planner::rowid_slot;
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
        if let ExprKind::Column(c) = &x.kind {
            if c.levels_up == 0 && c.rt_index == rt && c.attnum > 0 {
                let mapped = map.get((c.attnum - 1) as usize).copied().flatten();
                return match mapped {
                    Some(a) => {
                        let mut c2 = c.clone();
                        c2.attnum = a;
                        Ok(BoundExpr::new(ExprKind::Column(c2), x.ty))
                    }
                    None => Ok(BoundExpr::null(x.ty)),
                };
            }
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
                if let (true, ExprKind::Cast(inner)) = (is_row_conversion(outer), &outer.arg.kind) {
                    if matches!(&inner.arg.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == self.to && c.attnum == 0)
                        && inner.plan.to == outer.plan.from
                    {
                        outer.plan.from = inner.plan.from;
                        outer.arg = inner.arg.clone();
                    }
                }
                return Ok(x);
            }
            let ExprKind::Column(c) = &x.kind else { return Ok(x) };
            if c.levels_up != 0 || c.rt_index != self.from {
                return Ok(x);
            }
            let mut to = c.clone();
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
            if let ExprKind::Column(c) = &mut x.kind {
                if c.levels_up == 0 && c.rt_index == self.to {
                    c.rt_index = self.from;
                    if c.attnum > 0 {
                        match self.map.iter().position(|a| *a == Some(c.attnum)) {
                            Some(at) => c.attnum = at as i16 + 1,
                            None => known = false,
                        }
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
                if let ExprKind::Column(c) = &e.kind {
                    if c.levels_up == 0 && c.rt_index == rt {
                        if let Some((.., expr)) = generated.iter().find(|(attnum, ..)| *attnum == c.attnum) {
                            return Ok(expr.clone());
                        }
                    }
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
    let partition_order = partition_order_of(st, scan.rt_index, parent, &tree, &vars, &quals, goal, &equal)?;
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
        if let index::Pick::Index(_, dir) = &choice.pick {
            if order.is_empty() && (*dir == ScanDirection::Backward || !choice.narrows) {
                continue;
            }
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

/// The order in which the partitions `tree` follow each other, if their bounds do not interleave.
#[allow(clippy::too_many_arguments)]
fn partition_order_of(
    st: &mut PlannerState,
    rt: u32,
    parent: &TableRef,
    tree: &[Member],
    vars: &[BoundExpr],
    quals: &[BoundExpr],
    goal: &Goal,
    equal: &Rc<Equal>,
) -> Result<Option<PartitionOrder>> {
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

/// The run-time pruning of the `Append` over the members `tree` of a partitioned table, if there is something to do.
pub(crate) fn prune_tree_of(st: &mut PlannerState, rt: u32, parent: &TableRef, quals: &[BoundExpr], tree: &[Member]) -> Result<Option<Box<PruneTree>>> {
    let snap = st.ctx.env.snapshot().clone();
    let Some(rel) = snap.relation(parent.oid).filter(|r| snap.is_partitioned(r.oid)) else { return Ok(None) };
    let bounds = st.partition_bounds(rel)?;
    // PG `setrefs.c:1783-1788`: `initial_pruning_steps` and `exec_pruning_steps` use `num_exec = 1`.
    let mut prune_quals = quals.to_vec();
    let resolved_alts = resolve_alt_subplans_with_exec(st, None, 1.0, &mut prune_quals)?;
    let mut run = prune::run_time(st, rel, rt, &bounds, &prune_quals)?.unwrap_or_default();
    if run.scan.is_empty() && !resolved_alts.is_empty() {
        run.scan = correlated_alt_prune_steps(st, rel, rt, &bounds, &prune_quals, &resolved_alts);
    }
    let tree = prune_level(st, &snap, rel, run, tree, &mut 0)?;
    Ok((tree.any_steps(true) || tree.any_steps(false)).then(|| Box::new(tree)))
}

/// Build single-column range/list exec-pruning steps for correlated `EXISTS` subplans resolved
/// from `PlannerState::alt_subplans` (since `prune::Builder::usable` skips `!sp.args.is_empty()`).
fn correlated_alt_prune_steps(
    st: &PlannerState,
    rel: &Relation,
    rt: u32,
    bounds: &PartitionBounds,
    quals: &[BoundExpr],
    resolved_alt_ids: &[u32],
) -> Vec<crate::partprune::PruneStep> {
    if !st.ctx.options.enable_partition_pruning || bounds.has_custom_cmp() {
        return Vec::new();
    }
    let Some(key) = &rel.partition_key else { return Vec::new() };
    if key.columns.len() != 1 || (key.strategy != b'r' && key.strategy != b'l') {
        return Vec::new();
    }
    let attnum = key.columns[0];
    if attnum <= 0 {
        return Vec::new();
    }
    let env = st.ctx.env;
    let Some(item) = pgarbor_catalog::partition::key_items(env, rel).into_iter().next() else {
        return Vec::new();
    };
    let placed = pgarbor_catalog::partition::placement_collation(env, rel, item.collation);
    let family = pgarbor_catalog::index_am::opclass_family(env, item.opclass).unwrap_or(0);
    let ops = env.family_operators(family);
    let mut steps = Vec::new();
    for q in quals {
        let ExprKind::Op(op) = &q.kind else { continue };
        if !op.op.strict || op.args.len() != 2 {
            continue;
        }
        fn strip(mut e: &BoundExpr) -> &BoundExpr {
            loop {
                e = match &e.kind {
                    ExprKind::Cast(c) if c.plan.is_noop() => &c.arg,
                    ExprKind::Collate(c) => &c.arg,
                    _ => return e,
                };
            }
        }
        let is_key = |e: &BoundExpr| matches!(&strip(e).kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum == attnum);
        let (op_oid, rhs) = if is_key(&op.args[0]) && !is_key(&op.args[1]) {
            (op.op.op, &op.args[1])
        } else if is_key(&op.args[1]) && !is_key(&op.args[0]) {
            let comm = env.operator_info(op.op.op).map_or(0, |info| info.commutator);
            if comm == 0 {
                continue;
            }
            (comm, &op.args[0])
        } else {
            continue;
        };
        let Some(entry) = ops.iter().find(|o| o.operator == op_oid && o.purpose == b's') else {
            continue;
        };
        if placed != 0 && op.op.collation != 0 && op.op.collation != placed {
            continue;
        }
        let has_alt = rhs.any(&mut |x| {
            matches!(&x.kind, ExprKind::SubPlan(sp) if sp.test.is_none() && !sp.args.is_empty() && resolved_alt_ids.contains(&sp.plan_id))
        });
        let bad = rhs.any(&mut |x| match &x.kind {
            ExprKind::Column(c) => c.levels_up == 0 && c.rt_index == rt,
            ExprKind::InputRef(_) | ExprKind::SubLink(_) | ExprKind::Aggref(_) | ExprKind::WindowFunc(_) | ExprKind::Grouping(_) => true,
            _ => false,
        });
        if !has_alt || bad || rhs.is_volatile_around_sublinks() {
            continue;
        }
        steps.push(crate::partprune::PruneStep::Compare {
            strategy: Some(entry.strategy),
            values: vec![crate::partprune::PruneValue { expr: rhs.clone(), proc: 0 }],
            nulls: Vec::new(),
        });
    }
    steps
}

fn prune_level(
    st: &mut PlannerState,
    snap: &CatalogSnapshot,
    rel: &Relation,
    run: prune::RunTimeSteps,
    members: &[Member],
    next: &mut usize,
) -> Result<PruneTree> {
    let bounds = std::sync::Arc::new(PartitionBounds::clone(&*st.partition_bounds(rel)?));
    let mut out = Vec::with_capacity(members.len());
    for member in members {
        let below = snap.relation(member.table).filter(|r| snap.is_partitioned(r.oid));
        let node = match below {
            Some(child) => PruneMember::Below(Box::new(prune_level(st, snap, child, member.run.clone(), &member.parts, next)?)),
            // In the order of [`Member::leaves`].
            None => {
                *next += 1;
                PruneMember::Child(*next - 1)
            }
        };
        out.push((member.place, node));
    }
    Ok(PruneTree { bounds, start: run.start, scan: run.scan, members: out })
}

/// What the scan of a tree gives: the columns of `lp`, and the identity of each row if that is asked for.
pub(crate) fn layout(lp: &LogicalPlan, scan: &LogicalScan) -> (Vec<BoundExpr>, Vec<OutCol>) {
    let (mut vars, mut out) = (lp.vars.clone(), lp.out.clone());
    if scan.with_rowid {
        let (var, col) = rowid_slot(scan.rt_index);
        vars.push(var);
        out.push(col);
    }
    (vars, out)
}

/// What a table with members is in the query: its plan, its scan and its name.
pub(crate) type Whole = (LogicalPlan, LogicalScan, TableRef);

/// The members `tree` of the table `parent` with the conditions `extra` too, which are in the terms of that table and are
/// not known before the statement runs.
pub(crate) fn with_conditions(st: &mut PlannerState, tree: &[Member], extra: &[BoundExpr]) -> Result<Vec<Member>> {
    pgarbor_common::stack::check()?;
    let mut out = Vec::with_capacity(tree.len());
    for m in tree {
        let mut member = m.clone();
        let own = m.from_parent.all(extra)?;
        member.quals.extend(own.iter().cloned());
        if !m.parts.is_empty() {
            member.parts = with_conditions(st, &m.parts, &own)?;
            let snap = st.ctx.env.snapshot().clone();
            if let Some(rel) = snap.relation(m.table) {
                let bounds = st.partition_bounds(rel)?;
                member.run = prune::run_time(st, rel, m.rt, &bounds, &member.quals)?.unwrap_or_default();
            }
        }
        out.push(member);
    }
    Ok(out)
}

/// The scan of one member, projected to the columns of the table the query names.
fn plan_member(st: &mut PlannerState, whole: &Whole, member: &Member, wanted: Wanted) -> Result<PlanNode> {
    let node = member_node(st, whole, member, wanted)?;
    in_parent_layout(st, node, whole, &member.columns, member.table, &[])
}

/// The scan of one member of the table `whole`, with the member's own columns.
pub(crate) fn member_node(st: &mut PlannerState, whole: &Whole, member: &Member, wanted: Wanted) -> Result<PlanNode> {
    let (lp, scan, parent) = whole;
    let snap = st.ctx.env.snapshot().clone();
    let mrel = snap.relation(member.table).ok_or_else(|| PgError::internal(format!("could not open relation with OID {}", member.table)))?;
    let mut mscan = member_scan(st, scan, parent, member)?;
    resolve_alt_subplans(st, member, &mut mscan)?;
    let (width, shown) = shown_columns(lp, scan);
    let mut node = index::choose_scan(st, &mscan, &wanted)?;
    // Mirror PG 18.7 `setrefs.c:1385` / `676`: resolve `indexqual` with `num_exec = 1` while
    // leaving `bounds` (the executable counterpart of `recheckqual` / `indexqualorig`) resolved
    // with `rel_rows` (`NUM_EXEC_QUAL`).
    if let NodeKind::IndexScan(idx_scan) = &mut node.kind && !idx_scan.index_cond.is_empty() {
        resolve_alt_subplans_with_exec(st, Some(&member.columns), 1.0, &mut idx_scan.index_cond)?;
    }
    narrow::set_scan_width(st, &mut node, member.table, &mscan)?;
    let ty = |c: &pgarbor_catalog::model::Column| if c.dropped { TypeId::of(0) } else { c.type_id };
    node.vars = mrel.columns.iter().map(|c| BoundExpr::column(0, member.rt, c.attnum, ty(c))).collect();
    node.out = mrel.columns.iter().map(|c| OutCol { name: c.name.clone(), ty: ty(c) }).collect();
    index::mark_unread(&mut node, member.rt);
    if scan.with_rowid {
        let (rowid, rowid_col) = rowid_slot(member.rt);
        node.vars.push(rowid);
        node.out.push(rowid_col);
    }
    node.vars.extend(member.columns.all(&lp.vars[width..shown])?);
    node.out.extend_from_slice(&lp.out[width..shown]);
    Ok(node)
}

/// Re-evaluate deferred `EXISTS` vs hashed `ANY` alternatives (`PlannerState::alt_subplans`)
/// using this child partition's row count (PG `setrefs.c` `fix_alternative_subplan`, `subselect:1138`).
fn resolve_alt_subplans(st: &mut PlannerState, member: &Member, mscan: &mut LogicalScan) -> Result<()> {
    if st.alt_subplans.is_empty() || mscan.quals.is_empty() {
        return Ok(());
    }
    let has_alt = mscan.quals.iter().any(|q| {
        q.any(&mut |x| matches!(&x.kind, ExprKind::SubPlan(sp) if st.alt_subplans.contains_key(&sp.plan_id)))
    });
    if !has_alt {
        return Ok(());
    }
    let rel_rows = crate::relstats::RelEstimate::of(st, member.table)?
        .map_or(st.ctx.options.default_table_rows, |r| r.rows(&[]))
        .max(1.0);
    resolve_alt_subplans_with_exec(st, Some(&member.columns), rel_rows, &mut mscan.quals)?;
    Ok(())
}

/// Re-evaluate deferred `EXISTS` vs hashed `ANY` alternatives (`PlannerState::alt_subplans`) in
/// `exprs` for an estimated `num_exec` executions, returning the `plan_id`s of resolved `EXISTS`
/// subplans.
fn resolve_alt_subplans_with_exec(
    st: &mut PlannerState,
    translate: Option<&Translation>,
    num_exec: f64,
    exprs: &mut [BoundExpr],
) -> Result<Vec<u32>> {
    if st.alt_subplans.is_empty() || exprs.is_empty() {
        return Ok(Vec::new());
    }
    let has_alt = exprs.iter().any(|q| {
        q.any(&mut |x| matches!(&x.kind, ExprKind::SubPlan(sp) if st.alt_subplans.contains_key(&sp.plan_id)))
    });
    if !has_alt {
        return Ok(Vec::new());
    }
    let mut resolved = Vec::new();
    for q in exprs {
        let taken = std::mem::replace(q, BoundExpr::bool_const(false));
        *q = taken.transform(&mut |e| {
            let ExprKind::SubPlan(sp) = &e.kind else { return Ok(e) };
            let hash_id = sp.plan_id;
            let Some(alt) = st.alt_subplans.get(&hash_id) else { return Ok(e) };
            let exists_total = num_exec * alt.exists_per_probe;
            let hash_total = alt.hash_build + num_exec * alt.hash_per_probe;
            if hash_total < exists_total {
                return Ok(e);
            }
            let (exists_id, raw_args) = {
                let alt_mut = match st.alt_subplans.get_mut(&hash_id) {
                    Some(a) => a,
                    None => return Ok(e),
                };
                let id = match alt_mut.assigned_exists_id {
                    Some(id) => id,
                    None => {
                        let id = st.subplans.len() as u32;
                        let mut def = alt_mut.exists_def.clone();
                        def.id = id;
                        st.subplans.push(def);
                        alt_mut.assigned_exists_id = Some(id);
                        id
                    }
                };
                (id, alt_mut.exists_args.clone())
            };
            if !resolved.contains(&exists_id) {
                resolved.push(exists_id);
            }
            let args = match translate {
                Some(cols) => cols.all(&raw_args)?,
                None => raw_args,
            };
            let exists_ref = pgarbor_sql::ir::SubPlanRef {
                plan_id: exists_id,
                kind: pgarbor_sql::ir::SubLinkKind::Exists,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args,
                use_hash: false,
                unknown_eq_false: false,
            };
            Ok(BoundExpr { collation: e.collation, ..BoundExpr::new(ExprKind::SubPlan(Box::new(exists_ref)), e.ty) })
        })?;
    }
    Ok(resolved)
}

/// How many of the columns of `lp`, the scan `scan`, are those of the table, and how many are there with system columns.
fn shown_columns(lp: &LogicalPlan, scan: &LogicalScan) -> (usize, usize) {
    let shown = lp.vars.len() - usize::from(shows_identity(lp));
    (shown.saturating_sub(scan.system.len()), shown)
}

fn shows_identity(lp: &LogicalPlan) -> bool {
    lp.vars.last().is_some_and(|e| matches!(&e.kind, ExprKind::Column(c) if c.attnum == -6))
}

/// `node`, rows of `table` with their own columns, which `columns` leads to, with the columns of the table `whole` above it
/// and then the columns `more`.
pub(crate) fn in_parent_layout(st: &mut PlannerState, node: PlanNode, whole: &Whole, columns: &Translation, table: Oid, more: &[(BoundExpr, OutCol)]) -> Result<PlanNode> {
    let (lp, scan, parent) = whole;
    let (width, shown) = shown_columns(lp, scan);
    let mut exprs: Vec<BoundExpr> = Vec::with_capacity(lp.vars.len() + 1);
    for (i, v) in lp.vars[..width].iter().enumerate() {
        match &v.kind {
            ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == scan.rt_index && c.attnum > 0 => exprs.push(columns.apply(v.clone())?),
            _ => exprs.push(BoundExpr::null(lp.out.get(i).map(|o| o.ty).unwrap_or(v.ty))),
        }
    }
    index::name_unread(&mut exprs, &node.vars);
    exprs.extend(columns.all(&lp.vars[width..shown])?);
    if shows_identity(lp) {
        exprs.push(BoundExpr::constant(Datum::Oid(table), TypeId::OID));
    }
    if scan.with_rowid {
        let (rowid, _) = rowid_slot(columns.entry());
        exprs.push(if table == parent.oid { rowid } else { member_rowid(table, rowid) });
    }
    let (mut vars, mut out) = layout(lp, scan);
    for (var, col) in more {
        exprs.push(var.clone());
        vars.push(var.clone());
        out.push(col.clone());
    }
    let est = node.est;
    let mut projected = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs))), out);
    projected.vars = vars;
    projected.est = est;
    Ok(projected)
}

/// A node without rows in place of one with these columns.
pub(crate) fn no_rows(st: &PlannerState, vars: Vec<BoundExpr>, out: Vec<OutCol>) -> PlanNode {
    let exprs: Vec<BoundExpr> = out.iter().map(|c| BoundExpr::null(c.ty)).collect();
    let mut node = st.new_node(NodeKind::Result(ResultNode { exprs, one_time_filter: Some(BoundExpr::bool_const(false)), unscanned: Vec::new() }), out);
    node.vars = vars;
    node.est.rows = 0.0;
    node
}

/// The tables that a statement with the range entry `target` as its target changes, with their range entries, as `input`
/// reads them.
pub(crate) fn changed_members(st: &PlannerState, input: &PlanNode, target: u32, out: &mut Vec<ChangedMember>) {
    members_at(st, input, (input.level, target), out);
}

/// Range entries are numbered for each query level: a sub-query's entry can have the number of the target.
fn members_at(st: &PlannerState, input: &PlanNode, (level, target): (u32, u32), out: &mut Vec<ChangedMember>) {
    if let Some((table, rt)) = crate::explain_names::scanned_table(input) {
        let below = |mut rt: u32| loop {
            match st.append_rels.get(&(input.level, rt)) {
                Some(rel) if rel.parent == target => break true,
                Some(rel) => rt = rel.parent,
                None => break false,
            }
        };
        if input.level == level && below(rt) && !out.iter().any(|m| m.rt == rt) {
            out.push(ChangedMember { rt, table: table.clone() });
        }
    }
    input.children().into_iter().for_each(|child| members_at(st, child, (level, target), out));
}

/// What a query that reads `reads` of the parent reads of a member.
fn member_reads(reads: &ScanReads, columns: &Translation) -> Result<ScanReads> {
    let of_member = |attnums: &[i16]| -> Vec<i16> {
        let mut out: Vec<i16> = attnums
            .iter()
            .filter_map(|&a| match usize::try_from(a - 1) {
                Ok(i) => columns.map.get(i).copied().flatten(),
                Err(_) => Some(a),
            })
            .collect();
        out.sort_unstable();
        out
    };
    Ok(ScanReads {
        columns: of_member(&reads.columns),
        only_tested: of_member(&reads.only_tested),
        above: of_member(&reads.above),
        tested_by: columns.all(&reads.tested_by)?,
    })
}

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
