use super::*;

#[test]
fn checkpoint_and_trailing_tokens() {
    assert_eq!(ok("CHECKPOINT"), ExtraStatement::Checkpoint);
    let e = err("CHECKPOINT x");
    assert_eq!(e.message, "syntax error at or near \"x\"");
    assert_eq!(e.position, Some(12));
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
}

#[test]
fn set_constraints_forms() {
    assert_eq!(
        ok("SET CONSTRAINTS ALL DEFERRED"),
        ExtraStatement::SetConstraints { names: None, deferred: true }
    );
    assert_eq!(
        ok("SET CONSTRAINTS a.b, c IMMEDIATE"),
        ExtraStatement::SetConstraints { names: Some(vec![name(&["a", "b"]), name(&["c"])]), deferred: false }
    );
    let e = err("SET CONSTRAINTS a");
    assert_eq!(e.message, "syntax error at end of input");
    assert_eq!(e.position, Some(18));
}

#[test]
fn maintenance_option_lists_and_routine_comment_args() {
    let maintenance = |sql: &str| match ok(sql) {
        ExtraStatement::Maintenance { vacuum, options, targets } => (vacuum, options, targets),
        other => panic!("{sql} parses as {other:?}"),
    };
    let (vacuum, options, targets) = maintenance("VACUUM (ANALYZE, verbose off) vst (v, w), ONLY s.p, q *");
    assert!(vacuum);
    let shown: Vec<(&str, Option<&str>)> = options.iter().map(|o| (o.name.as_str(), o.value.as_deref())).collect();
    assert_eq!(shown, vec![("ANALYZE", None), ("VERBOSE", Some("off"))]);
    let target = |table, only, columns| MaintenanceTarget { table, only, columns };
    assert_eq!(
        targets,
        vec![
            target(name(&["vst"]), false, vec![ident("v"), ident("w")]),
            target(name(&["s", "p"]), true, vec![]),
            target(name(&["q"]), false, vec![]),
        ]
    );
    let (vacuum, options, targets) = maintenance("analyse verbose");
    assert_eq!((vacuum, options.len(), targets.len()), (false, 1, 0));
    // The legacy keywords have a fixed order.
    assert_eq!(maintenance("VACUUM FULL FREEZE ANALYZE t").1.len(), 3);
    assert_eq!(err("VACUUM ANALYZE FULL t").position, Some(16));
    assert_eq!(err("VACUUM SORT ONLY t").position, Some(13));

    let ExtraStatement::CommentRoutine { kind, args, comment, .. } =
        ok("COMMENT ON ROUTINE cmt(x int, OUT text) IS NULL")
    else {
        panic!("COMMENT ON ROUTINE parses");
    };
    assert_eq!(kind, RoutineKind::Routine);
    assert_eq!(args.map(|a| a.len()), Some(2));
    assert_eq!(comment, None);
    assert!(matches!(ok("COMMENT ON FUNCTION f IS 'x'"), ExtraStatement::CommentRoutine { args: None, .. }));
    assert!(matches!(
        ok("COMMENT ON FUNCTION f() IS 'x'"),
        ExtraStatement::CommentRoutine { args: Some(ref a), .. } if a.is_empty()
    ));
}

#[test]
fn comment_on_constraint_forms() {
    let ExtraStatement::CommentConstraint { domain, comment, .. } = ok("COMMENT ON CONSTRAINT c ON t IS 'x'")
    else {
        panic!("COMMENT ON CONSTRAINT parses");
    };
    assert!(!domain);
    assert_eq!(comment.as_deref(), Some("x"));
    assert!(matches!(
        ok("COMMENT ON CONSTRAINT c ON DOMAIN d IS NULL"),
        ExtraStatement::CommentConstraint { domain: true, comment: None, .. }
    ));
    let e = err("COMMENT ON CONSTRAINT c t IS 'x'");
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
}

