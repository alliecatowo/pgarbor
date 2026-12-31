use super::*;
use crate::database::Database;
use crate::types::SessionOptions;

fn col(name: &str, oid: u32, table_oid: u32, attnum: i16) -> ColumnDesc {
    ColumnDesc {
        name: name.to_string(),
        type_id: TypeId { oid, typmod: -1 },
        table_oid,
        column_attnum: attnum,
    }
}

#[test]
fn column_infos_carry_type_len_and_table_attnum() {
    let (_, env) = pgarbor_catalog::testing::bootstrapped().expect("catalog bootstrap");
    let cols = vec![col("id", 23, 16384, 1), col("name", 25, 16384, 2), col("expr", 23, 0, 0)];
    let infos = columns_to_infos(&env, &cols).expect("column infos");
    assert_eq!(infos.len(), 3);
    assert_eq!(infos[0].name, "id");
    assert_eq!(infos[0].type_oid, 23);
    assert_eq!(infos[0].type_len, 4);
    assert_eq!(infos[0].table_oid, 16384);
    assert_eq!(infos[0].column_attnum, 1);
    assert_eq!(infos[1].type_len, -1);
    assert_eq!(infos[1].column_attnum, 2);
    assert_eq!(infos[2].table_oid, 0);
    assert_eq!(infos[2].column_attnum, 0);
    assert_eq!(infos[2].type_mod, -1);
}

#[test]
fn domain_columns_are_described_by_base_type_and_typmod() {
    // information_schema.sql_identifier (13312) is a domain over name; yes_or_no (13320) is a
    // domain over varchar(3), so its typmod is 3 + VARHDRSZ.
    let (_, env) = pgarbor_catalog::testing::bootstrapped().expect("catalog bootstrap");
    let cols = vec![col("schema_name", 13312, 13467, 2), col("is_nullable", 13320, 13381, 7)];
    let infos = columns_to_infos(&env, &cols).expect("column infos");
    assert_eq!(infos[0].type_oid, 19);
    assert_eq!(infos[0].type_mod, -1);
    assert_eq!(infos[1].type_oid, 1043);
    assert_eq!(infos[1].type_mod, 7);
}

#[test]
fn unknown_type_oid_is_internal_error() {
    let (_, env) = pgarbor_catalog::testing::bootstrapped().expect("catalog bootstrap");
    let err = columns_to_infos(&env, &[col("x", 4_000_000_000, 0, 0)]).unwrap_err();
    assert_eq!(err.sqlstate.code(), "XX000");
}

#[test]
fn statement_clock_is_after_2020_in_pg_epoch() {
    // 2020-01-01 in timestamptz microseconds since 2000-01-01.
    let now = now_pg_us().expect("clock");
    assert!(now > 631_152_000_000_000);
}

