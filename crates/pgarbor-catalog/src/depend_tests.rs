use super::*;
use crate::data::CatalogData;
use crate::persist::CatalogVersion;
use pgarbor_types::TypeId;

const NS: Oid = 2200;
const T: Oid = 16400;
const ROWTYPE: Oid = 16401;
const SEQ: Oid = 16402;
const IDX: Oid = 16403;
const CON: Oid = 16404;
const ATTRDEF: Oid = 16405;
const CHK: Oid = 16406;

fn rel(oid: Oid, name: &str, cols: Vec<Column>) -> Relation {
    Relation { filenode: 0,
        tablespace: 0,
        detach_pending: false, had_subclass: false, had_index: false, had_trigger: false, system_acls: Vec::new(),
        oid,
        name: name.into(),
        namespace: NS,
        kind: RelKind::Table,
        owner: 16384,
        persistence: Persistence::Permanent,
        on_commit: Default::default(),
        columns: cols,
        rowtype: oid + 1,
        array_type: 0,
        array_type_name: None,
        options: vec![],
        acl: None,
        replica_identity: ReplicaIdentity::Default,
        row_security: false,
        force_row_security: false,
        toast: None,
        policies: Vec::new(),
        rules: Vec::new(),
        foreign: None,
        view: None,
        partition_key: None,
        partition_of: None,
        of_type: None,
        access_method: 0,
        inherits: vec![],
    }
}

fn snapshot_of(data: CatalogData) -> CatalogSnapshot {
    CatalogSnapshot::build(CatalogVersion::ZERO, data).expect("snapshot")
}

fn has(g: &DepGraph, d: ObjectAddress, r: ObjectAddress, t: DepType) -> bool {
    g.entries().iter().any(|e| e.dependent == d && e.referenced == r && e.deptype == t)
}

fn constraint(oid: Oid, name: &str, kind: ConstraintKind, columns: Vec<i16>) -> Constraint {
    Constraint {
        oid,
        name: name.into(),
        namespace: NS,
        kind,
        table: T,
        domain: 0,
        columns,
        index: 0,
        deferrable: false,
        initially_deferred: false,
        validated: true,
        enforced: true,
        is_local: true,
        inh_count: 0,
        exclusion_ops: Vec::new(),
        detached: false,
        referenced_side: false,
        no_inherit: false,
        period: false,
        fk: None,
        check: None,
        parent: 0,
        triggers: Vec::new(),
    }
}

/// Bootstrap-equivalent base: `public` (2200) is persisted by `persist::bootstrap` (owner
/// `pg_database_owner` 6171, as in `persist/meta.rs`), not synthesized by `CatalogSnapshot::build`,
/// so every fixture that references namespace 2200 must carry it or validation fails with XX001.
fn base_data() -> CatalogData {
    let mut data = CatalogData::default();
    data.namespaces.insert(NS, Namespace { oid: NS, name: "public".into(), owner: 6171, acl: None });
    data
}

fn serial_table() -> CatalogData {
    let mut data = base_data();
    let mut id = Column::new(1, "id", TypeId::INT4, 0);
    id.not_null = true;
    id.default = Some(ColumnDefault {
        oid: ATTRDEF,
        expr: StoredExpr::new("nextval('t_id_seq'::regclass)").with_deps(vec![ObjectAddress::relation(SEQ)]),
    });
    let mut r = rel(T, "t", vec![id, Column::new(2, "e", TypeId::INT4, 0)]);
    r.rowtype = ROWTYPE;
    data.relations.insert(T, r);
    data.sequences.insert(
        SEQ,
        Sequence {
            oid: SEQ,
            name: "t_id_seq".into(),
            namespace: NS,
            owner: 16384,
            persistence: Persistence::Permanent,
            type_oid: 23,
            start: 1,
            increment: 1,
            min: 1,
            max: i32::MAX as i64,
            cache: 1,
            cycle: false,
            owned_by: Some((T, 1)),
            identity: false,
            acl: None,
            column_acls: Default::default(),
        },
    );
    let mut pk = constraint(CON, "t_pkey", ConstraintKind::PrimaryKey, vec![1]);
    pk.index = IDX;
    data.constraints.insert(CON, pk);
    let mut chk = constraint(CHK, "t_e_check", ConstraintKind::Check, vec![2]);
    chk.check = Some(StoredExpr::new("(e > 0)").with_deps(vec![ObjectAddress::column(T, 2)]));
    data.constraints.insert(CHK, chk);
    data.indexes.insert(
        IDX,
        Index { checked_with: 0, filenode: 0,
            tablespace: 0,
            oid: IDX,
            name: "t_pkey".into(),
            namespace: NS,
            table: T,
            owner: 16384,
            method: IndexMethod::Btree,
            user_am: 0,
            keys: vec![IndexKey {
                column: Some(1),
                expr: None,
                name: "id".into(),
                type_id: TypeId::INT4,
                collation: 0,
                expr_collation: 0,
                opclass: 1978,
                descending: false,
                nulls_first: false,
                stat_target: None,
                opclass_options: Vec::new(),
                entry_collation: 0,
            }],
            n_key_columns: 1,
            unique: true,
            nulls_not_distinct: false,
            primary: true,
            exclusion: false,
            immediate: true,
            clustered: false,
            valid: true,
            state: Default::default(),
            replident: false,
            predicate: None,
            constraint: Some(CON),
            options: vec![],
            persistence: Persistence::Permanent,
            parent: 0,
            citext_by_ctype: true,
            keys_by_opclass: true,
        },
    );
    data
}

