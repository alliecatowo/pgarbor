use super::*;
use crate::vrel::ScanContext;
use crate::data::CatalogData;
use crate::env::CatalogEnv;
use crate::model::common::StoredExpr;
use crate::model::{FuncArg, FuncKind, FuncVolatility, Namespace};
use crate::session::NullSessionInfo;
use crate::CatalogVersion;
use pgarbor_types::IoConfig;

fn col(name: &str) -> usize {
    let rel = builtin::system_rel(relid::PG_PROC).expect("pg_proc schema");
    rel.columns.iter().position(|c| c.name == name).expect("pg_proc column")
}

fn env_with(functions: Vec<Function>) -> CatalogEnv {
    let mut data = CatalogData::default();
    // Snapshot build rejects objects whose namespace is missing (XX001), so persist the
    // bootstrap `public` schema (oid 2200, owner pg_database_owner 6171) as persist::bootstrap does.
    data.namespaces.insert(
        2200,
        Namespace { oid: 2200, name: "public".to_string(), owner: 6171, acl: None },
    );
    for f in functions {
        data.functions.insert(f.oid, f);
    }
    let snap = CatalogSnapshot::build(CatalogVersion::ZERO, data).expect("snapshot");
    CatalogEnv::with_default_path(snap)
}

fn scan(rel: &dyn VirtualRelation, env: &CatalogEnv, eq: Vec<(usize, Datum)>) -> Vec<Row> {
    let io = IoConfig::default();
    let ctx = ScanContext { env, session: &NullSessionInfo, io_config: &io };
    rel.scan(&ctx, &ScanRequest { eq }).expect("scan")
}

fn arg(name: &str, type_oid: Oid, mode: ArgMode, default: Option<&str>) -> FuncArg {
    FuncArg {
        name: name.to_string(),
        type_oid,
        mode,
        default: default.map(|s| StoredExpr::new(s)),
    }
}

fn user_fn(oid: Oid, name: &str, args: Vec<FuncArg>) -> Function {
    Function {
        probin: None,
        oid,
        name: name.to_string(),
        namespace: 2200,
        owner: 10,
        kind: FuncKind::Function,
        language: LANG_SQL,
        args,
        ret: 23,
        retset: false,
        volatility: FuncVolatility::Volatile,
        strict: false,
        security_definer: false,
        leakproof: false,
        parallel: b'u',
        cost: 100.0,
        rows: 0.0,
        body: "select 1".to_string(),
        sql_body: None,
        extensions: Vec::new(),
        config: Vec::new(),
        acl: None,
        depends_on: Vec::new(),
        support: 0,
    }
}

#[test]
fn builtin_abs_int4_row() {
    let env = env_with(Vec::new());
    let abs = catalog_data::procs_named("abs")
        .find(|p| p.arg_types.len() == 1 && p.arg_types[0] == 23)
        .expect("abs(int4)");
    let rows = scan(&PgProc, &env, vec![(col("oid"), Datum::Oid(abs.oid))]);
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert!(matches!(r[col("proisstrict")], Datum::Bool(true)));
    assert!(matches!(r[col("provolatile")], Datum::Char(b'i')));
    assert!(matches!(r[col("prorettype")], Datum::Oid(23)));
    assert!(matches!(r[col("pronargs")], Datum::Int2(1)));
    assert!(matches!(r[col("proallargtypes")], Datum::Null));
    assert!(matches!(r[col("proargmodes")], Datum::Null));
}

#[test]
fn builtin_row_counts_match_tables() {
    let env = env_with(Vec::new());
    assert_eq!(scan(&PgProc, &env, Vec::new()).len(), catalog_data::PROCS.len());
    assert_eq!(scan(&PgAggregate, &env, Vec::new()).len(), catalog_data::AGGREGATES.len());
    assert_eq!(scan(&PgOperator, &env, Vec::new()).len(), catalog_data::OPERATORS.len());
    assert_eq!(scan(&PgCast, &env, Vec::new()).len(), catalog_data::CASTS.len());
    assert_eq!(scan(&PgLanguage, &env, Vec::new()).len(), builtin::LANGUAGES.len());
}

