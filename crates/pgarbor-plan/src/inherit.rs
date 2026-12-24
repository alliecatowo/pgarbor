//! Inheritance / partition expansion of table scans (amendment pgarbor-plan-05). PG references:
//! `optimizer/util/inherit.c` (`expand_inherited_rtentry`, `make_inh_translation_list`),
//! `optimizer/path/allpaths.c` (`set_append_rel_pathlist`), `prep/prepunion.c`.
//!
//! A range entry for a table that has inheritance children (or partitions) and was not written
//! `ONLY` scans the whole inheritance tree (`build::build_range_scan` records it in
//! `PlannerState::inherit_scans`). [`plan_inherited_scan`] plans one scan per member that has
//! storage (the parent itself first, then descendants breadth-first; partitioned tables have no
//! rows) and an `Append` over them. Each member scan is projected to the PARENT's row layout:
//! parent columns are matched by name (dropped parent columns are NULL), `tableoid` becomes the
//! member's OID, and the rowid slot (UPDATE/DELETE targets) carries
//! `ROW(member oid, rowid)` for members other than the parent itself (`pgarbor_exec::dml_inherit`
//! decodes it). The scan's pushed-down quals are translated to each member's attnums.
use pgarbor_catalog::model::Relation;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind, RowExpr};
use pgarbor_types::{Datum, TypeId};

use crate::context::PlannerState;
use crate::cost;
use crate::index;
use crate::narrow;
use crate::logical::{LogicalPlan, LogicalScan, Policy, ScanReads, ScanSource};
use crate::plan::{AppendNode, NodeKind, OutCol, PlanNode, ProjectNode, ResultNode, TableRef, UnscannedRelation};
use crate::prune;
use crate::planner::rowid_slot;
use crate::wanted::Wanted;

/// Parent attnum -> member attnum (by column name), `None` for dropped parent columns.
pub fn attribute_map(parent: &Relation, member: &Relation) -> Vec<Option<i16>> {
    parent
        .columns
        .iter()
        .map(|c| if c.dropped { None } else { member.column_by_name(&c.name).map(|m| m.attnum) })
        .collect()
}

