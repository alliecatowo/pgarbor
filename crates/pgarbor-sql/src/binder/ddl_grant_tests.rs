use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::source::SourceMap;
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

/// Parses and binds one GRANT/REVOKE against `env` (the builtin catalog; no DDL needed).
fn bind_sql(env: &CatalogEnv, sql: &str) -> Result<BoundStatement> {
    let parsed = Parser::parse_sql(&PostgreSqlDialect {}, sql)
        .map_err(|e| PgError::syntax(e.to_string(), None))?;
    let stmt = parsed.into_iter().next().ok_or_else(|| PgError::internal("no statement parsed"))?;
    let ctx = BindContext {
        env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&ctx, &src);
    bind_grant(&mut b, &stmt)
}

fn specs_of(stmt: BoundStatement) -> Vec<GrantSpec> {
    match stmt {
        BoundStatement::Grant { specs, .. } => specs,
        _ => Vec::new(),
    }
}

fn error_of(env: &CatalogEnv, sql: &str) -> PgError {
    match bind_sql(env, sql) {
        Ok(_) => PgError::internal("expected an error"),
        Err(e) => e,
    }
}

#[test]
fn grant_select_insert_on_two_objects_to_role_and_public() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let pg = env.role_oid("postgres")?;
    let stmt = bind_sql(&env, "grant select, insert on pg_class, pg_namespace to postgres, public")?;
    let specs = specs_of(stmt);
    assert_eq!(specs.len(), 2);
    for spec in &specs {
        assert_eq!(spec.grantees, vec![pg, 0]);
        assert_eq!(spec.privileges, PrivilegeSet::Bits(acl_mode::SELECT | acl_mode::INSERT));
        assert!(!spec.grant_option);
        assert_eq!(spec.grantor, pg);
        assert!(spec.columns.is_empty());
    }
    Ok(())
}

#[test]
fn grant_all_on_schema_with_grant_option() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let ns = env.namespace_oid("public")?;
    let specs = specs_of(bind_sql(&env, "grant all on schema public to postgres with grant option")?);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].privileges, PrivilegeSet::All);
    assert!(specs[0].grant_option);
    assert_eq!(specs[0].target, GrantTarget::Object(ObjectAddress::namespace(ns)));
    Ok(())
}

#[test]
fn grant_select_column_list_resolves_attnums() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let rel_oid = match env.lookup_class(None, "pg_class")? {
        Some(ClassRef::Relation(oid)) => oid,
        _ => return Err(PgError::internal("pg_class is not a relation")),
    };
    let rel = env.snapshot().relation(rel_oid).ok_or_else(|| PgError::internal("pg_class missing"))?;
    let relname = rel.column_by_name("relname").map(|c| c.attnum);
    let relnamespace = rel.column_by_name("relnamespace").map(|c| c.attnum);
    let (Some(relname), Some(relnamespace)) = (relname, relnamespace) else {
        return Err(PgError::internal("pg_class columns missing"));
    };
    let specs = specs_of(bind_sql(&env, "grant select (relname, relnamespace) on pg_class to postgres")?);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].columns, vec![relname, relnamespace]);
    assert_eq!(specs[0].privileges, PrivilegeSet::Bits(acl_mode::SELECT));
    Ok(())
}

/// [`error_of`] for statements only PGArbor's own front end parses.
fn extra_error_of(env: &CatalogEnv, sql: &str) -> PgError {
    let run = || -> Result<()> {
        let raw = crate::parser::parse_one(sql)?;
        let ctx = BindContext {
            env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        crate::binder::dispatch::bind_statement(&raw, &ctx)?;
        Ok(())
    };
    run().err().unwrap_or_else(|| PgError::internal("expected an error"))
}

#[test]
fn alter_default_privileges_validation_errors_match_pg() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let error_of = extra_error_of;
    let e = error_of(&env, "alter default privileges grant fooo on tables to postgres");
    assert_eq!(e.sqlstate.code(), "42601");
    assert_eq!(e.message, "unrecognized privilege type \"fooo\"");
    let e = error_of(&env, "alter default privileges grant execute on tables to postgres");
    assert_eq!(e.sqlstate.code(), "0LP01");
    assert_eq!(e.message, "invalid privilege type EXECUTE for relation");
    let e = error_of(&env, "alter default privileges grant select on tables to public with grant option");
    assert_eq!(e.sqlstate.code(), "0LP01");
    assert_eq!(e.message, "grant options can only be granted to roles");
    let e = error_of(&env, "alter default privileges grant select on tables to nobody_here");
    assert_eq!(e.sqlstate.code(), "42704");
    Ok(())
}

