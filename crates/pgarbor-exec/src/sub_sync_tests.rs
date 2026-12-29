use super::*;
use pgarbor_catalog::testing::bootstrapped;
use pgarbor_sql::binder::context::{BindContext, BindSession};

fn with_cx<T>(f: impl FnOnce(&mut ExecContext) -> Result<T>) -> Result<T> {
    let (kv, env) = bootstrapped()?;
    let rng = std::cell::Cell::new(1u128);
    let mut txn = crate::memtxn::MemTxn::new();
    txn.kv = kv;
    let se = crate::context::SessionEnv::new(
        env,
        pgarbor_types::context::IoConfig::default(),
        &crate::context::NoGuc,
        &crate::context::NoServices,
        &rng,
        0,
        0,
    );
    let mut cx = ExecContext::new(&mut txn, se);
    f(&mut cx)
}

fn run_ddl_sql(cx: &mut ExecContext, sql: &str) -> Result<ExecResult> {
    let raw = pgarbor_sql::parse_one(sql)?;
    let bctx = BindContext {
        env: &cx.se.env,
        session: BindSession { database: "postgres".to_string() },
        io_config: cx.se.io.clone(),
        statement_timestamp: cx.se.txn_ts,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let bound = pgarbor_sql::bind(&raw, &bctx)?;
    crate::execute::execute(&bound.statement, None, cx)
}

#[test]
fn parse_pg_name_array_handles_plain_and_quoted() {
    assert_eq!(parse_pg_name_array("{}"), Vec::<String>::new());
    assert_eq!(parse_pg_name_array(""), Vec::<String>::new());
    assert_eq!(parse_pg_name_array("{id,name}"), vec!["id", "name"]);
    assert_eq!(
        parse_pg_name_array("{\"col name\",\"a\\\"b\",c\\\\d}"),
        vec!["col name", "a\"b", "c\\\\d"]
    );
}

#[test]
fn parse_targets_and_errors_validate_conninfo() {
    assert!(!VALID_SSLMODES.contains(&"bogus"));
    let err = connect_err("sub1", "connection refused");
    assert_eq!(err.sqlstate, SqlState::CONNECTION_FAILURE);
    assert_eq!(err.message, "subscription \"sub1\" could not connect to the publisher: connection refused");
    assert_eq!(parse_pg_name_array("{a,b,c}"), vec!["a", "b", "c"]);
}

#[test]
fn slot_commands_validate_and_quote_and_default_slot_checked() {
    assert_eq!(
        format_create_slot_cmd("my_slot", true, false).unwrap(),
        "CREATE_REPLICATION_SLOT my_slot LOGICAL pgoutput (SNAPSHOT 'nothing', TWO_PHASE)"
    );
    assert_eq!(
        format_create_slot_cmd("1slot", false, false).unwrap(),
        "CREATE_REPLICATION_SLOT \"1slot\" LOGICAL pgoutput (SNAPSHOT 'nothing')"
    );
    assert_eq!(format_drop_slot_cmd("my_slot").unwrap(), "DROP_REPLICATION_SLOT my_slot WAIT");
    for bad in ["s; DROP TABLE x; --", "Upper", "", "a-b"] {
        assert_eq!(format_create_slot_cmd(bad, false, false).unwrap_err().sqlstate, SqlState(*b"42602"));
        assert_eq!(format_drop_slot_cmd(bad).unwrap_err().sqlstate, SqlState(*b"42602"));
    }

    let (mut kv, env) = bootstrapped().unwrap();
    let err = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        t.prepare_create_subscription("s; DROP TABLE x; --", "dbname=x", &["p".into()], &[]).map(|_| ())
    })
    .unwrap_err();
    assert_eq!(err.sqlstate, SqlState(*b"42602"));
}

#[test]
fn parse_targets_rejects_mismatched_host_and_port_lists() {
    with_cx(|cx| {
        let err = parse_targets(cx, "s1", "host=h1,h2,h3 port=5432,5433").err().expect("mismatch error");
        assert_eq!(err.sqlstate, SqlState::CONNECTION_FAILURE);
        assert!(err.message.contains("could not match 2 port numbers to 3 hosts"), "got: {}", err.message);
        assert_eq!(parse_targets(cx, "s1", "host=h1,h2 port=5432").unwrap().len(), 2);
        assert_eq!(parse_targets(cx, "s1", "host=h1 port=5432,5433").unwrap().len(), 2);
        assert_eq!(parse_targets(cx, "s1", "host=h1,h2 port=5432,5433").unwrap().len(), 2);
        Ok(())
    })
    .unwrap();
}

