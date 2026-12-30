use super::*;
use crate::ir::BoundStatement;
use sqlparser::ast::{DataType, Ident, ObjectName, ObjectNamePart};

fn bind_with_env(sql: &str) -> Result<BoundStatement> {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = crate::binder::BindContext {
        env: &env,
        session: crate::binder::BindSession { database: "postgres".to_string() },
        io_config: pgarbor_types::context::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let stmt = crate::parse_one(sql)?;
    Ok(crate::bind(&stmt, &ctx)?.statement)
}

#[test]
fn alter_extension_rejects_non_member_object_kinds_with_42p17() {
    for target in [
        "DATABASE postgres",
        "DATABASE no_such_db",
        "EXTENSION plpgsql",
        "EXTENSION no_such_ext",
        "INDEX i_ext",
        "PUBLICATION p_ext",
        "ROLE postgres",
        "ROLE no_such_role",
        "STATISTICS s_ext",
        "SUBSCRIPTION sub_ext",
        "TABLESPACE pg_default",
    ] {
        for (ext, op) in [("plpgsql", "ADD"), ("plpgsql", "DROP"), ("no_such_ext", "ADD")] {
            let sql = format!("ALTER EXTENSION {ext} {op} {target}");
            let err = bind_with_env(&sql).expect_err(&sql);
            assert_eq!(err.sqlstate, SqlState::INVALID_OBJECT_DEFINITION, "{sql}");
            assert_eq!(err.message, "cannot add an object of this type to an extension", "{sql}");
        }
    }
}

#[test]
fn alter_extension_rejects_policy_with_42601() {
    for op in ["ADD", "DROP"] {
        let sql = format!("ALTER EXTENSION plpgsql {op} POLICY p ON t");
        let err = crate::parse_one(&sql).expect_err(&sql);
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR, "{sql}");
        assert!(err.message.contains("POLICY"), "{sql}: {}", err.message);
    }
}

#[test]
fn alter_extension_resolves_named_and_transform_members() {
    for sql in [
        "ALTER EXTENSION plpgsql ADD ACCESS METHOD btree",
        "ALTER EXTENSION plpgsql ADD TEXT SEARCH DICTIONARY simple",
        "ALTER EXTENSION plpgsql ADD TEXT SEARCH CONFIGURATION simple",
        "ALTER EXTENSION plpgsql ADD TEXT SEARCH PARSER pg_catalog.default",
        "ALTER EXTENSION plpgsql ADD TEXT SEARCH TEMPLATE simple",
        "ALTER EXTENSION plpgsql ADD LANGUAGE sql",
        "ALTER EXTENSION plpgsql DROP LANGUAGE sql",
    ] {
        let stmt = bind_with_env(sql).expect(sql);
        assert!(
            matches!(stmt, BoundStatement::Ext(ext) if matches!(*ext, ExtDdl::AlterExtensionMember { object: ExtObjRef::Address(_), .. })),
            "expected Address for {sql}"
        );
    }

    for (sql, want_code) in [
        ("ALTER EXTENSION plpgsql ADD ACCESS METHOD no_am", SqlState::UNDEFINED_OBJECT),
        ("ALTER EXTENSION plpgsql ADD TEXT SEARCH DICTIONARY no_tsd", SqlState::UNDEFINED_OBJECT),
        ("ALTER EXTENSION plpgsql ADD TEXT SEARCH CONFIGURATION no_tsc", SqlState::UNDEFINED_OBJECT),
        ("ALTER EXTENSION plpgsql ADD TEXT SEARCH PARSER no_tsp", SqlState::UNDEFINED_OBJECT),
        ("ALTER EXTENSION plpgsql ADD TEXT SEARCH TEMPLATE no_tst", SqlState::UNDEFINED_OBJECT),
        ("ALTER EXTENSION plpgsql ADD LANGUAGE no_lang", SqlState::UNDEFINED_OBJECT),
        ("ALTER EXTENSION plpgsql ADD FOREIGN DATA WRAPPER no_fdw", SqlState::UNDEFINED_OBJECT),
        ("ALTER EXTENSION plpgsql ADD SERVER no_srv", SqlState::UNDEFINED_OBJECT),
    ] {
        let stmt = bind_with_env(sql).expect(sql);
        match stmt {
            BoundStatement::Ext(ext) => match *ext {
                ExtDdl::AlterExtensionMember { object: ExtObjRef::Unresolved(err), .. } => {
                    assert_eq!(err.sqlstate, want_code, "{sql}: {}", err.message);
                }
                other => panic!("expected deferred Unresolved for {sql}, got {other:?}"),
            },
            other => panic!("expected Ext for {sql}, got {other:?}"),
        }
    }

    let stmt = bind_with_env("ALTER EXTENSION plpgsql ADD TRANSFORM FOR int LANGUAGE plpgsql").expect("transform member");
    assert!(matches!(
        stmt,
        BoundStatement::Ext(ext)
            if matches!(*ext, ExtDdl::AlterExtensionMember { object: ExtObjRef::Transform { ref language, .. }, .. } if language == "plpgsql")
    ));
}