/// PG `expand_single_inheritance_child`: a member's columns are called what the query calls the parent's, wherever they
/// stand in the member.
fn name_member(st: &mut PlannerState<'_>, rt: u32, member: Oid, mrel: &Relation, map: &[Option<i16>]) {
    let level = st.current_level();
    let entry = (rt as usize).checked_sub(1).and_then(|i| st.range_names.get(level as usize)?.get(i));
    let Some((_, parents)) = entry else { return };
    let mut names: Vec<String> = mrel.columns.iter().map(|c| c.name.clone()).collect();
    for (attnum, name) in map.iter().zip(parents) {
        if let Some(own) = attnum.and_then(|a| names.get_mut(usize::try_from(a - 1).ok()?)) {
            own.clone_from(name);
        }
    }
    if names != *parents {
        st.member_names.insert((level, member), names);
    }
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

/// Plan the scan of an inheritance tree (module docs).
pub fn plan_inherited_scan(st: &mut PlannerState, lp: &LogicalPlan, scan: &LogicalScan, parent: &TableRef) -> Result<PlanNode> {
    let env = st.ctx.env;
    let snap = env.snapshot().clone();
    let prel = snap
        .relation(parent.oid)
        .ok_or_else(|| PgError::internal(format!("could not open relation with OID {}", parent.oid)))?
        .clone();
    let rt = scan.rt_index;
    let identity = lp.vars.last().is_some_and(|e| matches!(&e.kind, ExprKind::Column(c) if c.attnum == -6));
    let shown = lp.vars.len() - usize::from(identity);
    let width = shown.saturating_sub(scan.system.len());
    let (policies, quals) = crate::planner::scan_conditions(st, scan)?;
    let mut out_vars: Vec<BoundExpr> = lp.vars.clone();
    let mut out_cols: Vec<OutCol> = lp.out.clone();
    if scan.with_rowid {
        let (var, col) = rowid_slot(rt);
        out_vars.push(var);
        out_cols.push(col);
    }
    let mut children: Vec<PlanNode> = Vec::new();
    let never = quals.iter().any(BoundExpr::is_false_const);
    let excluded = prune::excluded(st, &prel, rt, &quals)?;
    for member in members(&snap, parent.oid) {
        let Some(mrel) = snap.relation(member) else { continue };
        if never || excluded.contains(&member) {
            // A new partition or another bound can bring it back.
            st.note_relation(member)?;
            continue;
        }
        if !mrel.kind.has_storage() && mrel.kind != pgarbor_catalog::model::RelKind::ForeignTable {
            continue;
        }
        st.note_relation(member)?;
        let map = attribute_map(&prel, mrel);
        if st.ctx.options.for_explain {
            name_member(st, rt, member, mrel, &map);
        }
        let schema = snap.namespace(mrel.namespace).map(|n| n.name.clone()).unwrap_or_default();
        let col_types: Vec<TypeId> = mrel.columns.iter().map(|c| if c.dropped { TypeId::of(0) } else { c.type_id }).collect();
        let mref = TableRef {
            check_as: parent.check_as,
            select_cols: parent.select_cols.clone(),
            select_acl: parent.select_acl,
            oid: member,
            schema,
            name: mrel.name.clone(),
            alias: parent.alias.clone(),
            ncols: mrel.columns.len() as u32,
            col_types: col_types.clone(),
        };
        let mut mquals = Vec::with_capacity(quals.len());
        for q in &quals {
            mquals.push(map_columns(q.clone(), rt, &map)?);
        }
        let mut mscan = LogicalScan {
            rt_index: rt,
            source: match &scan.source {
                ScanSource::Sample { sample, .. } => ScanSource::Sample { table: mref, sample: sample.clone() },
                _ => ScanSource::Table { table: mref, is_virtual: false },
            },
            quals: mquals,
            with_rowid: scan.with_rowid,
            system: scan.system.clone(),
            policies: policies
                .iter()
                .map(|p| Ok(Policy { level: p.level, qual: map_columns(p.qual.clone(), rt, &map)? }))
                .collect::<Result<_>>()?,
            reads: match &scan.reads {
                Some(reads) => Some(member_reads(reads, rt, &map)?),
                None => None,
            },
        };
        let mut mquals = std::mem::take(&mut mscan.quals);
        crate::planner::drop_null_tests(st, &mscan, &mut mquals);
        mscan.quals = mquals;
        if mscan.quals.iter().any(BoundExpr::is_false_const) {
            continue;
        }
        let mut node = index::choose_scan(st, &mscan, &Wanted::default())?;
        narrow::set_scan_width(st, &mut node, member, &mscan)?;
        node.vars = mrel
            .columns
            .iter()
            .map(|c| BoundExpr::column(0, rt, c.attnum, if c.dropped { TypeId::of(0) } else { c.type_id }))
            .collect();
        node.out = mrel
            .columns
            .iter()
            .map(|c| OutCol { name: c.name.clone(), ty: if c.dropped { TypeId::of(0) } else { c.type_id } })
            .collect();
        index::mark_unread(&mut node, rt);
        if scan.with_rowid {
            let (var, col) = rowid_slot(rt);
            node.vars.push(var);
            node.out.push(col);
        }
        node.vars.extend_from_slice(&lp.vars[width..shown]);
        node.out.extend_from_slice(&lp.out[width..shown]);
        let mut exprs: Vec<BoundExpr> = Vec::with_capacity(out_vars.len());
        for (i, v) in lp.vars[..width].iter().enumerate() {
            match &v.kind {
                ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == rt && c.attnum > 0 => {
                    exprs.push(map_columns(v.clone(), rt, &map)?);
                }
                _ => {
                    let ty = lp.out.get(i).map(|o| o.ty).unwrap_or(v.ty);
                    exprs.push(BoundExpr::null(ty));
                }
            }
        }
        index::name_unread(&mut exprs, &node.vars);
        exprs.extend_from_slice(&lp.vars[width..shown]);
        if identity {
            exprs.push(BoundExpr::constant(Datum::Oid(member), TypeId::OID));
        }
        if scan.with_rowid {
            let (rowid, _) = rowid_slot(rt);
            if member == parent.oid {
                exprs.push(rowid);
            } else {
                exprs.push(member_rowid(member, rowid));
            }
        }
        let est = node.est;
        let mut projected = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs))), out_cols.clone());
        projected.vars = out_vars.clone();
        projected.est = est;
        children.push(projected);
    }
    match children.len() {
        0 => {
            crate::unscanned::require_scan(st, parent);
            let exprs: Vec<BoundExpr> = out_cols.iter().map(|c| BoundExpr::null(c.ty)).collect();
            let mut node = st.new_node(
                NodeKind::Result(ResultNode {
                    exprs,
                    one_time_filter: Some(BoundExpr::constant(Datum::Bool(false), TypeId::BOOL)),
                    // A partitioned table without partitions has no scan, but is still read.
                    unscanned: vec![UnscannedRelation {
                        table: parent.clone(),
                        is_virtual: false,
                    }],
                }),
                out_cols,
            );
            node.vars = out_vars;
            Ok(node)
        }
        1 => Ok(children.pop().unwrap_or_else(|| PlanNode::new(NodeKind::Append(AppendNode { children: Vec::new() }), Vec::new()))),
        _ => {
            for (i, child) in children.iter_mut().enumerate() {
                if let Some(table) = scanned_table(child) {
                    table.alias = format!("{}_{}", parent.alias, i + 1);
                }
            }
            let ests: Vec<_> = children.iter().map(|c| c.est).collect();
            let rows: f64 = ests.iter().map(|e| e.rows).sum();
            let width_b = ests.iter().map(|e| e.width).max().unwrap_or_default();
            let est = cost::cost_node("append", rows, width_b, &ests)?;
            let mut node = st.new_node(NodeKind::Append(AppendNode { children }), out_cols);
            node.vars = out_vars;
            node.est = est;
            Ok(node)
        }
    }
}

