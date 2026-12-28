//! Ported from PostgreSQL's `src/backend/optimizer/plan/analyzejoins.c` under the PostgreSQL License (THIRD_PARTY_NOTICES.md),
//! as far as it is done with the lists of joins; [`crate::self_join`] and the pull-up do the rest before.
use pgarbor_common::Result;

use super::initsplan::Kind;
use super::pathnodes::PlannerInfo;
use crate::context::PlannerState;

impl PlannerInfo {
    /// PG `reduce_unique_semijoins`: a semijoin whose right side is one relation with at most one row for each row of the
    /// left side is an inner join.
    pub(crate) fn reduce_unique_semijoins(&mut self, st: &PlannerState) -> Result<()> {
        let mut at = 0;
        while let Some(special) = self.p.specials.get(at) {
            let (kind, x, y) = (special.kind, special.min_left, special.min_right);
            let Some(id) = y.single().filter(|_| kind == Kind::Semi) else {
                at += 1;
                continue;
            };
            let Some(entry) = self.p.entry(id) else {
                at += 1;
                continue;
            };
            // PG `analyzejoins.c:509, 609` (`rel_supports_distinctness`): skip semijoin reduction
            // before calling `join_equalities` when the RHS relation cannot possibly prove uniqueness
            // (e.g. `VALUES`), so derived EC clauses aren't cached with the wrong operand order
            // (`subselect:3149`).
            if !self.rel_supports_distinctness(st, id, entry) {
                at += 1;
                continue;
            }
            // Keep the semijoin if the inner relation itself requires a rowid for recheck/locking.
            // Outer targets with `with_rowid = true` reduce safely because `recheck::Join::look_up_lost`
            // can look up a lost unique inner partner using the pre-write snapshot.
            if entry.scan().is_some_and(|s| s.with_rowid) {
                at += 1;
                continue;
            }
            let both = x.or(y);
            let mut clauses = self.p.entry(id).map(|e| e.joins.clone()).unwrap_or_default();
            clauses.retain(|c| self.p.clauses[*c].required.within(both));
            clauses.extend(self.p.join_equalities(st, both, x, y, false));
            let mut keys = Vec::new();
            for c in clauses.iter().map(|c| &self.p.clauses[*c]) {
                if !c.joins || c.families.is_empty() {
                    continue;
                }
                let (Some(outer_is_left), Some((a, b))) = (c.sides(x, y), c.operands()) else { continue };
                keys.push((self.p.plain(&c.compared(if outer_is_left { b } else { a }))?, c.families.to_vec()));
            }
            match self.p.entry(id) {
                Some(entry) if !keys.is_empty() && crate::join::is_unique_by(st, &entry.plan, &keys) => {
                    self.p.specials.remove(at);
                }
                _ => at += 1,
            }
        }
        Ok(())
    }

