use super::*;
use crate::data::CatalogData;
use crate::model::{
    ColumnDefault, Constraint, ConstraintKind, GeneratedKind, Identity, ObjectAddress, Persistence, Sequence,
};
use crate::session::NullSessionInfo;
use crate::testing;
use pgarbor_types::context::IoConfig;
use pgarbor_types::datetime::interval_fields as iv;
use pgarbor_types::TypeId;

const T_OID: Oid = 16400;
const SEQ_OID: Oid = 16401;
const DOM_OID: Oid = 16410;

fn base_env() -> CatalogEnv {
    testing::bootstrapped().expect("bootstrap").1
}

#[test]
fn describe_integer_and_text() {
    let env = base_env();
    let t = describe_type_for_info_schema(&env, oids::INT4, -1).unwrap();
    assert_eq!(t.data_type, "integer");
    assert_eq!(t.numeric_precision, Some(32));
    assert_eq!(t.numeric_precision_radix, Some(2));
    assert_eq!(t.numeric_scale, Some(0));
    assert_eq!(t.udt_schema, "pg_catalog");
    assert_eq!(t.udt_name, "int4");
    assert!(t.character_maximum_length.is_none() && t.domain_name.is_none() && t.element.is_none());

    let t = describe_type_for_info_schema(&env, oids::TEXT, -1).unwrap();
    assert_eq!(t.data_type, "text");
    assert_eq!(t.character_octet_length, Some(1_073_741_824));
    assert_eq!(t.character_maximum_length, None);
}

#[test]
fn describe_varchar_numeric_array_timestamp() {
    let env = base_env();
    let t = describe_type_for_info_schema(&env, oids::VARCHAR, 14).unwrap();
    assert_eq!(t.data_type, "character varying");
    assert_eq!(t.character_maximum_length, Some(10));
    assert_eq!(t.character_octet_length, Some(40));
    assert_eq!(t.udt_name, "varchar");

    let t = describe_type_for_info_schema(&env, oids::NUMERIC, pgtypmod::numeric_typmod(10, 2)).unwrap();
    assert_eq!(t.data_type, "numeric");
    assert_eq!((t.numeric_precision, t.numeric_precision_radix, t.numeric_scale), (Some(10), Some(10), Some(2)));

    let t = describe_type_for_info_schema(&env, oids::INT4_ARRAY, -1).unwrap();
    assert_eq!(t.data_type, "ARRAY");
    assert_eq!(t.udt_name, "_int4");
    assert_eq!(t.element.as_ref().map(|e| e.data_type.as_str()), Some("integer"));
    assert_eq!(t.element.as_ref().map(|e| e.udt_name.as_str()), Some("int4"));

    let t = describe_type_for_info_schema(&env, oids::TIMESTAMP, 3).unwrap();
    assert_eq!(t.data_type, "timestamp without time zone");
    assert_eq!(t.datetime_precision, Some(3));
    let t = describe_type_for_info_schema(&env, oids::TIMESTAMP, -1).unwrap();
    assert_eq!(t.datetime_precision, Some(6));
    let t = describe_type_for_info_schema(&env, oids::DATE, -1).unwrap();
    assert_eq!(t.datetime_precision, Some(0));
}

#[test]
fn describe_interval_type() {
    let env = base_env();
    let tm = ((iv::DAY | iv::HOUR | iv::MINUTE | iv::SECOND) << 16) | 3;
    let t = describe_type_for_info_schema(&env, oids::INTERVAL, tm).unwrap();
    assert_eq!(t.interval_type.as_deref(), Some("DAY TO SECOND(3)"));
    assert_eq!(t.datetime_precision, Some(3));
    let t = describe_type_for_info_schema(&env, oids::INTERVAL, -1).unwrap();
    assert_eq!(t.interval_type, None);
    assert_eq!(t.datetime_precision, Some(6));
}

#[test]
fn describe_builtin_domain_and_unknown_type() {
    let env = base_env();
    // information_schema.sql_identifier is a domain over name.
    let dom = catalog_data::TYPES
        .iter()
        .find(|t| t.name == "sql_identifier")
        .map(|t| t.oid)
        .expect("sql_identifier");
    let t = describe_type_for_info_schema(&env, dom, -1).unwrap();
    assert_eq!(t.data_type, "name");
    assert_eq!(t.domain_schema.as_deref(), Some("information_schema"));
    assert_eq!(t.domain_name.as_deref(), Some("sql_identifier"));
    assert_eq!(t.udt_name, "name");

    let err = describe_type_for_info_schema(&env, 4_000_000_000, -1).unwrap_err();
    assert!(err.to_string().contains("cache lookup failed for type 4000000000"));
}