#[test]
fn do_forms() {
    assert_eq!(
        ok("DO $$ begin end $$ LANGUAGE plpgsql"),
        ExtraStatement::Do { language: Some(ident("plpgsql")), code: " begin end ".into() }
    );
    assert_eq!(
        ok("DO LANGUAGE plpgsql 'x'"),
        ExtraStatement::Do { language: Some(ident("plpgsql")), code: "x".into() }
    );
    assert_eq!(ok("DO 'x'"), ExtraStatement::Do { language: None, code: "x".into() });
    let e = err("DO LANGUAGE plpgsql");
    assert_eq!(e.message, "no inline code specified");
    assert_eq!(e.position, None);
    let e = err("DO 'a' 'b'");
    assert_eq!(e.message, "conflicting or redundant options");
    assert_eq!(e.position, Some(8));
    let e = err("DO");
    assert_eq!(e.message, "syntax error at end of input");
    assert_eq!(e.position, Some(3));
}

#[test]
fn drop_database_options() {
    let force = |sql: &str| match ok(sql) {
        ExtraStatement::DropDatabase { force, .. } => force,
        other => panic!("unexpected {other:?}"),
    };
    assert!(!force("DROP DATABASE d"));
    assert!(force("DROP DATABASE IF EXISTS d WITH (FORCE)"));
    assert!(force("DROP DATABASE d (force, force)"));
}

#[test]
fn drop_and_reassign_owned() {
    assert_eq!(
        ok("DROP OWNED BY a, CURRENT_USER CASCADE"),
        ExtraStatement::DropOwned { roles: vec![ident("a"), ident("CURRENT_USER")], cascade: true }
    );
    assert_eq!(
        ok("DROP OWNED BY a"),
        ExtraStatement::DropOwned { roles: vec![ident("a")], cascade: false }
    );
    assert_eq!(
        ok("REASSIGN OWNED BY a TO b"),
        ExtraStatement::ReassignOwned { old_roles: vec![ident("a")], new_role: ident("b") }
    );
}

#[test]
fn alter_sequence_options_in_order() {
    assert_eq!(
        ok("ALTER SEQUENCE IF EXISTS s RESTART WITH 5 OWNED BY t.c"),
        ExtraStatement::AlterSequence {
            if_exists: true,
            name: name(&["s"]),
            action: AlterSequenceAction::Options(vec![
                SequenceOptionAst::Restart(Some("5".into())),
                SequenceOptionAst::OwnedBy(Some(name(&["t", "c"]))),
            ]),
        }
    );
    assert_eq!(
        ok("ALTER SEQUENCE s INCREMENT BY -5 MINVALUE - 100 NO MAXVALUE NO CYCLE CACHE 3"),
        ExtraStatement::AlterSequence {
            if_exists: false,
            name: name(&["s"]),
            action: AlterSequenceAction::Options(vec![
                SequenceOptionAst::IncrementBy("-5".into()),
                SequenceOptionAst::MinValue(Some("-100".into())),
                SequenceOptionAst::MaxValue(None),
                SequenceOptionAst::Cycle(false),
                SequenceOptionAst::Cache("3".into()),
            ]),
        }
    );
    assert_eq!(
        ok("ALTER SEQUENCE s START 7 RESTART"),
        ExtraStatement::AlterSequence {
            if_exists: false,
            name: name(&["s"]),
            action: AlterSequenceAction::Options(vec![
                SequenceOptionAst::StartWith("7".into()),
                SequenceOptionAst::Restart(None),
            ]),
        }
    );
    assert_eq!(
        ok("ALTER SEQUENCE s OWNED BY NONE"),
        ExtraStatement::AlterSequence {
            if_exists: false,
            name: name(&["s"]),
            action: AlterSequenceAction::Options(vec![SequenceOptionAst::OwnedBy(None)]),
        }
    );
    assert_eq!(
        ok("ALTER SEQUENCE s SET UNLOGGED"),
        ExtraStatement::AlterSequence {
            if_exists: false,
            name: name(&["s"]),
            action: AlterSequenceAction::SetLogged(false),
        }
    );
    assert_eq!(
        ok("ALTER SEQUENCE s RENAME TO t"),
        ExtraStatement::AlterSequence {
            if_exists: false,
            name: name(&["s"]),
            action: AlterSequenceAction::RenameTo(ident("t")),
        }
    );
    // "ALTER SEQUENCE s" is 16 characters; end of input is position 17.
    let e = err("ALTER SEQUENCE s");
    assert_eq!(e.message, "syntax error at end of input");
    assert_eq!(e.position, Some(17));
}