/// The tables of the tree of `table`, in the order PostgreSQL reads them: partitions by their bounds, each with all that
/// is below it.
fn members(snap: &CatalogSnapshot, table: Oid) -> Vec<Oid> {
    if !snap.is_partitioned(table) {
        return snap.inheritance_tree(table);
    }
    snap.ordered_children(table).into_iter().flat_map(|child| members(snap, child)).collect()
}

/// If `input` reads only one member of the tree of `target`, which a statement changes, name it as one of several:
/// the name of the target is that of the whole tree there.
pub(crate) fn name_only_member(input: &mut PlanNode, target: &TableRef) {
    if let Some(table) = scanned_table(input) {
        if table.oid != target.oid && table.alias == target.alias {
            table.alias = format!("{}_1", target.alias);
        }
        return;
    }
    input.children_mut().into_iter().for_each(|child| name_only_member(child, target));
}

/// The members of the tree of `target` that `input` reads, in their order.
pub(crate) fn changed_members<'a>(input: &'a PlanNode, target: &TableRef, out: &mut Vec<&'a TableRef>) {
    let table = match &input.kind {
        NodeKind::SeqScan(n) => Some(&n.table),
        NodeKind::IndexScan(n) => Some(&n.table),
        NodeKind::BitmapHeapScan(n) => Some(&n.table),
        _ => None,
    };
    let numbered = |alias: &str| alias.strip_prefix(target.alias.as_str()).and_then(|a| a.strip_prefix('_')).is_some_and(|n| n.parse::<u32>().is_ok());
    if let Some(table) = table.filter(|t| numbered(&t.alias)) {
        out.push(table);
    }
    input.children().into_iter().for_each(|child| changed_members(child, target, out));
}

/// The table a member of an inheritance tree is read from.
pub(crate) fn scanned_table(node: &mut PlanNode) -> Option<&mut TableRef> {
    match &mut node.kind {
        NodeKind::Project(n) => scanned_table(&mut n.input),
        NodeKind::Filter(n) => scanned_table(&mut n.input),
        NodeKind::SeqScan(n) => Some(&mut n.table),
        NodeKind::IndexScan(n) => Some(&mut n.table),
        NodeKind::BitmapHeapScan(n) => Some(&mut n.table),
        _ => None,
    }
}

/// What a query that reads `reads` of the parent reads of a member.
fn member_reads(reads: &ScanReads, rt: u32, map: &[Option<i16>]) -> Result<ScanReads> {
    let of_member = |columns: &[i16]| -> Vec<i16> {
        let mut out: Vec<i16> = columns
            .iter()
            .filter_map(|&a| match usize::try_from(a - 1) {
                Ok(i) => map.get(i).copied().flatten(),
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
        tested_by: reads.tested_by.iter().map(|q| map_columns(q.clone(), rt, map)).collect::<Result<_>>()?,
    })
}

/// `ROW(member oid, rowid)`: the identity of a row of an inheritance member.
pub fn member_rowid(member: Oid, rowid: BoundExpr) -> BoundExpr {
    BoundExpr::new(
        ExprKind::Row(Box::new(RowExpr {
            args: vec![BoundExpr::constant(Datum::Oid(member), TypeId::OID), rowid],
            names: vec!["f1".to_string(), "f2".to_string()],
            explicit_cast: false,
        })),
        TypeId::of(pgarbor_types::oids::RECORD),
    )
}