#[test]
fn name_concat_oid_clips_long_names() {
    assert_eq!(name_concat_oid("f", 16400), "f_16400");
    let long = "x".repeat(80);
    let n = name_concat_oid(&long, 16400);
    assert_eq!(n.len(), 63);
    assert!(n.ends_with("_16400"));
}

/// Env over the bootstrapped catalog plus table `public.t`, domain `public.pos`, a constraint and
/// an identity sequence, all owned by postgres.
fn populated_env() -> CatalogEnv {
    let env = base_env();
    let mut data: CatalogData = env.snapshot().data().clone();

    let mut id = Column::new(1, "id", TypeId::new(oids::INT4, -1), 0);
    id.not_null = true;
    id.default = Some(ColumnDefault {
        oid: 16402,
        expr: StoredExpr::new("nextval('t_id_seq'::regclass)"),
    });
    let mut a = Column::new(2, "a", TypeId::new(oids::VARCHAR, 14), 100);
    a.not_null = true;
    let mut g = Column::new(3, "g", TypeId::new(oids::TEXT, -1), 100);
    g.generated = Some(GeneratedKind::Stored);
    g.default = Some(ColumnDefault {
        oid: 16403,
        expr: StoredExpr::new("((a)::text || 'y'::text)")
            .with_deps(vec![ObjectAddress::column(T_OID, 2)]),
    });
    let mut dropped = Column::new(4, Column::dropped_name(4), TypeId::new(0, -1), 0);
    dropped.dropped = true;
    let n = Column::new(5, "n", TypeId::new(oids::NUMERIC, pgtypmod::numeric_typmod(10, 2)), 0);
    let arr = Column::new(6, "arr", TypeId::new(oids::INT4_ARRAY, -1), 0);
    let mut idn = Column::new(7, "ident", TypeId::new(oids::INT8, -1), 0);
    idn.identity = Some(Identity { kind: IdentityKind::Always, sequence: SEQ_OID });
    let dcol = Column::new(8, "p", TypeId::new(DOM_OID, -1), 0);

    let mut rel = builtin::builtin_relation(relid::PG_CLASS).expect("pg_class").clone();
    rel.oid = T_OID;
    rel.name = "t".to_string();
    rel.namespace = crate::builtin::PUBLIC_NAMESPACE;
    rel.kind = RelKind::Table;
    rel.owner = BOOTSTRAP_SUPERUSER;
    rel.persistence = Persistence::Permanent;
    rel.columns = vec![id, a, g, dropped, n, arr, idn, dcol];
    rel.rowtype = T_OID + 4;
    rel.array_type = T_OID + 5;
    rel.view = None;
    data.relations.insert(T_OID, rel);

    data.sequences.insert(
        SEQ_OID,
        Sequence {
            oid: SEQ_OID,
            name: "t_ident_seq".to_string(),
            namespace: crate::builtin::PUBLIC_NAMESPACE,
            owner: BOOTSTRAP_SUPERUSER,
            persistence: Persistence::Permanent,
            type_oid: oids::INT8,
            start: 1,
            increment: 1,
            min: 1,
            max: i64::MAX,
            cache: 1,
            cycle: false,
            owned_by: Some((T_OID, 7)),
            identity: true,
            acl: None,
            column_acls: Default::default(),
        },
    );

    data.types.insert(
        DOM_OID,
        TypeObj {
            oid: DOM_OID,
            name: "pos".to_string(),
            namespace: crate::builtin::PUBLIC_NAMESPACE,
            owner: BOOTSTRAP_SUPERUSER,
            array_type: DOM_OID + 1,
            array_type_name: None,
            def: TypeDef::Domain {
                base: TypeId::new(oids::INT4, -1),
                not_null: true,
                default: Some(StoredExpr::new("1")),
                collation: 0,
                ndims: 0,
            },
            acl: None,
        },
    );
    data.constraints.insert(
        DOM_OID + 5,
        Constraint {
            oid: DOM_OID + 5,
            name: "pos_check".to_string(),
            namespace: crate::builtin::PUBLIC_NAMESPACE,
            kind: ConstraintKind::Check,
            table: 0,
            domain: DOM_OID,
            columns: Vec::new(),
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
            check: Some(StoredExpr::new("(VALUE > 0)")),
            parent: 0,
            triggers: Vec::new(),
        },
    );

    let snap = CatalogSnapshot::build(env.snapshot().version(), data).expect("build");
    env.with_snapshot(snap)
}

fn scan_rel(env: &CatalogEnv, rel: &dyn VirtualRelation) -> Vec<Row> {
    let cfg = IoConfig::default();
    let session = NullSessionInfo;
    let ctx = ScanContext { env, session: &session, io_config: &cfg };
    rel.scan(&ctx, &ScanRequest::all()).expect("scan")
}

fn col_index(rel: &dyn VirtualRelation, name: &str) -> usize {
    rel.schema().unwrap().columns.iter().position(|c| c.name == name).expect("column")
}

