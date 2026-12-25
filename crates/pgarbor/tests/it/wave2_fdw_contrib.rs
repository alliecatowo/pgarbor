//! Integration tests for Wave 2 unit `2G-postgres-fdw-contrib`:
//! - `pgcrypto.builtin_crypto_enabled` SHOW before SET, `-c` validation, lowercase normalization
//! - `tablefunc` `crosstab` error messages & `normal_rand` without artificial 10M limit
//! - `dblink` / `connect.rs` conninfo syntax & port error messages matching PG 18.7
//! - `TABLESAMPLE system_rows(n)` / `system_time(ms)` binding against installed extensions
//! - `postgres_fdw` option validator, deparse, filter pushdown
//! - `bloom` options, PRNG signing, matching, `blhandler` 0A000
//! - `intagg` aggregate/enum helpers & internal-state 0A000
//! - `pg_stat_statements` auto-enable + recording from `run_stmt.rs`
//! - `prepared.rs` using `plancache.rs` dependency invalidation + SQL function analysis cache

use pgarbor::pg_stat_statements;
use pgarbor::types::SessionOptions;
use pgarbor::{Database, Session};
use pgarbor_types::contrib::{bloom, intagg};
use pgarbor_types::oids;
use pgarbor_types::Datum;

fn session(db: &Database, user: &str) -> Session {
    db.session("main", SessionOptions { user: user.into(), ..Default::default() }).expect("session")
}

#[test]
fn pgcrypto_guc_show_before_set_and_command_line_validation() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "postgres");

    // SHOW before SET returns default `"on"`.
    let out = s.simple_query("SHOW pgcrypto.builtin_crypto_enabled").expect("show");
    assert_eq!(out[0].result.rows(), &[vec![Datum::text("on")]]);

    // Case-insensitive valid values normalize to lowercase.
    s.simple_query("SET pgcrypto.builtin_crypto_enabled = 'FIPS'").expect("set fips");
    let out = s.simple_query("SHOW pgcrypto.builtin_crypto_enabled").expect("show fips");
    assert_eq!(out[0].result.rows(), &[vec![Datum::text("fips")]]);

    // Invalid values fail with 22023 + PG hint.
    let err = s.simple_query("SET pgcrypto.builtin_crypto_enabled = 'bogus'").expect_err("invalid");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "invalid value for parameter \"pgcrypto.builtin_crypto_enabled\": \"bogus\"");
    assert_eq!(err.hint.as_deref(), Some("Available values: on, off, fips."));

    // `-c` validation path rejects invalid values and accepts valid ones.
    let guc = pgarbor::guc::GucTable::new(true);
    let err = guc.apply_command_line("pgcrypto.builtin_crypto_enabled", "nope").expect_err("-c bogus");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.hint.as_deref(), Some("Available values: on, off, fips."));
    guc.apply_command_line("pgcrypto.builtin_crypto_enabled", "OFF").expect("-c off");
    assert_eq!(guc.show("pgcrypto.builtin_crypto_enabled").expect("show"), "off");
}

#[test]
fn dblink_conninfo_and_port_errors_match_pg187() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "postgres");
    s.simple_query("CREATE EXTENSION dblink").expect("ext");

    let bad = s.simple_query("SELECT dblink_connect('badconn')").expect_err("badconn");
    assert_eq!(bad.sqlstate.code(), "08001");
    assert_eq!(bad.message, "could not establish connection");
    assert_eq!(bad.detail.as_deref(), Some("missing \"=\" after \"badconn\" in connection info string"));

    let not_int = s.simple_query("SELECT dblink_connect('host=127.0.0.1 port=notaport')").expect_err("notaport");
    assert_eq!(not_int.sqlstate.code(), "08001");
    assert_eq!(not_int.detail.as_deref(), Some("invalid integer value \"notaport\" for connection option \"port\""));

    let zero = s.simple_query("SELECT dblink_connect('host=127.0.0.1 port=0')").expect_err("port 0");
    assert_eq!(zero.sqlstate.code(), "08001");
    assert_eq!(zero.detail.as_deref(), Some("invalid port number: \"0\""));
}