#[test]
fn serial_primary_key_edges() {
    let g = DepGraph::build(&snapshot_of(serial_table())).expect("graph");
    let t = ObjectAddress::relation(T);
    let id = ObjectAddress::column(T, 1);
    let e = ObjectAddress::column(T, 2);
    assert!(has(&g, t, ObjectAddress::namespace(NS), DepType::Normal));
    assert!(has(&g, ObjectAddress::type_(ROWTYPE), t, DepType::Internal));
    // builtin type is pinned: no column -> type edge
    assert!(g.references_of(&id).iter().all(|d| d.referenced.class != ObjClass::Type));
    let ad = ObjectAddress::new(ObjClass::AttrDefault, ATTRDEF);
    assert!(has(&g, ad, id, DepType::Auto));
    assert!(has(&g, ad, ObjectAddress::relation(SEQ), DepType::Normal));
    assert!(has(&g, ObjectAddress::relation(SEQ), id, DepType::Auto));
    assert!(has(&g, ObjectAddress::relation(IDX), ObjectAddress::constraint(CON), DepType::Internal));
    assert!(!has(&g, ObjectAddress::relation(IDX), t, DepType::Auto));
    assert!(has(&g, ObjectAddress::constraint(CON), id, DepType::Auto));
    // CHECK: both Auto and Normal edge to the referenced column
    assert!(has(&g, ObjectAddress::constraint(CHK), e, DepType::Auto));
    assert!(has(&g, ObjectAddress::constraint(CHK), e, DepType::Normal));
}

/// PG `index_create`: an index with no plain key column (an expression over a column) depends on its
/// whole table as well as on the column the expression names (`CREATE UNIQUE INDEX ON t(abs(id))`).
#[test]
fn expression_only_index_depends_on_table_and_column() {
    let mut data = serial_table();
    data.constraints.remove(&CON);
    if let Some(ix) = data.indexes.get_mut(&IDX) {
        ix.constraint = None;
        ix.primary = false;
        ix.keys = vec![IndexKey {
            column: None,
            expr: Some(StoredExpr::new("abs(id)").with_deps(vec![ObjectAddress::column(T, 1)])),
            name: "abs".into(),
            type_id: TypeId::INT4,
            collation: 0,
            expr_collation: 0,
            opclass: 1978,
            opclass_options: Vec::new(),
            descending: false,
            nulls_first: false,
            stat_target: None,
            entry_collation: 0,
        }];
    }
    let g = DepGraph::build(&snapshot_of(data)).expect("graph");
    assert!(has(&g, ObjectAddress::relation(IDX), ObjectAddress::relation(T), DepType::Auto));
    assert!(has(&g, ObjectAddress::relation(IDX), ObjectAddress::column(T, 1), DepType::Auto));
}

#[test]
fn identity_sequence_is_internal() {
    let mut data = serial_table();
    if let Some(s) = data.sequences.get_mut(&SEQ) {
        s.identity = true;
    }
    let g = DepGraph::build(&snapshot_of(data)).expect("graph");
    assert!(has(&g, ObjectAddress::relation(SEQ), ObjectAddress::column(T, 1), DepType::Internal));
}