fn txt<'r>(row: &'r Row, i: usize) -> Option<&'r str> {
    match &row[i] {
        Datum::Text(s) => Some(s.as_str()),
        _ => None,
    }
}

fn int(row: &Row, i: usize) -> Option<i32> {
    match &row[i] {
        Datum::Int4(v) => Some(*v),
        _ => None,
    }
}

fn find_row<'r>(rows: &'r [Row], rel: &dyn VirtualRelation, table: &str, column: &str) -> &'r Row {
    let ti = col_index(rel, "table_name");
    let ci = col_index(rel, "column_name");
    rows.iter()
        .find(|r| txt(r, ti) == Some(table) && txt(r, ci) == Some(column))
        .expect("row present")
}

#[test]
fn columns_rows_for_user_table() {
    let env = populated_env();
    let rel = IsColumns;
    let rows = scan_rel(&env, &rel);
    let c = |name: &str| col_index(&rel, name);

    let id = find_row(&rows, &rel, "t", "id");
    assert_eq!(txt(id, c("table_catalog")), Some("postgres"));
    assert_eq!(txt(id, c("table_schema")), Some("public"));
    assert_eq!(int(id, c("ordinal_position")), Some(1));
    assert_eq!(txt(id, c("column_default")), Some("nextval('t_id_seq'::regclass)"));
    assert_eq!(txt(id, c("is_nullable")), Some("NO"));
    assert_eq!(txt(id, c("data_type")), Some("integer"));
    assert_eq!(int(id, c("numeric_precision")), Some(32));
    assert_eq!(int(id, c("numeric_precision_radix")), Some(2));
    assert_eq!(int(id, c("numeric_scale")), Some(0));
    assert_eq!(txt(id, c("udt_name")), Some("int4"));
    assert_eq!(txt(id, c("dtd_identifier")), Some("1"));
    assert_eq!(txt(id, c("is_identity")), Some("NO"));
    assert_eq!(txt(id, c("is_generated")), Some("NEVER"));
    assert_eq!(txt(id, c("is_updatable")), Some("YES"));

    let a = find_row(&rows, &rel, "t", "a");
    assert_eq!(txt(a, c("data_type")), Some("character varying"));
    assert_eq!(int(a, c("character_maximum_length")), Some(10));
    assert_eq!(int(a, c("character_octet_length")), Some(40));
    assert_eq!(txt(a, c("collation_name")), None);

    let g = find_row(&rows, &rel, "t", "g");
    assert_eq!(txt(g, c("is_generated")), Some("ALWAYS"));
    assert_eq!(txt(g, c("generation_expression")), Some("((a)::text || 'y'::text)"));
    assert_eq!(txt(g, c("column_default")), None);

    // dropped column leaves a gap in ordinal_position
    let n = find_row(&rows, &rel, "t", "n");
    assert_eq!(int(n, c("ordinal_position")), Some(5));
    assert_eq!(txt(n, c("dtd_identifier")), Some("5"));
    assert_eq!(
        (int(n, c("numeric_precision")), int(n, c("numeric_precision_radix")), int(n, c("numeric_scale"))),
        (Some(10), Some(10), Some(2))
    );
    let ti = c("table_name");
    assert_eq!(rows.iter().filter(|r| txt(r, ti) == Some("t")).count(), 7);

    let arr = find_row(&rows, &rel, "t", "arr");
    assert_eq!(txt(arr, c("data_type")), Some("ARRAY"));
    assert_eq!(txt(arr, c("udt_name")), Some("_int4"));

    let idn = find_row(&rows, &rel, "t", "ident");
    assert_eq!(txt(idn, c("is_identity")), Some("YES"));
    assert_eq!(txt(idn, c("identity_generation")), Some("ALWAYS"));
    assert_eq!(txt(idn, c("identity_start")), Some("1"));
    assert_eq!(txt(idn, c("identity_increment")), Some("1"));
    assert_eq!(txt(idn, c("identity_maximum")), Some("9223372036854775807"));
    assert_eq!(txt(idn, c("identity_cycle")), Some("NO"));

    let p = find_row(&rows, &rel, "t", "p");
    assert_eq!(txt(p, c("data_type")), Some("integer"));
    assert_eq!(txt(p, c("domain_catalog")), Some("postgres"));
    assert_eq!(txt(p, c("domain_schema")), Some("public"));
    assert_eq!(txt(p, c("domain_name")), Some("pos"));
    assert_eq!(txt(p, c("udt_name")), Some("int4"));
    assert_eq!(txt(p, c("is_nullable")), Some("NO"));
}