    /// PG `analyzejoins.c:609` (`rel_supports_distinctness`): quick check before calling
    /// `join_equalities` so we don't derive EC join clauses for relations that cannot prove uniqueness.
    fn rel_supports_distinctness(&self, st: &PlannerState, id: u32, entry: &super::initsplan::Entry) -> bool {
        let Some(scan) = entry.scan() else { return false };
        match &scan.source {
            crate::logical::ScanSource::Table { table, is_virtual: false } => {
                let partitioned = st
                    .ctx
                    .env
                    .snapshot()
                    .relation(table.oid)
                    .is_some_and(|r| r.kind == pgarbor_catalog::model::RelKind::PartitionedTable);
                if st.is_inherit_scan(entry.plan.level, id) && !partitioned {
                    return false;
                }
                st.ctx.env.snapshot().indexes_of(table.oid).iter().any(|i| {
                    i.unique && i.valid && i.immediate && i.predicate.is_none() && !i.key_columns().is_empty()
                })
            }
            crate::logical::ScanSource::Subquery(_) => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::logical::{LogicalJoin, LogicalNode, LogicalPlan, LogicalScan, ScanSource};
    use crate::plan::{JoinType, OutCol, TableRef};
    use pgarbor_catalog::testing;
    use pgarbor_common::Oid;
    use pgarbor_sql::ir::{BoundExpr, ExprKind, OpExpr, OpRef};
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::TypeId;

    const INT4: Oid = 23;
    const INT4_EQ: Oid = 96;

    fn table_scan(rt: u32, oid: Oid, name: &str, with_rowid: bool) -> LogicalPlan {
        let table = TableRef {
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
            oid,
            schema: "public".to_string(),
            name: name.to_string(),
            alias: name.to_string(),
            ncols: 1,
            col_types: vec![TypeId::INT4],
        };
        LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: rt,
                source: ScanSource::Table { table, is_virtual: false },
                quals: Vec::new(),
                with_rowid,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: vec![BoundExpr::column(0, rt, 1, TypeId::INT4)],
            out: vec![OutCol { name: "a".to_string(), ty: TypeId::INT4 }],
            rels: vec![rt],
            level: 0,
        }
    }

    fn eq_expr(left_rt: u32, right_rt: u32) -> BoundExpr {
        let op = OpRef {
            op: INT4_EQ,
            proc: 0,
            name: "=".to_string(),
            volatility: Volatility::Immutable,
            strict: true,
            collation: 0,
        };
        BoundExpr {
            kind: ExprKind::Op(Box::new(OpExpr {
                op,
                args: vec![
                    BoundExpr::column(0, left_rt, 1, TypeId::INT4),
                    BoundExpr::column(0, right_rt, 1, TypeId::INT4),
                ],
            })),
            ty: TypeId::BOOL,
            collation: 0,
        }
    }

    fn build_info(st: &mut PlannerState, outer_rowid: bool, inner_rowid: bool, oids: [Oid; 2]) -> Result<PlannerInfo> {
        let left = table_scan(1, oids[0], "base_tbl", outer_rowid);
        let right = table_scan(2, oids[1], "ref_tbl", inner_rowid);
        let mut vars = left.vars.clone();
        vars.extend(right.vars.iter().cloned());
        let mut out = left.out.clone();
        out.extend(right.out.iter().cloned());
        let lp = LogicalPlan {
            node: LogicalNode::Join(Box::new(LogicalJoin {
                join_type: JoinType::Semi,
                left,
                right,
                quals: vec![eq_expr(1, 2)],
                lateral: false,
                above: None,
                from_list: None,
            })),
            vars,
            out,
            rels: vec![1, 2],
            level: 0,
        };
        let (mut p, tree, _visible) = crate::optimizer::prepjointree::problem(st, &lp)?
            .ok_or_else(|| pgarbor_common::PgError::internal("expected optimizer problem"))?;
        p.deconstruct(st, tree)?;
        p.base_equalities(st)?;
        Ok(PlannerInfo::new(p, std::rc::Rc::new(lp), &crate::paths::Goal::default()))
    }

    #[test]
    fn outer_with_rowid_still_reduces_unique_semijoin() -> Result<()> {
        use pgarbor_catalog::ddl::spec::{ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec};
        use pgarbor_catalog::model::{Persistence, RelKind};

        let (mut kv, env) = testing::bootstrapped()?;
        let pk_table = |name: &str| CreateTableSpec {
            namespace: 2200,
            name: name.to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::of(INT4))],
            constraints: vec![ConstraintSpec {
                name: None,
                kind: ConstraintSpecKind::PrimaryKey { columns: vec!["a".to_string()], include: Vec::new() },
                deferrable: false,
                initially_deferred: false,
                period: false,
                not_valid: false,
                enforced: true,
                index_options: Vec::new(),
                index_tablespace: None,
                child_checks: Vec::new(),
                position: None,
                check_system_vars: false,
            }],
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&pk_table("base_tbl")).map(|_| ()))?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&pk_table("ref_tbl")).map(|_| ()))?;
        let base_oid = env.snapshot().user_relations().find(|r| r.name == "base_tbl").map(|r| r.oid)
            .ok_or_else(|| pgarbor_common::PgError::internal("missing base_tbl"))?;
        let ref_oid = env.snapshot().user_relations().find(|r| r.name == "ref_tbl").map(|r| r.oid)
            .ok_or_else(|| pgarbor_common::PgError::internal("missing ref_tbl"))?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);

        // Outer target scan has `with_rowid = true`: unique inner semi-join reduces safely to an inner join.
        let mut info = build_info(&mut st, true, false, [base_oid, ref_oid])?;
        assert_eq!(info.p.specials.len(), 1);
        info.reduce_unique_semijoins(&st)?;
        assert!(info.p.specials.is_empty(), "expected outer with_rowid semijoin to reduce to inner join");

        // Inner scan with `with_rowid = true` stays a semi-join.
        let mut info_inner = build_info(&mut st, false, true, [base_oid, ref_oid])?;
        assert_eq!(info_inner.p.specials.len(), 1);
        info_inner.reduce_unique_semijoins(&st)?;
        assert_eq!(info_inner.p.specials.len(), 1, "expected inner with_rowid semijoin not to reduce");
        Ok(())
    }
}