#[test]
fn pg_cast_source_filter_is_applied() {
    let env = env_with(Vec::new());
    let rows = scan(&PgCast, &env, vec![(1, Datum::Oid(23))]);
    assert!(rows.iter().all(|r| matches!(r[1], Datum::Oid(23))));
    assert_eq!(rows.len(), catalog_data::CASTS.iter().filter(|c| c.source == 23).count());
}

#[test]
fn user_function_defaults() {
    let f = user_fn(
        16384,
        "f",
        vec![arg("a", 23, ArgMode::In, None), arg("b", 25, ArgMode::In, Some("'x'::text"))],
    );
    let env = env_with(vec![f]);
    let rows = scan(&PgProc, &env, vec![(col("oid"), Datum::Oid(16384))]);
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert!(matches!(r[col("pronargs")], Datum::Int2(2)));
    assert!(matches!(r[col("pronargdefaults")], Datum::Int2(1)));
    assert!(matches!(&r[col("proargdefaults")], Datum::Text(s) if s == "'x'::text"));
    assert!(matches!(r[col("proallargtypes")], Datum::Null));
    assert!(matches!(r[col("proargmodes")], Datum::Null));
    assert!(matches!(r[col("prokind")], Datum::Char(b'f')));
    assert!(matches!(r[col("provolatile")], Datum::Char(b'v')));
}

#[test]
fn user_function_with_out_param_fills_all_arg_columns() {
    let f = user_fn(
        16385,
        "g",
        vec![arg("a", 23, ArgMode::In, None), arg("b", 23, ArgMode::Out, None)],
    );
    let env = env_with(vec![f]);
    let rows = scan(&PgProc, &env, vec![(col("oid"), Datum::Oid(16385))]);
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert!(!matches!(r[col("proallargtypes")], Datum::Null));
    assert!(!matches!(r[col("proargmodes")], Datum::Null));
    assert!(!matches!(r[col("proargnames")], Datum::Null));
    assert!(matches!(r[col("pronargs")], Datum::Int2(1)));
    assert!(matches!(r[col("proargdefaults")], Datum::Null));
}

#[test]
fn user_function_name_filter_excludes_others() {
    let env = env_with(vec![user_fn(16384, "f", Vec::new()), user_fn(16385, "h", Vec::new())]);
    let rows = scan(&PgProc, &env, vec![(col("proname"), Datum::Text("h".to_string()))]);
    let user_rows: Vec<&Row> = rows.iter().filter(|r| matches!(r[col("oid")], Datum::Oid(o) if o >= 16384)).collect();
    assert_eq!(user_rows.len(), 1);
    assert!(matches!(user_rows[0][col("oid")], Datum::Oid(16385)));
}

#[test]
fn pg_language_has_four_rows() {
    let env = env_with(Vec::new());
    assert_eq!(scan(&PgLanguage, &env, Vec::new()).len(), 4);
}

#[test]
fn pg_proc_builtin_probin_is_sorted_and_stream_stops_at_one() {
    let table = pgarbor_types::catalog_data::BUILTIN_PROBIN;
    assert!(table.windows(2).all(|w| w[0].0 < w[1].0));
    assert_eq!(builtin_probin(13644), Some("$libdir/plpgsql"));
    assert_eq!(builtin_probin(1), None);
    let env = env_with(Vec::new());
    let io = IoConfig::default();
    let ctx = ScanContext { env: &env, session: &NullSessionInfo, io_config: &io };
    let mut count = 0usize;
    PgProc
        .scan_stream(&ctx, &ScanRequest::all(), &mut |_| {
            count += 1;
            Ok(ControlFlow::Break(()))
        })
        .expect("stream");
    assert_eq!(count, 1);
}
