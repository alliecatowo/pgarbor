use super::attach_mod::{source_reads_same_target, try_flatten_update_source};
use super::source_mod::{output, push_policies_into_view, query_of, with_policies, Source};
use super::OLD_MARK;
use crate::ir::{
    AccessNeeded, BoundExpr, BoundSelect, ExprKind, FromItem, OutputColumn, QueryBody, RangeColumn, RangeEntry,
    RangeKind, TargetEntry, TargetTable,
};
use pgarbor_catalog::model::{RelKind, Relation};
use pgarbor_catalog::model::relation::ViewDef;
use pgarbor_catalog::model::{Persistence, ReplicaIdentity, StoredExpr};
use pgarbor_types::TypeId;

fn view_rel(options: Vec<String>) -> Relation {
    Relation {
        oid: 20001,
        namespace: 2200,
        name: "v1".to_string(),
        kind: RelKind::View,
        owner: 10,
        persistence: Persistence::Permanent,
        on_commit: Default::default(),
        columns: Vec::new(),
        filenode: 0,
        rowtype: 20002,
        array_type: 0,
        array_type_name: None,
        options,
        acl: None,
        replica_identity: ReplicaIdentity::Nothing,
        row_security: false,
        force_row_security: false,
        view: Some(ViewDef {
            query: StoredExpr::new("SELECT 1"),
            check_option: None,
            populated: true,
        }),
        partition_key: None,
        partition_of: None,
        detach_pending: false,
        inherits: Vec::new(),
        of_type: None,
        access_method: 0,
        policies: Vec::new(),
        rules: Vec::new(),
        foreign: None,
        toast: None,
        had_subclass: false,
        had_index: false,
        tablespace: 0,
        system_acls: Vec::new(),
        had_trigger: false,
    }
}

#[test]
fn with_policies_keeps_outer_barrier_only_for_barrier_view() {
    let policy = BoundExpr::bool_const(true);
    let plain = view_rel(Vec::new());
    assert!(with_policies(&plain, std::slice::from_ref(&policy), &None).is_none());

    let barrier = view_rel(vec!["security_barrier=true".to_string()]);
    assert_eq!(with_policies(&barrier, std::slice::from_ref(&policy), &None), Some(policy));
}

#[test]
fn push_policies_into_view_pushes_bare_exists_sublink() {
    let mut sel = BoundSelect::empty();
    sel.target_list.push(TargetEntry {
        expr: BoundExpr::column(0, 1, 1, TypeId::INT4),
        name: "a".to_string(),
        junk: false,
        origin: None,
    });
    let mut query = query_of(
        QueryBody::Select(Box::new(sel)),
        vec![OutputColumn { name: "a".to_string(), ty: TypeId::INT4, origin: None }],
    );
    let sub_sel = BoundSelect {
        target_list: vec![TargetEntry {
            expr: BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4),
            name: "?column?".to_string(),
            junk: false,
            origin: None,
        }],
        ..BoundSelect::empty()
    };
    let exists = BoundExpr::new(
        ExprKind::SubLink(Box::new(crate::ir::SubLink {
            kind: crate::ir::SubLinkKind::Exists,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            subquery: std::sync::Arc::new(query_of(
                QueryBody::Select(Box::new(sub_sel)),
                vec![OutputColumn { name: "?column?".to_string(), ty: TypeId::INT4, origin: None }],
            )),
        })),
        TypeId::BOOL,
    );
    let remaining = push_policies_into_view(&mut query, 1, std::slice::from_ref(&exists)).unwrap();
    assert!(remaining.is_empty());
    let QueryBody::Select(sel) = &query.body else { panic!("expected select") };
    assert!(sel.has_sublinks);
    assert_eq!(sel.where_, Some(exists));
}

#[test]
fn try_flatten_update_source_places_old_before_target() {
    let mut rel_entry = RangeEntry {
        kind: RangeKind::Relation {
            oid: 42,
            schema: "public".to_string(),
            name: "base_tbl".to_string(),
            rel_kind: RelKind::Table,
            pseudo: None,
            sample: None,
            only: false,
        },
        alias: "base_tbl".to_string(),
        columns: vec![RangeColumn {
            name: "id".to_string(),
            ty: TypeId::INT4,
            dropped: false,
            mark: Default::default(),
        }],
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    let mut src_sel = BoundSelect::empty();
    src_sel.range_table = vec![rel_entry.clone()];
    src_sel.from = vec![FromItem::Range(1)];
    src_sel.target_list = vec![
        output(BoundExpr::column(0, 1, 1, TypeId::INT4), "old.id".to_string()),
        output(BoundExpr::null(TypeId::INT4), "new.id".to_string()),
    ];
    src_sel.where_ = Some(BoundExpr::bool_const(true));
    let src_query = query_of(
        QueryBody::Select(Box::new(src_sel)),
        vec![
            OutputColumn { name: "old.id".to_string(), ty: TypeId::INT4, origin: None },
            OutputColumn { name: "new.id".to_string(), ty: TypeId::INT4, origin: None },
        ],
    );
    let source = Source {
        entry: RangeEntry {
            kind: RangeKind::Subquery { query: Box::new(src_query) },
            alias: crate::ir::RULE_ROWS_ALIAS.to_string(),
            columns: vec![
                RangeColumn { name: "old.id".to_string(), ty: TypeId::INT4, dropped: false, mark: Default::default() },
                RangeColumn { name: "new.id".to_string(), ty: TypeId::INT4, dropped: false, mark: Default::default() },
            ],
            lateral: false,
            visible: false,
            written_alias: false,
            access: AccessNeeded::default(),
        },
        width: 1,
        dropped: vec![false],
        set_together: Vec::new(),
        target_rt: Some(1),
        system: Vec::new(),
    };
    assert!(source_reads_same_target(&source, 42));
    assert!(!source_reads_same_target(&source, 99));

    rel_entry.visible = true;
    let mut upd = crate::ir::BoundUpdate {
        target: TargetTable {
            oid: 42,
            namespace: 2200,
            schema: "public".to_string(),
            name: "base_tbl".to_string(),
            kind: RelKind::Table,
            columns: Vec::new(),
            checks: Vec::new(),
            wco: Vec::new(),
            check_as: None,
            requires: Vec::new(),
        },
        target_rt: 1,
        range_table: vec![rel_entry],
        ctes: Vec::new(),
        from: Vec::new(),
        assignments: Vec::new(),
        policies: Vec::new(),
        where_: Some(BoundExpr::column(0, OLD_MARK, 1, TypeId::INT4)),
        returning: Vec::new(),
        old_rt: 0,
        new_rt: 0,
    };
    assert!(try_flatten_update_source(&mut upd, &source, None, None).unwrap());
    assert_eq!(upd.target_rt, 2);
    assert_eq!(upd.range_table.len(), 2);
    assert_eq!(upd.from, vec![FromItem::Range(1)]);
}
