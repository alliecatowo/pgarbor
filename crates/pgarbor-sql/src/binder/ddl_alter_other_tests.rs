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

    #[test]
    fn alter_schema_rejects_non_pg_operations_with_42601() {
        use crate::binder::context::{BindContext, BindSession, Binder};
        use crate::source::SourceMap;
        use pgarbor_types::context::IoConfig;
        use sqlparser::ast::{AlterSchema, AlterSchemaOperation, Ident, ObjectName, ObjectNamePart, Statement, Value, ValueWithSpan};

        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = SourceMap::new("");
        let schema_name = ObjectName(vec![ObjectNamePart::Identifier(Ident::new("public"))]);
        let new_name = ObjectName(vec![ObjectNamePart::Identifier(Ident::new("renamed"))]);

        let cases = [
            (
                "SET DEFAULT COLLATE",
                vec![AlterSchemaOperation::SetDefaultCollate {
                    collate: Expr::Value(ValueWithSpan::from(Value::SingleQuotedString("C".to_string()))),
                }],
                "syntax error at or near \"SET\"",
            ),
            (
                "ADD REPLICA",
                vec![AlterSchemaOperation::AddReplica { replica: Ident::new("r1"), options: None }],
                "syntax error at or near \"ADD\"",
            ),
            (
                "DROP REPLICA",
                vec![AlterSchemaOperation::DropReplica { replica: Ident::new("r1") }],
                "syntax error at or near \"DROP\"",
            ),
            (
                "SET OPTIONS",
                vec![AlterSchemaOperation::SetOptionsParens { options: Vec::new() }],
                "syntax error at or near \"SET\"",
            ),
            (
                "multi-action",
                vec![
                    AlterSchemaOperation::Rename { name: new_name.clone() },
                    AlterSchemaOperation::Rename { name: new_name },
                ],
                "syntax error at or near \"RENAME\"",
            ),
        ];

        for (label, operations, want_msg) in cases {
            let stmt = Statement::AlterSchema(AlterSchema {
                name: schema_name.clone(),
                if_exists: false,
                operations,
            });
            let mut binder = Binder::new(&ctx, &src);
            let err = super::bind_alter_schema(&mut binder, &stmt).expect_err(label);
            assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR, "{label}: {err:?}");
            assert_eq!(err.message, want_msg, "{label}: {err:?}");
        }

        for sql in [
            "ALTER SCHEMA public SET DEFAULT COLLATE 'C'",
            "ALTER SCHEMA public ADD REPLICA r1",
            "ALTER SCHEMA public DROP REPLICA r1",
            "ALTER SCHEMA public SET OPTIONS (a = 1)",
        ] {
            let err = crate::parse_one(sql).expect_err(sql);
            assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR, "{sql}: {err:?}");
        }
    }

    #[test]
    fn alter_role_and_user_reject_non_pg_clauses_with_42601() {
        use crate::binder::context::{BindContext, BindSession, Binder};
        use crate::source::SourceMap;
        use pgarbor_types::context::IoConfig;
        use sqlparser::ast::helpers::key_value_options::{KeyValueOptions, KeyValueOptionsDelimiter};
        use sqlparser::ast::{
            AlterRoleOperation, AlterUser, AlterUserAddRoleDelegation, AlterUserModifyMfaMethod,
            AlterUserPassword, AlterUserRemoveRoleDelegation, Ident, MfaMethodKind, Statement,
            UserPolicyKind,
        };

        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = SourceMap::new("");

        let role_cases = [
            (
                "ADD MEMBER",
                AlterRoleOperation::AddMember { member_name: Ident::new("postgres") },
                "syntax error at or near \"ADD\"",
            ),
            (
                "DROP MEMBER",
                AlterRoleOperation::DropMember { member_name: Ident::new("postgres") },
                "syntax error at or near \"DROP\"",
            ),
        ];
        for (label, operation, want_msg) in role_cases {
            let stmt = Statement::AlterRole { name: Ident::new("postgres"), operation };
            let mut binder = Binder::new(&ctx, &src);
            let err = super::bind_alter_role(&mut binder, &stmt).expect_err(label);
            assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR, "{label}: {err:?}");
            assert_eq!(err.message, want_msg, "{label}: {err:?}");
        }

        let base_au = || AlterUser {
            name: Ident::new("postgres"),
            if_exists: false,
            rename_to: None,
            password: None,
            reset_password: false,
            abort_all_queries: false,
            enroll_mfa: false,
            add_role_delegation: None,
            remove_role_delegation: None,
            set_default_mfa_method: None,
            remove_mfa_method: None,
            modify_mfa_method: None,
            add_mfa_method_otp: None,
            set_policy: None,
            unset_policy: None,
            set_tag: KeyValueOptions { options: Vec::new(), delimiter: KeyValueOptionsDelimiter::Comma },
            unset_tag: Vec::new(),
            set_props: KeyValueOptions { options: Vec::new(), delimiter: KeyValueOptionsDelimiter::Comma },
            unset_props: Vec::new(),
        };

        let mut rename_pw = base_au();
        rename_pw.rename_to = Some(Ident::new("other"));
        rename_pw.password = Some(AlterUserPassword { encrypted: false, password: Some("x".to_string()) });
        let mut reset_pw = base_au();
        reset_pw.reset_password = true;
        let mut abort = base_au();
        abort.abort_all_queries = true;
        let mut enroll = base_au();
        enroll.enroll_mfa = true;
        let mut add_del = base_au();
        add_del.add_role_delegation = Some(AlterUserAddRoleDelegation {
            role: Ident::new("r1"),
            integration: Ident::new("i1"),
        });
        let mut rem_del = base_au();
        rem_del.remove_role_delegation = Some(AlterUserRemoveRoleDelegation {
            role: Some(Ident::new("r1")),
            integration: Ident::new("i1"),
        });
        let mut set_mfa = base_au();
        set_mfa.set_default_mfa_method = Some(MfaMethodKind::PassKey);
        let mut unset_pol = base_au();
        unset_pol.unset_policy = Some(UserPolicyKind::Password);
        let mut mod_mfa = base_au();
        mod_mfa.modify_mfa_method = Some(AlterUserModifyMfaMethod {
            method: MfaMethodKind::Totp,
            comment: "c".to_string(),
        });

        let user_cases = [
            ("RENAME TO + PASSWORD", rename_pw, "syntax error at or near \"PASSWORD\""),
            ("RESET PASSWORD", reset_pw, "syntax error at or near \"RESET\""),
            ("ABORT ALL QUERIES", abort, "syntax error at or near \"ABORT\""),
            ("ENROLL MFA", enroll, "syntax error at or near \"ENROLL\""),
            ("ADD ROLE DELEGATION", add_del, "syntax error at or near \"ADD\""),
            ("REMOVE ROLE DELEGATION", rem_del, "syntax error at or near \"REMOVE\""),
            ("SET DEFAULT MFA METHOD", set_mfa, "syntax error at or near \"SET\""),
            ("UNSET POLICY", unset_pol, "syntax error at or near \"UNSET\""),
            ("MODIFY MFA METHOD", mod_mfa, "syntax error at or near \"MODIFY\""),
        ];
        for (label, au, want_msg) in user_cases {
            let stmt = Statement::AlterUser(au);
            let mut binder = Binder::new(&ctx, &src);
            let err = super::bind_alter_role(&mut binder, &stmt).expect_err(label);
            assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR, "{label}: {err:?}");
            assert_eq!(err.message, want_msg, "{label}: {err:?}");
        }
    }
