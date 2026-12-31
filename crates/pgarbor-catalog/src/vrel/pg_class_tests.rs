use super::*;
use crate::builtin::SystemRel;
use crate::data::CatalogData;
use crate::env::CatalogEnv;
use crate::model::common::StoredExpr;
use crate::model::index::{Index, IndexMethod};
use crate::model::relation::{Column, Persistence, RelKind, ReplicaIdentity, ViewDef};
use crate::model::sequence::Sequence;
use crate::model::{CatalogObject, IndexKey, Namespace};
use crate::persist::CatalogVersion;
use crate::session::NullSessionInfo;
use crate::snapshot::CatalogSnapshot;
use crate::testing;
use pgarbor_types::{IoConfig, TypeId};

/// The value of column `name` in `row` (the schema is the relation's column list).
fn cell<'r>(schema: &SystemRel, row: &'r Row, name: &str) -> &'r Datum {
    let i = schema.columns.iter().position(|c| c.name == name).expect("column exists");
    &row[i]
}

/// The row whose `oid` column is `oid`.
fn find<'r>(schema: &SystemRel, rows: &'r [Row], oid: Oid) -> &'r Row {
    rows.iter()
        .find(|r| matches!(cell(schema, r, "oid"), Datum::Oid(o) if *o == oid))
        .expect("row exists")
}

fn scan_rows(env: &CatalogEnv, rel: &dyn VirtualRelation, req: &ScanRequest) -> Result<Vec<Row>> {
    let session = NullSessionInfo;
    let io = IoConfig::default();
    let ctx = ScanContext { env, session: &session, io_config: &io };
    rel.scan(&ctx, req)
}

fn user_env(data: CatalogData) -> Result<CatalogEnv> {
    let snap = CatalogSnapshot::build(CatalogVersion::ZERO, data)?;
    Ok(CatalogEnv::with_default_path(snap))
}

fn column(attnum: i16, name: &str) -> Column {
    Column::new(attnum, name, TypeId::new(23, -1), 0)
}

fn relation(oid: Oid, name: &str, kind: RelKind, ncols: i16) -> Relation {
    Relation { filenode: 0,
        tablespace: 0,
        detach_pending: false, had_subclass: false, had_index: false, had_trigger: false, system_acls: Vec::new(),
        oid,
        name: name.to_string(),
        namespace: 2200,
        kind,
        owner: 10,
        persistence: Persistence::Permanent,
        on_commit: Default::default(),
        columns: (1..=ncols).map(|n| column(n, &format!("c{n}"))).collect(),
        rowtype: 0,
        array_type: 0,
        array_type_name: None,
        options: Vec::new(),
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
        inherits: Vec::new(),
    }
}

#[test]
fn pg_class_builtin_table_and_index() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let schema = PgClass.schema()?;

    let rows = scan_rows(&env, &PgClass, &ScanRequest { eq: vec![(0, Datum::Oid(relid::PG_CLASS))] })?;
    assert_eq!(rows.len(), 1, "oid filter returns exactly one row");
    let row = &rows[0];
    assert_eq!(row.len(), schema.columns.len());
    assert!(matches!(cell(schema, row, "relkind"), Datum::Char(b'r')));
    assert!(matches!(cell(schema, row, "relnatts"), Datum::Int2(34)));
    assert!(matches!(cell(schema, row, "relam"), Datum::Oid(2)));
    assert!(matches!(cell(schema, row, "relpersistence"), Datum::Char(b'p')));

    let idx = builtin::system_rel_by_name(builtin::PG_CATALOG_NAMESPACE, "pg_class_oid_index")
        .expect("system index exists");
    let rows = scan_rows(&env, &PgClass, &ScanRequest { eq: vec![(0, Datum::Oid(idx.oid))] })?;
    assert_eq!(rows.len(), 1);
    assert!(matches!(cell(schema, &rows[0], "relkind"), Datum::Char(b'i')));
    assert!(matches!(cell(schema, &rows[0], "relam"), Datum::Oid(403)));
    Ok(())
}