#[test]
fn columns_include_system_views() {
    let env = base_env();
    let rel = IsColumns;
    let rows = scan_rel(&env, &rel);
    let r = find_row(&rows, &rel, "columns", "table_name");
    assert_eq!(txt(r, col_index(&rel, "table_schema")), Some("information_schema"));
    assert_eq!(txt(r, col_index(&rel, "data_type")), Some("name"));
    assert_eq!(txt(r, col_index(&rel, "domain_name")), Some("sql_identifier"));
    assert_eq!(txt(r, col_index(&rel, "is_updatable")), Some("NO"));
}

#[test]
fn domain_views() {
    let env = populated_env();

    let rel = IsDomains;
    let rows = scan_rel(&env, &rel);
    let dn = col_index(&rel, "domain_name");
    let pos = rows.iter().find(|r| txt(r, dn) == Some("pos")).expect("pos");
    assert_eq!(txt(pos, col_index(&rel, "data_type")), Some("integer"));
    assert_eq!(txt(pos, col_index(&rel, "domain_default")), Some("1"));
    assert_eq!(int(pos, col_index(&rel, "numeric_precision")), Some(32));
    assert_eq!(txt(pos, col_index(&rel, "dtd_identifier")), Some("1"));
    let ts = rows.iter().find(|r| txt(r, dn) == Some("time_stamp")).expect("time_stamp");
    assert_eq!(int(ts, col_index(&rel, "datetime_precision")), Some(2));

    let rel = IsDomainConstraints;
    let rows = scan_rel(&env, &rel);
    let cn = col_index(&rel, "constraint_name");
    assert!(rows.iter().any(|r| txt(r, cn) == Some("pos_check")));
    assert!(rows.iter().any(|r| txt(r, cn) == Some("yes_or_no_check")));
    let r = rows.iter().find(|r| txt(r, cn) == Some("pos_check")).expect("pos_check");
    assert_eq!(txt(r, col_index(&rel, "is_deferrable")), Some("NO"));
    assert_eq!(txt(r, col_index(&rel, "domain_name")), Some("pos"));

    let rel = IsColumnDomainUsage;
    let rows = scan_rel(&env, &rel);
    let tn = col_index(&rel, "table_name");
    let usage = rows.iter().find(|r| txt(r, tn) == Some("t")).expect("usage");
    assert_eq!(txt(usage, col_index(&rel, "domain_name")), Some("pos"));
    assert_eq!(txt(usage, col_index(&rel, "column_name")), Some("p"));

    let rel = IsDomainUdtUsage;
    let rows = scan_rel(&env, &rel);
    let dn = col_index(&rel, "domain_name");
    let r = rows.iter().find(|r| txt(r, dn) == Some("pos")).expect("pos");
    assert_eq!(txt(r, col_index(&rel, "udt_name")), Some("int4"));
    assert_eq!(txt(r, col_index(&rel, "udt_schema")), Some("pg_catalog"));
}

#[test]
fn column_udt_and_column_column_usage() {
    let env = populated_env();

    let rel = IsColumnUdtUsage;
    let rows = scan_rel(&env, &rel);
    let tn = col_index(&rel, "table_name");
    let cn = col_index(&rel, "column_name");
    let id = rows.iter().find(|r| txt(r, tn) == Some("t") && txt(r, cn) == Some("id")).expect("id");
    assert_eq!(txt(id, col_index(&rel, "udt_name")), Some("int4"));
    let p = rows.iter().find(|r| txt(r, tn) == Some("t") && txt(r, cn) == Some("p")).expect("p");
    assert_eq!(txt(p, col_index(&rel, "udt_name")), Some("int4"));
    assert!(rows.iter().all(|r| txt(r, cn) != Some("........pg.dropped.4........")));

    let rel = IsColumnColumnUsage;
    let rows = scan_rel(&env, &rel);
    assert_eq!(rows.len(), 1);
    assert_eq!(txt(&rows[0], col_index(&rel, "table_name")), Some("t"));
    assert_eq!(txt(&rows[0], col_index(&rel, "column_name")), Some("a"));
    assert_eq!(txt(&rows[0], col_index(&rel, "dependent_column")), Some("g"));
}

#[test]
fn element_types_rows() {
    let env = populated_env();
    let rel = IsElementTypes;
    let rows = scan_rel(&env, &rel);
    let on = col_index(&rel, "object_name");
    let r = rows.iter().find(|r| txt(r, on) == Some("t")).expect("t.arr");
    assert_eq!(txt(r, col_index(&rel, "object_type")), Some("TABLE"));
    assert_eq!(txt(r, col_index(&rel, "collection_type_identifier")), Some("6"));
    assert_eq!(txt(r, col_index(&rel, "data_type")), Some("integer"));
    assert_eq!(txt(r, col_index(&rel, "udt_name")), Some("int4"));
    assert_eq!(txt(r, col_index(&rel, "dtd_identifier")), Some("a6"));
    // builtin routines with array parameters appear too
    assert!(rows.iter().any(|r| txt(r, col_index(&rel, "object_type")) == Some("ROUTINE")));
}