#[test]
fn view_depends_normal_on_each_dependency() {
    let mut data = serial_table();
    let mut v = rel(16410, "v", vec![Column::new(1, "e", TypeId::INT4, 0)]);
    v.kind = RelKind::View;
    v.view = Some(ViewDef {
        query: StoredExpr::new(" SELECT e\n   FROM t;")
            .with_deps(vec![ObjectAddress::column(T, 2), ObjectAddress::relation(T)]),
        check_option: None,
        populated: true,
    });
    data.relations.insert(16410, v);
    // A view that reads no column (`SELECT 1 FROM t`) keeps the whole-table reference.
    let mut w = rel(16411, "w", vec![Column::new(1, "one", TypeId::INT4, 0)]);
    w.kind = RelKind::View;
    w.view = Some(ViewDef {
        query: StoredExpr::new(" SELECT 1 AS one\n   FROM t;").with_deps(vec![ObjectAddress::relation(T)]),
        check_option: None,
        populated: true,
    });
    data.relations.insert(16411, w);
    let g = DepGraph::build(&snapshot_of(data)).expect("graph");
    let va = ObjectAddress::relation(16410);
    assert!(has(&g, va, ObjectAddress::column(T, 2), DepType::Normal));
    // PostgreSQL's pg_depend lists only the column for a view that reads one.
    assert!(!has(&g, va, ObjectAddress::relation(T), DepType::Normal));
    assert!(has(&g, ObjectAddress::relation(16411), ObjectAddress::relation(T), DepType::Normal));
}

#[test]
fn language_depends_normal_on_its_validator() {
    // A user validator must stay referenced by the language, so DROP FUNCTION needs CASCADE (2BP01).
    let mut data = CatalogData::default();
    let lang = Language {
        oid: 16430,
        name: "lx".into(),
        owner: 10,
        is_pl: true,
        trusted: false,
        call_handler: crate::builtin::PLPGSQL_CALL_HANDLER,
        inline_handler: 0,
        validator: 16420,
        acl: None,
    };
    data.ext.insert(16430, ExtObject::Language(lang));
    let g = DepGraph::build(&snapshot_of(data)).expect("graph");
    let la = ObjectAddress::new(ObjClass::Language, 16430);
    assert!(has(&g, la, ObjectAddress::proc(16420), DepType::Normal));
}

#[test]
fn role_deps_owner_and_acl() {
    let mut data = serial_table();
    if let Some(r) = data.relations.get_mut(&T) {
        r.acl = Some(vec![AclItem { grantee: 16500, grantor: 16384, privileges: acl_mode::SELECT, grant_options: 0 }]);
    }
    let s = snapshot_of(data);
    let owner = role_dependencies(&s, 16384).expect("owner deps");
    assert!(owner.contains(&SharedDep { object: ObjectAddress::relation(T), kind: SharedDepKind::Owner }));
    let grantee = role_dependencies(&s, 16500).expect("acl deps");
    assert_eq!(grantee, vec![SharedDep { object: ObjectAddress::relation(T), kind: SharedDepKind::Acl }]);
}

#[test]
fn role_deps_include_sequence_column_acls() {
    let mut data = serial_table();
    if let Some(s) = data.sequences.get_mut(&SEQ) {
        s.column_acls.insert(
            1,
            vec![AclItem { grantee: 16500, grantor: 16384, privileges: acl_mode::SELECT, grant_options: 0 }],
        );
    }
    let s = snapshot_of(data);
    let grantee = role_dependencies(&s, 16500).expect("grantee deps");
    assert!(grantee.contains(&SharedDep { object: ObjectAddress::column(SEQ, 1), kind: SharedDepKind::Acl }));
    let owner = role_dependencies(&s, 16384).expect("owner deps");
    assert!(owner.contains(&SharedDep { object: ObjectAddress::relation(SEQ), kind: SharedDepKind::Owner }));
    assert!(!owner.iter().any(|d| d.object == ObjectAddress::column(SEQ, 1)));
}

#[test]
fn role_deps_skip_owner_for_relation_column_acls() {
    let mut data = serial_table();
    if let Some(r) = data.relations.get_mut(&T) {
        r.set_column_acl(
            1,
            Some(vec![
                AclItem { grantee: 16500, grantor: 16384, privileges: acl_mode::SELECT, grant_options: 0 },
                AclItem { grantee: 16384, grantor: 16384, privileges: acl_mode::SELECT, grant_options: 0 },
            ]),
        );
    }
    let s = snapshot_of(data);
    let grantee = role_dependencies(&s, 16500).expect("grantee deps");
    assert!(grantee.contains(&SharedDep { object: ObjectAddress::column(T, 1), kind: SharedDepKind::Acl }));
    let owner = role_dependencies(&s, 16384).expect("owner deps");
    assert!(owner.contains(&SharedDep { object: ObjectAddress::relation(T), kind: SharedDepKind::Owner }));
    assert!(!owner.iter().any(|d| d.object == ObjectAddress::column(T, 1)));
}
