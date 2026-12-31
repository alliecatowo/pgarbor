use super::*;
use pgarbor_plan::plan::{HashJoinNode, OutCol, ProjectNode, SeqScan, TableRef};

fn scan_node(name: &str, oid: Oid, with_rowid: bool) -> PlanNode {
    let mut out = vec![OutCol { name: "a".to_string(), ty: TypeId::INT4 }];
    if with_rowid {
        out.push(OutCol { name: "ctid".to_string(), ty: TypeId::TID });
    }
    PlanNode {
        kind: NodeKind::SeqScan(SeqScan {
            table: TableRef {
                check_as: None,
                select_cols: Vec::new(),
                select_acl: None,
                oid,
                schema: "public".to_string(),
                name: name.to_string(),
                alias: name.to_string(),
                ncols: 1,
                col_types: vec![TypeId::INT4],
            },
            filter: None,
            with_rowid,
            system: Vec::new(),
            needed: vec![true],
            sample: None,
            tid: None,
        }),
        out,
        est: Default::default(),
        vars: Vec::new(),
        ordering: Vec::new(),
        props: Vec::new(), hints: Default::default(),
        level: 0,
    }
}

#[test]
fn hash_join_inner_unique_uses_lookup_for_lost_inner_side() {
    let outer = scan_node("t", 16400, true);
    let inner = scan_node("s", 16401, false);
    let eq = pgarbor_sql::ir::OpRef {
        op: 96,
        proc: 65,
        name: "=".to_string(),
        volatility: pgarbor_types::catalog_data::Volatility::Immutable,
        strict: true,
        collation: 0,
    };
    let mk_join = |inner_unique: bool| PlanNode {
        kind: NodeKind::HashJoin(Box::new(HashJoinNode {
            join_type: JoinType::Inner,
            inner_unique,
            outer: outer.clone(),
            inner: inner.clone(),
            outer_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)],
            inner_keys: vec![BoundExpr::input_ref(0, TypeId::INT4)],
            eq_ops: vec![eq.clone()],
            qual: None,
            parallel: false,
        })),
        out: vec![
            OutCol { name: "a".to_string(), ty: TypeId::INT4 },
            OutCol { name: "ctid".to_string(), ty: TypeId::TID },
            OutCol { name: "a".to_string(), ty: TypeId::INT4 },
        ],
        est: Default::default(),
        vars: Vec::new(),
        ordering: Vec::new(),
        props: Vec::new(), hints: Default::default(),
        level: 0,
    };
    let wrap = |input: PlanNode| PlanNode {
        kind: NodeKind::Project(Box::new(ProjectNode::new(
            input,
            vec![BoundExpr::input_ref(0, TypeId::INT4), BoundExpr::input_ref(1, TypeId::TID)],
        ))),
        out: vec![
            OutCol { name: "a".to_string(), ty: TypeId::INT4 },
            OutCol { name: "ctid".to_string(), ty: TypeId::TID },
        ],
        est: Default::default(),
        vars: Vec::new(),
        ordering: Vec::new(),
        props: Vec::new(), hints: Default::default(),
        level: 0,
    };

    let unique_recheck = Recheck::of_join(&wrap(mk_join(true)), 1);
    assert!(matches!(
        unique_recheck,
        Some(Recheck::Project { ref input, .. })
            if matches!(input.as_ref(), Recheck::Join(j) if j.lookup.as_ref().is_some_and(|l| !l.outer))
    ));

    // Without `inner_unique`, a lost non-distinct inner side cannot be looked up safely.
    assert!(Recheck::of_join(&wrap(mk_join(false)), 1).is_none());
}

#[test]
fn project_dropping_tested_qual_column_returns_unknown() {
    let mut scan = scan_node("t", 16400, true);
    if let NodeKind::SeqScan(ref mut s) = scan.kind {
        s.filter = Some(BoundExpr::input_ref(0, TypeId::INT4));
    }
    let project = PlanNode {
        kind: NodeKind::Project(Box::new(ProjectNode::new(
            scan,
            vec![BoundExpr::input_ref(1, TypeId::TID)],
        ))),
        out: vec![OutCol { name: "ctid".to_string(), ty: TypeId::TID }],
        est: Default::default(),
        vars: Vec::new(),
        ordering: Vec::new(),
        props: Vec::new(), hints: Default::default(),
        level: 0,
    };
    assert!(matches!(Recheck::of(&project), Recheck::Unknown));

    // An outer Project must preserve Recheck::Unknown rather than downgrading it to Kept.
    let outer = PlanNode {
        kind: NodeKind::Project(Box::new(ProjectNode::new(
            project,
            vec![BoundExpr::input_ref(0, TypeId::TID)],
        ))),
        out: vec![OutCol { name: "ctid".to_string(), ty: TypeId::TID }],
        est: Default::default(),
        vars: Vec::new(),
        ordering: Vec::new(),
        props: Vec::new(), hints: Default::default(),
        level: 0,
    };
    assert!(matches!(Recheck::of(&outer), Recheck::Unknown));
}