#[test]
fn comment_on_transform_database_role_and_security_label_transform() {
    let stmt = bind_with_env("COMMENT ON TRANSFORM FOR int LANGUAGE plpgsql IS 'hello'").expect("comment transform");
    assert!(matches!(
        stmt,
        BoundStatement::Ext(ext)
            if matches!(*ext, ExtDdl::Comment { object: ExtObjRef::Transform { ref language, .. }, ref text } if language == "plpgsql" && text.as_deref() == Some("hello"))
    ));

    let stmt = bind_with_env("COMMENT ON DATABASE postgres IS 'hello db'").expect("comment db");
    assert!(matches!(stmt, BoundStatement::Comment { addr, ref text } if addr.class == ObjClass::Database && text.as_deref() == Some("hello db")));

    let stmt = bind_with_env("COMMENT ON ROLE postgres IS 'hello role'").expect("comment role");
    assert!(matches!(stmt, BoundStatement::Comment { addr, ref text } if addr.class == ObjClass::Role && text.as_deref() == Some("hello role")));

    // Exercise ExtStmt::Comment directly for Database/Role/Schema/Type/Relation fallback.
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let ctx = crate::binder::BindContext {
        env: &env,
        session: crate::binder::BindSession { database: "postgres".to_string() },
        io_config: pgarbor_types::context::IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = crate::source::SourceMap::new("");
    let mut b = Binder::new(&ctx, &src);
    for (object, want_class) in [
        (ObjectRef::Named { keyword: "DATABASE".into(), name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("postgres"))]) }, ObjClass::Database),
        (ObjectRef::Named { keyword: "ROLE".into(), name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("postgres"))]) }, ObjClass::Role),
        (ObjectRef::Schema(Ident::new("public")), ObjClass::Namespace),
        (ObjectRef::Type { keyword: "TYPE".into(), ty: DataType::Integer(None) }, ObjClass::Type),
    ] {
        let out = bind_ext(&mut b, &ExtStmt::Comment { object, text: Some("ok".into()) }).expect("direct ExtStmt::Comment");
        assert!(matches!(out, BoundStatement::Ext(ext) if matches!(*ext, ExtDdl::Comment { object: ExtObjRef::Address(addr), .. } if addr.class == want_class)));
    }

    // PG 18.7 rejects SECURITY LABEL ON TRANSFORM with 42601 (not in SecLabelStmt grammar).
    let err = crate::parse_one("SECURITY LABEL FOR dummy ON TRANSFORM FOR int LANGUAGE plpgsql IS 'lbl'").expect_err("seclabel transform");
    assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
    assert!(err.message.contains("TRANSFORM"), "{}", err.message);
}