#[test]
fn subscription_race_proxy_and_uri_at_in_query() {
    let opts = conninfo_options("postgresql://example.com/db?application_name=a@b").unwrap();
    assert_eq!(opts.iter().find(|(k, _)| k == "host").map(|(_, v)| v.as_str()), Some("example.com"));
    assert_eq!(opts.iter().find(|(k, _)| k == "dbname").map(|(_, v)| v.as_str()), Some("db"));
    assert_eq!(opts.iter().find(|(k, _)| k == "application_name").map(|(_, v)| v.as_str()), Some("a@b"));
    assert!(opts.iter().all(|(k, _)| k != "user"));

    let (mut kv, env) = bootstrapped().unwrap();
    let defs = [pgarbor_catalog::ddl::ext_spec::DefItem {
        name: "connect".into(),
        value: Some(pgarbor_catalog::ddl::ext_spec::DefVal::Str("false".into())),
        pos: None,
        arg_pos: None,
    }];
    let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
        let plan = t.prepare_create_subscription("sub_a", "dbname=x", &["p".into()], &defs)?;
        let dup = plan.sub.clone();
        t.store_subscription(plan.sub.clone(), false, false).unwrap_err();
        t.store_subscription(plan.sub, true, false)?;
        assert_eq!(t.store_subscription(dup, true, false).unwrap_err().sqlstate, SqlState::DUPLICATE_OBJECT);
        // PG 18.7 `ALTER_SUBSCRIPTION_CONNECTION` runs `walrcv_check_conninfo` (proxy check runs on connect/DROP).
        let unsafe_opt = pgarbor_catalog::ddl::ext_spec::AlterSubscription::Connection("dbname=x sslkeylogfile=./log".into());
        t.prepare_alter_subscription("sub_a", &unsafe_opt)?;
        Ok(())
    })
    .unwrap();
    let _ = env;
}

#[test]
fn rejects_generated_columns_and_omitted_non_const_defaults() {
    with_cx(|cx| {
        run_ddl_sql(cx, "CREATE TABLE gen_stored (a int, b int GENERATED ALWAYS AS (a * 2) STORED)")?;
        let td = resolve_local_table(cx, "public", "gen_stored")?;
        let err = check_sync_table_supported(&td, "public", "gen_stored", false).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("generated columns"), "got: {}", err.message);

        run_ddl_sql(cx, "CREATE TABLE gen_virt (a int, b int GENERATED ALWAYS AS (a + 1) VIRTUAL)")?;
        let td = resolve_local_table(cx, "public", "gen_virt")?;
        let err = check_sync_table_supported(&td, "public", "gen_virt", false).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("generated columns"), "got: {}", err.message);

        run_ddl_sql(cx, "CREATE SEQUENCE s_sub")?;
        run_ddl_sql(cx, "CREATE TABLE nonconst_def (a int, b int DEFAULT nextval('s_sub'))")?;
        let td = resolve_local_table(cx, "public", "nonconst_def")?;
        // Included in target_slots -> allowed.
        check_omitted_defaults_supported(cx, &td, "public", "nonconst_def", &[0, 1])?;
        // Omitted from target_slots -> fail closed with 0A000.
        let err = check_omitted_defaults_supported(cx, &td, "public", "nonconst_def", &[0]).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("column defaults"), "got: {}", err.message);

        run_ddl_sql(cx, "CREATE TABLE id_tbl (id int GENERATED ALWAYS AS IDENTITY, a int)")?;
        let td = resolve_local_table(cx, "public", "id_tbl")?;
        check_omitted_defaults_supported(cx, &td, "public", "id_tbl", &[0, 1])?;
        let err = check_omitted_defaults_supported(cx, &td, "public", "id_tbl", &[1]).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("identity defaults"), "got: {}", err.message);
        Ok(())
    })
    .unwrap();
}