#[test]
fn tablesample_system_rows_and_time_bind_against_installed_extensions() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "postgres");
    s.simple_query("CREATE TABLE ts_t (id int)").expect("table");

    // Before extension is installed: 42704.
    let err = s.simple_query("SELECT * FROM ts_t TABLESAMPLE system_rows(5)").expect_err("missing ext");
    assert_eq!(err.sqlstate.code(), "42704");
    assert_eq!(err.message, "tablesample method system_rows does not exist");

    // After installing extensions: arg count is checked and valid calls return explicit 0A000 naming IR hook.
    s.simple_query("CREATE EXTENSION tsm_system_rows; CREATE EXTENSION tsm_system_time").expect("exts");
    let bad_args = s.simple_query("SELECT * FROM ts_t TABLESAMPLE system_rows(1, 2)").expect_err("arity");
    assert_eq!(bad_args.sqlstate.code(), "2202H");
    assert_eq!(bad_args.message, "tablesample method system_rows requires 1 argument, not 2");

    let unimpl_rows = s.simple_query("SELECT * FROM ts_t TABLESAMPLE system_rows(5)").expect_err("ir hook");
    assert_eq!(unimpl_rows.sqlstate.code(), "0A000");

    let unimpl_time = s.simple_query("SELECT * FROM ts_t TABLESAMPLE system_time(100)").expect_err("ir hook");
    assert_eq!(unimpl_time.sqlstate.code(), "0A000");
}

#[test]
fn bloom_and_intagg_helpers_and_explicit_hooks() {
    let opts = bloom::BloomOptions::parse(&[("length", "64"), ("col1", "3")]).expect("opts");
    assert_eq!(opts.bloom_length, 4);
    assert_eq!(opts.bit_size[0], 3);
    let mut sign = vec![0u16; opts.bloom_length];
    bloom::sign_value(&opts, &mut sign, 777, 0);
    assert!(bloom::signature_matches(&sign, &sign));

    let err = pgarbor_types::contrib::bloom::call("blhandler", &[]).err().expect("blhandler 0A000");
    assert_eq!(err.sqlstate.code(), "0A000");

    let mut state = Vec::new();
    intagg::int_agg_state(&mut state, Some(10));
    intagg::int_agg_state(&mut state, None);
    let arr_datum = intagg::int_agg_final_array(state);
    let arr = arr_datum.as_array().expect("int4[]");
    assert_eq!(arr.elem, oids::INT4);
    assert_eq!(intagg::int_array_enum(arr), vec![Datum::Int4(10), Datum::Null]);
}

#[test]
fn prepared_revalidation_and_sql_function_caching_work_cleanly() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "postgres");
    s.simple_query("CREATE TABLE pc_t (id int, val text); INSERT INTO pc_t VALUES (1, 'a')").expect("setup");
    s.simple_query("PREPARE pc_q(int) AS SELECT val FROM pc_t WHERE id = $1").expect("prepare");
    for _ in 0..6 {
        let out = s.simple_query("EXECUTE pc_q(1)").expect("exec");
        assert_eq!(out[0].result.rows(), &[vec![Datum::text("a")]]);
    }
    // Unrelated DDL preserves generic plan cleanly.
    s.simple_query("CREATE TABLE pc_other (x int)").expect("unrelated ddl");
    let out = s.simple_query("EXECUTE pc_q(1)").expect("exec after unrelated");
    assert_eq!(out[0].result.rows(), &[vec![Datum::text("a")]]);

    // SQL function calls exercise analysis caching cleanly.
    s.simple_query("CREATE FUNCTION sql_fn_add(a int, b int) RETURNS int LANGUAGE sql AS 'SELECT a + b'").expect("fn");
    assert_eq!(s.simple_query("SELECT sql_fn_add(2, 3)").expect("call1")[0].result.rows(), &[vec![Datum::Int4(5)]]);
    assert_eq!(s.simple_query("SELECT sql_fn_add(10, 20)").expect("call2")[0].result.rows(), &[vec![Datum::Int4(30)]]);
}

#[test]
fn pg_stat_statements_records_runs_when_enabled() {
    let store = pg_stat_statements::global();
    store.reset(0, 0, 0, false);
    store.set_enabled(true);

    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "postgres");
    s.simple_query("CREATE TABLE pgss_t (id int); INSERT INTO pgss_t VALUES (1), (2); SELECT id FROM pgss_t").expect("run");

    let rows = store.entries(true, 10, true);
    assert!(rows.iter().any(|r| r.calls >= 1), "expected recorded calls in pg_stat_statements");
    store.set_enabled(false);
    store.reset(0, 0, 0, false);
}
