//! Unit tests for `ddl_alter_other`.

use super::rel::{default_max, default_min, note_option, num_expr, parse_bigint};
use super::rel_kind_plural;
use pgarbor_catalog::model::RelKind;
use pgarbor_common::SqlState;
use pgarbor_types::oids;
use sqlparser::ast::{Expr, UnaryOperator, Value, ValueWithSpan};


    /// Text of a numeric literal, optionally with a leading minus sign.
    fn number_text(e: &Expr) -> Option<String> {
        match e {
            Expr::Value(ValueWithSpan { value: Value::Number(n, _), .. }) => Some(n.clone()),
            Expr::UnaryOp { op: UnaryOperator::Minus, expr } => match expr.as_ref() {
                Expr::Value(ValueWithSpan { value: Value::Number(n, _), .. }) => Some(format!("-{n}")),
                _ => None,
            },
            _ => None,
        }
    }

    #[test]
    fn sequence_defaults_follow_init_params() {
        assert_eq!(default_min(oids::INT4, 1), 1);
        assert_eq!(default_min(oids::INT4, -1), i32::MIN as i64);
        assert_eq!(default_max(oids::INT2, 1), 32767);
        assert_eq!(default_max(oids::INT8, -1), -1);
        assert_eq!(default_max(oids::INT8, 1), i64::MAX);
    }

    #[test]
    fn rel_kind_words_match_pg_errdetail() {
        assert_eq!(rel_kind_plural(&RelKind::MatView), "materialized views");
        assert_eq!(rel_kind_plural(&RelKind::Toast), "TOAST tables");
    }

    #[test]
    fn signed_numbers_keep_their_sign() {
        let neg = Expr::UnaryOp { op: UnaryOperator::Minus, expr: Box::new(num_expr("5")) };
        assert_eq!(number_text(&neg).as_deref(), Some("-5"));
        assert_eq!(number_text(&num_expr("9223372036854775807")).as_deref(), Some("9223372036854775807"));
    }

    #[test]
    fn duplicate_options_are_rejected() {
        let mut seen: Vec<&'static str> = Vec::new();
        assert!(note_option(&mut seen, "cache").is_ok());
        assert!(note_option(&mut seen, "cache").is_err());
        assert!(note_option(&mut seen, "cycle").is_ok());
    }

    #[test]
    fn restart_value_out_of_bigint_range_is_rejected() {
        assert_eq!(parse_bigint("-7").ok(), Some(-7));
        assert!(parse_bigint("99999999999999999999").is_err());
    }

    #[test]
    fn alter_database_and_role_set_time_zone_interval_warns_and_clamps() {
        use crate::binder::context::{BindContext, BindSession};
        use pgarbor_common::Severity;
        use pgarbor_types::context::IoConfig;

        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        for sql in [
            "ALTER DATABASE postgres SET TIME ZONE INTERVAL(40000) '01:00'",
            "ALTER ROLE postgres SET TIME ZONE INTERVAL(40000) '01:00'",
        ] {
            let raw = crate::parse_one(sql).expect("parses");
            let out = crate::bind(&raw, &ctx).expect("binds");
            assert_eq!(out.notices.len(), 1, "{sql}");
            assert_eq!(out.notices[0].severity, Severity::Warning, "{sql}");
            assert_eq!(out.notices[0].sqlstate, SqlState::INVALID_PARAMETER_VALUE, "{sql}");
            assert_eq!(out.notices[0].message, "INTERVAL(40000) precision reduced to maximum allowed, 6", "{sql}");
        }
    }