#[test]
fn transaction_modes_with_deferrable() {
    match ok("BEGIN ISOLATION LEVEL SERIALIZABLE, READ ONLY NOT DEFERRABLE") {
        ExtraStatement::TransactionModes { kind, isolation, read_only, deferrable } => {
            assert_eq!(kind, TxnCommandKind::Begin);
            assert_eq!(isolation, Some(crate::ir::IsolationLevel::Serializable));
            assert_eq!(read_only, Some(true));
            assert_eq!(deferrable, Some(false));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn alter_domain_forms() {
    // PG: a domain CHECK cannot be marked ENFORCED, and the error is at the attribute.
    let e = err("ALTER DOMAIN d ADD CONSTRAINT c CHECK (VALUE > 0) ENFORCED");
    assert_eq!(e.message, "CHECK constraints cannot be marked ENFORCED");
    assert_eq!(e.sqlstate.code(), "0A000");
    let e = err("ALTER DOMAIN d ADD CONSTRAINT c CHECK (VALUE > 0) NOT ENFORCED");
    assert_eq!(e.message, "CHECK constraints cannot be marked NOT ENFORCED");
    match ok("ALTER DOMAIN d ADD CONSTRAINT c CHECK (VALUE > 0) NOT VALID") {
        ExtraStatement::AlterDomain {
            name: n,
            action: AlterDomainAction::AddCheck { name: Some(c), expr: Expr::BinaryOp { .. }, not_valid: true },
        } => {
            assert_eq!(n, name(&["d"]));
            assert_eq!(c, ident("c"));
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(
        ok("ALTER DOMAIN d DROP CONSTRAINT IF EXISTS c CASCADE"),
        ExtraStatement::AlterDomain {
            name: name(&["d"]),
            action: AlterDomainAction::DropConstraint { name: ident("c"), if_exists: true, cascade: true },
        }
    );
    assert_eq!(
        ok("ALTER DOMAIN d SET NOT NULL"),
        ExtraStatement::AlterDomain { name: name(&["d"]), action: AlterDomainAction::SetNotNull }
    );
    assert_eq!(
        ok("ALTER DOMAIN d RENAME CONSTRAINT a TO b"),
        ExtraStatement::AlterDomain {
            name: name(&["d"]),
            action: AlterDomainAction::RenameConstraint { old: ident("a"), new: ident("b") },
        }
    );
}

#[test]
fn alter_database_forms() {
    assert_eq!(
        ok("ALTER DATABASE d WITH CONNECTION LIMIT -1 IS_TEMPLATE true"),
        ExtraStatement::AlterDatabase {
            name: ident("d"),
            action: AlterDatabaseAction::Options(vec![
                DatabaseOption { name: "connection_limit".into(), value: DatabaseOptionValue::Integer(-1), pos: Some(23) },
                DatabaseOption { name: "is_template".into(), value: DatabaseOptionValue::Text("true".into()), pos: Some(43) },
            ]),
        }
    );
    assert_eq!(
        ok("ALTER DATABASE d ALLOW_CONNECTIONS off"),
        ExtraStatement::AlterDatabase {
            name: ident("d"),
            action: AlterDatabaseAction::Options(vec![DatabaseOption {
                name: "allow_connections".into(),
                value: DatabaseOptionValue::Text("off".into()),
                pos: Some(18),
            }]),
        }
    );
    assert_eq!(
        ok("ALTER DATABASE d SET search_path TO a, B"),
        ExtraStatement::AlterDatabase {
            name: ident("d"),
            action: AlterDatabaseAction::Setting(RoutineSetting::Set {
                name: "search_path".into(),
                values: vec!["a".into(), "b".into()],
            }),
        }
    );
    assert_eq!(
        ok("ALTER DATABASE d RESET work_mem"),
        ExtraStatement::AlterDatabase {
            name: ident("d"),
            action: AlterDatabaseAction::Setting(RoutineSetting::Reset { name: "work_mem".into() }),
        }
    );
    assert_eq!(
        ok("ALTER DATABASE d SET timezone FROM CURRENT"),
        ExtraStatement::AlterDatabase {
            name: ident("d"),
            action: AlterDatabaseAction::Setting(RoutineSetting::FromCurrent { name: "timezone".into() }),
        }
    );
    assert_eq!(
        ok("ALTER DATABASE d RENAME TO e"),
        ExtraStatement::AlterDatabase { name: ident("d"), action: AlterDatabaseAction::RenameTo(ident("e")) }
    );
    // PG's option list may be empty.
    assert_eq!(ok("ALTER DATABASE d WITH"), ok("ALTER DATABASE d"));
    let role = |database: Option<&str>, change: RoutineSetting| ExtraStatement::AlterRoleSetting {
        name: ident("r"),
        database: database.map(ident),
        change,
    };
    let one = |name: &str, value: &str| RoutineSetting::Set { name: name.into(), values: vec![value.into()] };
    assert_eq!(ok("ALTER ROLE r SET ROLE Other"), role(None, one("role", "other")));
    assert_eq!(ok("ALTER USER r IN DATABASE d SET role = 'x'"), role(Some("d"), one("role", "x")));
    assert_eq!(ok("ALTER ROLE r SET SCHEMA 'q'"), role(None, one("search_path", "q")));
    assert_eq!(
        ok("ALTER ROLE r SET SESSION AUTHORIZATION DEFAULT"),
        role(None, RoutineSetting::Reset { name: "session_authorization".into() })
    );
    assert_eq!(ok("ALTER ROLE r IN DATABASE d RESET ALL"), role(Some("d"), RoutineSetting::ResetAll));
}

#[test]
fn alter_materialized_view_forms() {
    assert_eq!(
        ok("ALTER MATERIALIZED VIEW IF EXISTS v RENAME COLUMN a TO b"),
        ExtraStatement::AlterMaterializedView {
            if_exists: true,
            name: name(&["v"]),
            action: AlterMatViewAction::RenameColumn { old: ident("a"), new: ident("b") },
        }
    );
    assert_eq!(
        ok("ALTER MATERIALIZED VIEW v OWNER TO CURRENT_USER"),
        ExtraStatement::AlterMaterializedView {
            if_exists: false,
            name: name(&["v"]),
            action: AlterMatViewAction::OwnerTo(ident("CURRENT_USER")),
        }
    );
    assert_eq!(
        ok("ALTER MATERIALIZED VIEW v SET (fillfactor = 70)"),
        ExtraStatement::AlterMaterializedViewCmds {
            if_exists: false,
            name: name(&["v"]),
            cmds: vec![MatViewCmd::Options(RelOptionAction::SetOptions(vec!["fillfactor=70".into()]))],
        }
    );
    assert_eq!(
        ok("ALTER MATERIALIZED VIEW v SET ACCESS METHOD DEFAULT"),
        ExtraStatement::AlterMaterializedViewCmds {
            if_exists: false,
            name: name(&["v"]),
            cmds: vec![MatViewCmd::AccessMethod(None)],
        }
    );
    assert_eq!(
        ok("ALTER MATERIALIZED VIEW v CLUSTER ON i, ALTER COLUMN a SET STATISTICS -1, ALTER a SET COMPRESSION DEFAULT"),
        ExtraStatement::AlterMaterializedViewCmds {
            if_exists: false,
            name: name(&["v"]),
            cmds: vec![
                MatViewCmd::ClusterOn(Some(ident("i"))),
                MatViewCmd::Column { column: ident("a"), action: ColumnAttrAction::Statistics(-1) },
                MatViewCmd::Column {
                    column: ident("a"),
                    action: ColumnAttrAction::Compression(ident("default")),
                },
            ],
        }
    );
}

#[test]
fn alter_default_privileges_parses_every_clause() {
    for sql in [
        "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO GROUP readers",
        "ALTER DEFAULT PRIVILEGES REVOKE SELECT ON TABLES FROM GROUP readers",
    ] {
        assert!(matches!(ok(sql), ExtraStatement::AlterDefaultPrivileges(ref s)
            if s.grantees == vec![ident("readers")]));
    }
    for sql in [
        "ALTER DEFAULT PRIVILEGES FOR ROLE a FOR USER b GRANT SELECT ON TABLES TO r",
        "ALTER DEFAULT PRIVILEGES IN SCHEMA a IN SCHEMA b GRANT SELECT ON TABLES TO r",
    ] {
        assert_eq!(err(sql).message, "conflicting or redundant options");
    }

    assert!(matches!(
        ok("ALTER DEFAULT PRIVILEGES FOR ROLE a, b IN SCHEMA s GRANT ALL ON TABLES TO r WITH GRANT OPTION"),
        ExtraStatement::AlterDefaultPrivileges(ref s)
            if s.is_grant && s.with_grant_option && !s.grant_option_for && s.privileges.is_none()
                && s.for_roles.len() == 2 && s.schemas.len() == 1
                && s.object == DefaultAclObject::Tables && s.grantees.len() == 1 && !s.cascade
    ));
    assert!(matches!(
        ok("ALTER DEFAULT PRIVILEGES REVOKE GRANT OPTION FOR SELECT (a), usage ON ROUTINES FROM PUBLIC CASCADE"),
        ExtraStatement::AlterDefaultPrivileges(ref s)
            if !s.is_grant && s.grant_option_for && s.has_column_list && s.cascade
                && s.object == DefaultAclObject::Functions && s.privileges.as_ref().is_some_and(|p| p.len() == 2)
                && s.for_roles.is_empty() && s.schemas.is_empty()
    ));
    assert!(matches!(
        ok("ALTER DEFAULT PRIVILEGES GRANT SELECT ON LARGE OBJECTS TO PUBLIC"),
        ExtraStatement::AlterDefaultPrivileges(ref s) if s.object == DefaultAclObject::LargeObjects
    ));
    assert!(run("ALTER DEFAULT PRIVILEGES").is_err());
    assert!(run("ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLE TO PUBLIC").is_err());
    assert!(run("ALTER DEFAULT PRIVILEGES REVOKE SELECT ON TABLES FROM PUBLIC CASCADE RESTRICT").is_err());
    assert!(run("ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC CASCADE").is_err());
}

#[test]
fn security_label_grammar() {
    let provider = |sql: &str| match ok(sql) {
        ExtraStatement::Ext(crate::ext_stmt::ExtStmt::SecurityLabel { provider, .. }) => provider.map(|p| p.value),
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(provider("SECURITY LABEL ON TABLE t IS 'x'"), None);
    assert_eq!(provider("security label for 'p' on column s.t.c is null").as_deref(), Some("p"));
    for object in [
        "MATERIALIZED VIEW v", "FOREIGN DATA WRAPPER w", "EVENT TRIGGER e", "ACCESS METHOD m", "PROCEDURAL LANGUAGE l",
        "TEXT SEARCH PARSER p", "STATISTICS s", "LARGE OBJECT 12", "AGGREGATE a(*)", "FUNCTION f(int, text)",
        "ROLE r", "DATABASE d", "DOMAIN d", "TYPE t", "SCHEMA s", "COLLATION c", "CONVERSION c",
    ] {
        assert_eq!(provider(&format!("SECURITY LABEL ON {object} IS 'x'")), None);
    }
    for (sql, token) in [
        ("SECURITY LABEL ON OPERATOR +(int, int) IS 'x'", "OPERATOR"),
        ("SECURITY LABEL ON CAST (int AS text) IS 'x'", "CAST"),
        ("SECURITY LABEL ON TEXT SEARCH t IS 'x'", "t"),
        ("SECURITY LABEL ON TABLE t IS 5", "5"),
    ] {
        assert_eq!(err(sql).message, format!("syntax error at or near \"{token}\""), "{sql}");
    }
}

#[test]
fn unrouted_chunk_is_syntax_error_at_first_token() {
    let sql = "reindex_nothing x";
    let e = err(sql);
    assert_eq!(e.message, "syntax error at or near \"reindex_nothing\"");
    assert_eq!(e.position, Some(1));
}

#[test]
fn sequence_and_role_routing() {
    assert!(is_extra("create sequence s"));
    assert!(is_extra("create temp sequence s"));
    assert!(is_extra("create unlogged sequence s"));
    assert!(is_extra("create role r"));
    assert!(is_extra("create user u"));
    assert!(is_extra("create group g"));
    assert!(is_extra("alter role r login"));
    assert!(is_extra("alter user r with password 'x'"));
    assert!(is_extra("alter role r"));
    // Stored settings are read here too, so every value form PostgreSQL has is accepted.
    assert!(is_extra("alter role r set work_mem = '1MB'"));
    assert!(is_extra("alter role r reset all"));
    assert!(is_extra("alter role all in database d set a = 1"));
    assert!(is_extra("alter role r in database d set a = 1"));
    // Forms sqlparser still owns.
    assert!(!is_extra("alter role r rename to s"));
    assert!(!is_extra("create table t (a int)"));
    assert!(!is_extra("create unlogged table t (a int)"));
    // USER MAPPING is a foreign-data command, not a role.
    assert!(matches!(ok("create user mapping for u server s"), ExtraStatement::Ext(crate::ext_stmt::ExtStmt::Foreign(_))));
}

#[test]
fn create_sequence_options_any_order() {
    let ExtraStatement::CreateSequence { temporary, unlogged, if_not_exists, name: n, options } =
        ok("create sequence if not exists s.q cycle increment by -2 as int start 5 no minvalue owned by none restart")
    else {
        panic!("not a CREATE SEQUENCE");
    };
    assert!(!temporary && !unlogged && if_not_exists);
    assert_eq!(n, name(&["s", "q"]));
    assert_eq!(options.len(), 7);
    assert_eq!(options[0], SequenceOptionAst::Cycle(true));
    assert_eq!(options[1], SequenceOptionAst::IncrementBy("-2".into()));
    assert_eq!(options[3], SequenceOptionAst::StartWith("5".into()));
    assert_eq!(options[5], SequenceOptionAst::OwnedBy(None));
    assert_eq!(options[6], SequenceOptionAst::Restart(None));
    let e = err("create sequence s increment");
    assert_eq!(e.message, "syntax error at end of input");
    let e = err("create sequence s foo");
    assert_eq!(e.message, "syntax error at or near \"foo\"");
}

#[test]
fn role_options_parse_signed_and_unordered() {
    let ExtraStatement::CreateRole { kind, name: n, options } =
        ok("create user u with in role a, b connection limit -2 noinherit admin c password null sysid 3")
    else {
        panic!("not a CREATE ROLE");
    };
    assert_eq!(kind, RoleStmtKind::User);
    assert_eq!(n, ident("u"));
    let opts: Vec<RoleOptionAst> = options.into_iter().map(|i| i.option).collect();
    assert_eq!(
        opts,
        vec![
            RoleOptionAst::AddRoleTo(vec![ident("a"), ident("b")]),
            RoleOptionAst::ConnectionLimit(-2),
            RoleOptionAst::Inherit(false),
            RoleOptionAst::AdminMembers(vec![ident("c")]),
            RoleOptionAst::Password(None),
            RoleOptionAst::Sysid,
        ]
    );
    let ExtraStatement::AlterRole { name: n, options, drop_members: false } = ok("alter role r connection limit +7 nologin") else {
        panic!("not an ALTER ROLE");
    };
    assert_eq!(n, ident("r"));
    assert_eq!(options[0].option, RoleOptionAst::ConnectionLimit(7));
    assert_eq!(options[0].pos, Some(14));
    assert_eq!(options[1].option, RoleOptionAst::Login(false));
    // CREATE-only options are syntax errors in ALTER ROLE.
    assert_eq!(err("alter role r sysid 3").message, "syntax error at or near \"sysid\"");
    let e = err("alter role r connection limit 2147483648");
    assert_eq!(e.message, "syntax error at or near \"2147483648\"");
    let e = err("create role r bogus");
    assert_eq!(e.message, "unrecognized role option \"bogus\"");
    assert_eq!(e.position, Some(15));
}