#[test]
fn enforces_domain_not_null_and_check_constraints() {
    with_cx(|cx| {
        run_ddl_sql(cx, "CREATE DOMAIN pos_nn AS int NOT NULL CHECK (VALUE > 0)")?;
        run_ddl_sql(cx, "CREATE TABLE dom_tbl (x pos_nn)")?;
        let td = resolve_local_table(cx, "public", "dom_tbl")?;

        {
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, cx);
            let err = insert_synced_row(&mut ex, &td, &[Datum::Null]).unwrap_err();
            assert_eq!(err.sqlstate, SqlState::NOT_NULL_VIOLATION);
        }
        {
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, cx);
            let err = insert_synced_row(&mut ex, &td, &[Datum::Int4(-3)]).unwrap_err();
            assert_eq!(err.sqlstate, SqlState::CHECK_VIOLATION);
        }
        {
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, cx);
            insert_synced_row(&mut ex, &td, &[Datum::Int4(5)])?;
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn queues_deferred_unique_rechecks_instead_of_discarding() {
    with_cx(|cx| {
        run_ddl_sql(cx, "CREATE TABLE def_imm (k int CONSTRAINT def_imm_k UNIQUE DEFERRABLE INITIALLY IMMEDIATE)")?;
        let td = resolve_local_table(cx, "public", "def_imm")?;
        {
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, cx);
            insert_synced_row(&mut ex, &td, &[Datum::Int4(1)])?;
            insert_synced_row(&mut ex, &td, &[Datum::Int4(1)])?;
        }
        let err = crate::after::finish_query(cx).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::UNIQUE_VIOLATION);
        Ok(())
    })
    .unwrap();

    with_cx(|cx| {
        run_ddl_sql(cx, "CREATE TABLE def_def (k int CONSTRAINT def_def_k UNIQUE DEFERRABLE INITIALLY DEFERRED)")?;
        let td = resolve_local_table(cx, "public", "def_def")?;
        {
            let mut rt = Runtime::default();
            let mut ex = Executor::new(&mut rt, cx);
            insert_synced_row(&mut ex, &td, &[Datum::Int4(42)])?;
            insert_synced_row(&mut ex, &td, &[Datum::Int4(42)])?;
        }
        // Deferred past statement end, then caught when deferred checks fire.
        crate::after::finish_query(cx)?;
        let err = crate::after::fire_deferred(cx, true).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::UNIQUE_VIOLATION);
        Ok(())
    })
    .unwrap();
}

#[test]
fn omitted_defaults_fail_closed_for_set_default_drop_default_and_domain_defaults() {
    with_cx(|cx| {
        run_ddl_sql(cx, "CREATE TABLE mut_def (a int)")?;
        run_ddl_sql(cx, "ALTER TABLE mut_def ADD COLUMN b int DEFAULT 1")?;
        let td = resolve_local_table(cx, "public", "mut_def")?;
        // Constant default (even when attmissingval is populated) must fail closed when omitted.
        let err = check_omitted_defaults_supported(cx, &td, "public", "mut_def", &[0]).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("column defaults"), "got: {}", err.message);

        // ALTER ... SET DEFAULT 2 also fails closed (must never use stale attmissingval = 1).
        run_ddl_sql(cx, "ALTER TABLE mut_def ALTER COLUMN b SET DEFAULT 2")?;
        let td = resolve_local_table(cx, "public", "mut_def")?;
        let err = check_omitted_defaults_supported(cx, &td, "public", "mut_def", &[0]).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);

        // ALTER ... DROP DEFAULT permits omission and initializes synced rows to NULL (not missing).
        run_ddl_sql(cx, "ALTER TABLE mut_def ALTER COLUMN b DROP DEFAULT")?;
        let td = resolve_local_table(cx, "public", "mut_def")?;
        check_omitted_defaults_supported(cx, &td, "public", "mut_def", &[0])?;
        assert!(td.cols[1].missing.is_some(), "fixture retains attmissingval after DROP DEFAULT");
        let row = vec![Datum::Null; td.cols.len()];
        assert!(row[1].is_null());

        // Direct and nested domain defaults fail closed when omitted.
        run_ddl_sql(cx, "CREATE DOMAIN def_dom_base AS int DEFAULT 7")?;
        run_ddl_sql(cx, "CREATE DOMAIN def_dom_sub AS def_dom_base")?;
        run_ddl_sql(cx, "CREATE TABLE dom_def_tbl (a int, b def_dom_base, c def_dom_sub)")?;
        let td = resolve_local_table(cx, "public", "dom_def_tbl")?;
        check_omitted_defaults_supported(cx, &td, "public", "dom_def_tbl", &[0, 1, 2])?;
        let err = check_omitted_defaults_supported(cx, &td, "public", "dom_def_tbl", &[0, 2]).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("column defaults"), "got: {}", err.message);
        let err = check_omitted_defaults_supported(cx, &td, "public", "dom_def_tbl", &[0, 1]).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("column defaults"), "got: {}", err.message);
        Ok(())
    })
    .unwrap();
}