#[test]
fn refresh_env_without_transaction_fails_xx000() {
    let db = Database::in_memory().expect("in-memory database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let err = s.refresh_env().unwrap_err();
    assert_eq!(err.sqlstate.code(), "XX000");
}

#[test]
fn cached_guc_helpers_match_guc_derive_across_set_reset_and_defaults() {
    let db = Database::in_memory().expect("in-memory database");
    let s = db.session("main", SessionOptions::default()).expect("session");
    assert_eq!(cached_txn_defaults(&s.handle, &s.guc).unwrap(), guc_derive::txn_defaults(&s.guc).unwrap());
    assert_eq!(cached_io_config(&s.handle, &s.guc).unwrap(), guc_derive::io_config(&s.guc).unwrap());
    assert_eq!(cached_search_path(&s.handle, &s.guc).unwrap(), guc_derive::search_path(&s.guc).unwrap());
    assert_eq!(
        cached_transform_null_equals(&s.handle, &s.guc).unwrap(),
        guc_derive::transform_null_equals(&s.guc).unwrap()
    );
    assert_eq!(cached_static_env(&s.handle, &s.guc).unwrap(), derive_static_env(&s.guc).unwrap());
    assert_eq!(cached_plan_options(&s.handle, &s.guc).unwrap(), guc_derive::plan_options(&s.guc).unwrap());
    assert!(cached_track_counts(&s.handle, &s.guc));
    assert_eq!(
        cached_plpgsql_extra_checks(&s.handle, &s.guc),
        (
            guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_errors"),
            guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_warnings"),
        )
    );

    s.guc.set("default_transaction_isolation", &["serializable".into()], crate::guc::GucScope::Session).unwrap();
    s.guc.set("default_transaction_read_only", &["on".into()], crate::guc::GucScope::Session).unwrap();
    s.guc.set("DateStyle", &["SQL, DMY".into()], crate::guc::GucScope::Session).unwrap();
    s.guc.set("search_path", &["pg_catalog".into()], crate::guc::GucScope::Session).unwrap();
    s.guc.set("row_security", &["off".into()], crate::guc::GucScope::Session).unwrap();
    s.guc.set("enable_indexscan", &["off".into()], crate::guc::GucScope::Session).unwrap();
    s.guc.set("work_mem", &["16MB".into()], crate::guc::GucScope::Session).unwrap();
    s.guc.set("transform_null_equals", &["on".into()], crate::guc::GucScope::Session).unwrap();
    s.guc.set("track_counts", &["off".into()], crate::guc::GucScope::Session).unwrap();
    s.guc.set("plpgsql.extra_errors", &["shadowed_variables".into()], crate::guc::GucScope::Session).unwrap();
    s.guc.set("plpgsql.extra_warnings", &["strict_multi_assignment".into()], crate::guc::GucScope::Session).unwrap();

    assert_eq!(cached_txn_defaults(&s.handle, &s.guc).unwrap(), guc_derive::txn_defaults(&s.guc).unwrap());
    assert_eq!(cached_io_config(&s.handle, &s.guc).unwrap(), guc_derive::io_config(&s.guc).unwrap());
    assert_eq!(cached_search_path(&s.handle, &s.guc).unwrap(), guc_derive::search_path(&s.guc).unwrap());
    assert!(cached_transform_null_equals(&s.handle, &s.guc).unwrap());
    assert_eq!(cached_static_env(&s.handle, &s.guc).unwrap(), derive_static_env(&s.guc).unwrap());
    assert_eq!(cached_plan_options(&s.handle, &s.guc).unwrap(), guc_derive::plan_options(&s.guc).unwrap());
    assert!(!cached_track_counts(&s.handle, &s.guc));
    assert_eq!(
        cached_plpgsql_extra_checks(&s.handle, &s.guc),
        (
            guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_errors"),
            guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_warnings"),
        )
    );

    s.guc.reset_all().unwrap();
    assert_eq!(cached_txn_defaults(&s.handle, &s.guc).unwrap(), guc_derive::txn_defaults(&s.guc).unwrap());
    assert_eq!(cached_io_config(&s.handle, &s.guc).unwrap(), guc_derive::io_config(&s.guc).unwrap());
    assert_eq!(cached_search_path(&s.handle, &s.guc).unwrap(), guc_derive::search_path(&s.guc).unwrap());
    assert!(!cached_transform_null_equals(&s.handle, &s.guc).unwrap());
    assert_eq!(cached_static_env(&s.handle, &s.guc).unwrap(), derive_static_env(&s.guc).unwrap());
    assert_eq!(cached_plan_options(&s.handle, &s.guc).unwrap(), guc_derive::plan_options(&s.guc).unwrap());
    assert!(cached_track_counts(&s.handle, &s.guc));
    assert_eq!(
        cached_plpgsql_extra_checks(&s.handle, &s.guc),
        (
            guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_errors"),
            guc_derive::plpgsql_extra_checks(&s.guc, "plpgsql.extra_warnings"),
        )
    );
}