#[test]
fn truncate_on_schema_is_invalid_for_schema() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let e = error_of(&env, "grant truncate on schema public to postgres");
    assert_eq!(e.sqlstate.code(), "0LP01");
    assert_eq!(e.message, "invalid privilege type TRUNCATE for schema");
    Ok(())
}

#[test]
fn temporary_privilege_errors_use_temp_for_relation_and_schema() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    for sql in [
        "grant temporary on pg_class to postgres",
        "grant temporary on schema public to postgres",
    ] {
        let e = error_of(&env, sql);
        assert_eq!(e.sqlstate.code(), "0LP01");
        assert!(e.message.starts_with("invalid privilege type TEMP for "), "{}", e.message);
        assert!(!e.message.contains("TEMPORARY"));
    }
    Ok(())
}

#[test]
fn usage_on_table_is_invalid_for_table() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let e = error_of(&env, "grant usage on pg_class to postgres");
    assert_eq!(e.sqlstate.code(), "0LP01");
    assert_eq!(e.message, "invalid privilege type USAGE for table");
    Ok(())
}

#[test]
fn revoke_grant_option_for_select_cascade() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let stmt = bind_sql(&env, "revoke grant option for select on pg_class from postgres cascade")?;
    match &stmt {
        BoundStatement::Grant { revoke, .. } => assert!(*revoke),
        _ => return Err(PgError::internal("expected a REVOKE statement")),
    }
    let specs = specs_of(stmt);
    assert_eq!(specs.len(), 1);
    assert!(specs[0].grant_option);
    assert!(specs[0].cascade);
    assert_eq!(specs[0].privileges, PrivilegeSet::Bits(acl_mode::SELECT));
    Ok(())
}

#[test]
fn unknown_grantee_is_42704() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let e = error_of(&env, "grant select on pg_class to no_such_role_for_test");
    assert_eq!(e.sqlstate.code(), "42704");
    assert_eq!(e.message, "role \"no_such_role_for_test\" does not exist");
    Ok(())
}

#[test]
fn unknown_relation_is_42p01() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let e = error_of(&env, "grant select on no_such_table_for_test to postgres");
    assert_eq!(e.sqlstate.code(), "42P01");
    Ok(())
}

#[test]
fn current_user_keyword_grantee_is_the_current_user() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let specs = specs_of(bind_sql(&env, "grant select on pg_class to current_user")?);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].grantees, vec![env.current_user()]);
    Ok(())
}

#[test]
fn granted_by_unknown_role_is_42704() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let e = error_of(&env, "grant select on pg_class to postgres granted by no_such_grantor_for_test");
    assert_eq!(e.sqlstate.code(), "42704");
    Ok(())
}

#[test]
fn grant_and_revoke_select_sequence_system_columns() -> Result<()> {
    use pgarbor_catalog::ddl::spec::CreateSequenceSpec;
    let (mut kv, env) = testing::bootstrapped()?;
    let mut seq_oid = None;
    let (_, env) = testing::run(&mut kv, &env, |t| {
        seq_oid = t.create_sequence(&CreateSequenceSpec {
            namespace: pgarbor_catalog::builtin::PUBLIC_NAMESPACE,
            name: "s".into(),
            owner: 10,
            persistence: pgarbor_catalog::model::Persistence::Permanent,
            options: Default::default(),
            owned_by: None,
            if_not_exists: false,
        })?;
        Ok(())
    })?;
    let seq_oid = seq_oid.ok_or_else(|| PgError::internal("sequence not created"))?;

    let grant = specs_of(bind_sql(&env, "grant select (tableoid) on s to postgres")?);
    assert_eq!(grant.len(), 1);
    assert_eq!(grant[0].target, GrantTarget::Object(ObjectAddress::relation(seq_oid)));
    assert_eq!(grant[0].columns, vec![-6]);
    assert_eq!(grant[0].privileges, PrivilegeSet::Bits(acl_mode::SELECT));

    let revoke_stmt = bind_sql(&env, "revoke select (tableoid, cmax, xmax, cmin, xmin, ctid, last_value) on s from postgres")?;
    match &revoke_stmt {
        BoundStatement::Grant { revoke, .. } => assert!(*revoke),
        _ => return Err(PgError::internal("expected a REVOKE statement")),
    }
    let revoke = specs_of(revoke_stmt);
    assert_eq!(revoke.len(), 1);
    assert_eq!(revoke[0].columns, vec![-6, -5, -4, -3, -2, -1, 1]);

    let e = error_of(&env, "grant select (no_such_col) on s to postgres");
    assert_eq!(e.sqlstate.code(), "42703");
    Ok(())
}
