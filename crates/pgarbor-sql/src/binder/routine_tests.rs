use super::*;
use crate::binder::context::{BindContext, BindSession};
use pgarbor_common::Severity;
use pgarbor_types::context::IoConfig;

fn bind_sql(sql: &str) -> crate::binder::BindOutput {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let raw = crate::parse_one(sql).expect("parses");
    crate::bind(&raw, &ctx).expect("binds")
}

#[test]
fn create_function_set_time_zone_interval_warns_and_clamps() {
    let out = bind_sql(
        "CREATE FUNCTION public.f_tz_test() RETURNS int LANGUAGE sql SET TIME ZONE INTERVAL(40000) '01:00' AS 'SELECT 1'",
    );
    let BoundStatement::CreateFunction(cf) = out.statement else {
        panic!("expected CreateFunction");
    };
    assert_eq!(
        cf.config,
        vec![ConfigChange::Set { name: "timezone".into(), values: vec!["INTERVAL '01:00:00'".into()] }]
    );
    assert_eq!(out.notices.len(), 1);
    assert_eq!(out.notices[0].severity, Severity::Warning);
    assert_eq!(out.notices[0].sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(out.notices[0].message, "INTERVAL(40000) precision reduced to maximum allowed, 6");

    let ok = bind_sql(
        "CREATE FUNCTION public.f_tz_ok() RETURNS int LANGUAGE sql SET TIME ZONE INTERVAL(6) '01:00' AS 'SELECT 1'",
    );
    assert!(ok.notices.is_empty());

    let commented = bind_sql(
        "CREATE FUNCTION public.f_tz_c() RETURNS int LANGUAGE sql SET /*c*/ TIME ZONE INTERVAL ( 9 ) '01:00' AS 'SELECT 1'",
    );
    assert_eq!(commented.notices.len(), 1);
    assert_eq!(commented.notices[0].severity, Severity::Warning);
    assert_eq!(commented.notices[0].sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(commented.notices[0].message, "INTERVAL(9) precision reduced to maximum allowed, 6");

    let body_text = bind_sql(
        "CREATE FUNCTION public.f_tz_body() RETURNS text LANGUAGE sql SET TIME ZONE 'UTC' AS $$SELECT 'SET TIME ZONE INTERVAL(40000) ''01:00'''$$",
    );
    assert!(body_text.notices.is_empty());
}