#[test]
fn pg_class_user_objects() -> Result<()> {
    let table = relation(16384, "t", RelKind::Table, 2);
    let mut view = relation(16386, "v", RelKind::View, 1);
    view.view = Some(ViewDef {
        query: StoredExpr::new(" SELECT t.c1\n   FROM t;"),
        check_option: None,
        populated: true,
    });
    let mut unlogged = relation(16387, "u", RelKind::Table, 1);
    unlogged.persistence = Persistence::Unlogged;
    let index = Index { checked_with: 0, filenode: 0,
        tablespace: 0,
        oid: 16388,
        name: "t_c1_idx".to_string(),
        namespace: 2200,
        table: 16384,
        owner: 10,
        method: IndexMethod::Btree,
        user_am: 0,
        keys: vec![IndexKey {
            column: Some(1),
            expr: None,
            name: "c1".to_string(),
            type_id: TypeId::new(23, -1),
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
        unique: false,
        nulls_not_distinct: false,
        primary: false,
        exclusion: false,
        immediate: true,
        clustered: false,
        valid: true,
        state: Default::default(),
        replident: false,
        predicate: None,
        constraint: None,
        options: Vec::new(),
        persistence: Persistence::Permanent,
        parent: 0,
        citext_by_ctype: true,
        keys_by_opclass: true,
    };
    let seq = Sequence {
        oid: 16389,
        name: "s".to_string(),
        namespace: 2200,
        owner: 10,
        persistence: Persistence::Permanent,
        type_oid: 20,
        start: 1,
        increment: 1,
        min: 1,
        max: i64::MAX,
        cache: 1,
        cycle: false,
        owned_by: None,
        identity: false,
        acl: None,
        column_acls: Default::default(),
    };
    let mut data = CatalogData::default();
    // `public` (2200) is persisted, not builtin: the snapshot rejects objects whose namespace is absent.
    data.insert(CatalogObject::Namespace(Namespace { oid: 2200, name: "public".into(), owner: 6171, acl: None }));
    data.insert(CatalogObject::Relation(table));
    data.insert(CatalogObject::Relation(view));
    data.insert(CatalogObject::Relation(unlogged));
    data.insert(CatalogObject::Index(index));
    data.insert(CatalogObject::Sequence(seq));
    let env = user_env(data)?;

    let schema = PgClass.schema()?;
    let rows = scan_rows(&env, &PgClass, &ScanRequest::all())?;
    for row in &rows {
        assert_eq!(row.len(), schema.columns.len(), "every row has the schema's column count");
    }

    let t = find(schema, &rows, 16384);
    assert!(matches!(cell(schema, t, "relkind"), Datum::Char(b'r')));
    assert!(matches!(cell(schema, t, "relnatts"), Datum::Int2(2)));
    assert!(matches!(cell(schema, t, "relpages"), Datum::Int4(0)));
    assert!(matches!(cell(schema, t, "reltuples"), Datum::Float4(v) if *v == -1.0));
    assert!(matches!(cell(schema, t, "relhasindex"), Datum::Bool(true)));
    assert!(matches!(cell(schema, t, "relreplident"), Datum::Char(b'd')));
    assert!(matches!(cell(schema, t, "relam"), Datum::Oid(2)));
    assert!(matches!(cell(schema, t, "relfilenode"), Datum::Oid(16384)));

    let u = find(schema, &rows, 16387);
    assert!(matches!(cell(schema, u, "relpersistence"), Datum::Char(b'u')));

    let v = find(schema, &rows, 16386);
    assert!(matches!(cell(schema, v, "relkind"), Datum::Char(b'v')));
    assert!(matches!(cell(schema, v, "relhasrules"), Datum::Bool(true)));
    assert!(matches!(cell(schema, v, "relam"), Datum::Oid(0)));
    assert!(matches!(cell(schema, v, "relfilenode"), Datum::Oid(0)));
    assert!(matches!(cell(schema, v, "relreplident"), Datum::Char(b'n')));

    let i = find(schema, &rows, 16388);
    assert!(matches!(cell(schema, i, "relkind"), Datum::Char(b'i')));
    assert!(matches!(cell(schema, i, "relam"), Datum::Oid(403)));
    assert!(matches!(cell(schema, i, "relnatts"), Datum::Int2(1)));
    assert!(matches!(cell(schema, i, "relhasindex"), Datum::Bool(false)));

    let s = find(schema, &rows, 16389);
    assert!(matches!(cell(schema, s, "relkind"), Datum::Char(b'S')));
    assert!(matches!(cell(schema, s, "relpages"), Datum::Int4(1)));
    assert!(matches!(cell(schema, s, "reltuples"), Datum::Float4(v) if *v == 1.0));
    assert!(matches!(cell(schema, s, "relnatts"), Datum::Int2(3)));
    assert!(matches!(cell(schema, s, "relam"), Datum::Oid(0)));

    // pg_rewrite: one _RETURN row for the user view.
    let rw_schema = PgRewrite.schema()?;
    let rw = scan_rows(&env, &PgRewrite, &ScanRequest::all())?;
    let ret = find(rw_schema, &rw, 16386);
    assert!(matches!(cell(rw_schema, ret, "rulename"), Datum::Text(s) if s.as_str() == "_RETURN"));
    assert!(matches!(cell(rw_schema, ret, "ev_class"), Datum::Oid(16386)));

    // pg_sequence: definition of the sequence.
    let sq_schema = PgSequence.schema()?;
    let sq = scan_rows(&env, &PgSequence, &ScanRequest { eq: vec![(0, Datum::Oid(16389))] })?;
    assert_eq!(sq.len(), 1);
    assert!(matches!(cell(sq_schema, &sq[0], "seqtypid"), Datum::Oid(20)));
    assert!(matches!(cell(sq_schema, &sq[0], "seqmax"), Datum::Int8(m) if *m == i64::MAX));
    assert!(matches!(cell(sq_schema, &sq[0], "seqcycle"), Datum::Bool(false)));

    // No table here has a parent.
    assert!(scan_rows(&env, &PgInherits, &ScanRequest::all())?.is_empty());
    Ok(())
}

#[test]
fn pg_namespace_bootstrapped_order_and_filter() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let schema = PgNamespace.schema()?;
    let rows = scan_rows(&env, &PgNamespace, &ScanRequest::all())?;
    let oids: Vec<Oid> = rows
        .iter()
        .filter_map(|r| match cell(schema, r, "oid") {
            Datum::Oid(o) => Some(*o),
            _ => None,
        })
        .collect();
    assert_eq!(oids, vec![11, 99, 2200, 13293]);

    let by_name = ScanRequest { eq: vec![(1, Datum::Text("public".to_string()))] };
    let rows = scan_rows(&env, &PgNamespace, &by_name)?;
    assert_eq!(rows.len(), 1);
    assert!(matches!(cell(schema, &rows[0], "oid"), Datum::Oid(2200)));
    Ok(())
}
