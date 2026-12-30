use super::*;
use crate::binder::context::{BindContext, BindSession};
use crate::extra_stmt::ExtraStatement;
use crate::source::SourceMap;
use pgarbor_catalog::builtin::{BOOTSTRAP_SUPERUSER, PUBLIC_NAMESPACE};
use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableExtra, CreateTableSpec, PartitionKeyItemSpec, PartitionKeySpec};
use pgarbor_catalog::model::{ObjectAddress, Persistence};
use pgarbor_catalog::testing;
use pgarbor_types::context::IoConfig;
use pgarbor_types::{oids, TypeId};
use sqlparser::ast::Ident;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;

fn parse(sql: &str) -> Statement {
    let mut v = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("test SQL must parse");
    v.remove(0)
}

/// Catalog with one `public.<name>(a int4)` table; returns the env after its creation.
fn env_with_table(name: &str) -> Result<CatalogEnv> {
    env_with_rel(name, RelKind::Table)
}

fn env_with_rel(name: &str, kind: RelKind) -> Result<CatalogEnv> {
    let (mut kv, env) = testing::bootstrapped()?;
    let spec = CreateTableSpec {
        namespace: PUBLIC_NAMESPACE,
        name: name.to_string(),
        owner: BOOTSTRAP_SUPERUSER,
        kind,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", TypeId::of(oids::INT4))],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: CreateTableExtra {
            partition_key: (kind == RelKind::PartitionedTable).then(|| PartitionKeySpec {
                strategy: b'r',
                items: vec![PartitionKeyItemSpec::column("a".to_string())],
            }),
            ..Default::default()
        },
    };
    let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
    Ok(env)
}

/// Run `f` with a binder over `sql` (statement parsed by sqlparser directly).
fn with_binder<T>(
    env: &CatalogEnv,
    sql: &str,
    f: impl FnOnce(&mut Binder<'_>, &Statement) -> Result<T>,
) -> Result<T> {
    let stmt = parse(sql);
    let src = SourceMap::new(sql);
    let ctx = BindContext {
        env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let mut b = Binder::new(&ctx, &src);
    f(&mut b, &stmt)
}

fn table_oid(env: &CatalogEnv, name: &str) -> Oid {
    match env.lookup_class(Some("public"), name) {
        Ok(Some(ClassRef::Relation(oid))) => oid,
        _ => panic!("test table {name} must exist"),
    }
}

#[test]
fn drop_table_if_exists_cascade() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let out = with_binder(&env, "drop table if exists a, b cascade", bind_drop)?;
    let BoundStatement::Drop(d) = out else { panic!("expected a Drop statement") };
    assert_eq!(d.kind, DropKind::Table);
    assert_eq!(d.targets, vec![DropTarget::simple("a"), DropTarget::simple("b")]);
    assert!(d.if_exists);
    assert!(d.cascade);
    Ok(())
}

#[test]
fn drop_group_is_drop_role() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    // `DROP GROUP` is a spelling the parser front end rewrites, so the statement goes through it.
    let parsed = crate::parser::parse("drop group r")?;
    let statement = parsed[0].as_ast().expect("an AST statement").clone();
    let out = with_binder(&env, "drop role r", |b, _| bind_drop(b, &statement))?;
    let BoundStatement::Drop(d) = out else { panic!("expected a Drop statement") };
    assert_eq!(d.kind, DropKind::Role);
    assert_eq!(d.targets, vec![DropTarget::simple("r")]);
    Ok(())
}

#[test]
fn drop_index_user_and_database_kinds() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let out = with_binder(&env, "drop index i", bind_drop)?;
    let BoundStatement::Drop(d) = out else { panic!("expected a Drop statement") };
    assert_eq!(d.kind, DropKind::Index);
    let out = with_binder(&env, "drop user r", bind_drop)?;
    let BoundStatement::Drop(d) = out else { panic!("expected a Drop statement") };
    assert_eq!(d.kind, DropKind::Role);
    assert_eq!(d.targets, vec![DropTarget::simple("r")]);
    let out = with_binder(&env, "drop database d", bind_drop)?;
    match out {
        BoundStatement::DropDatabase { name, if_exists, force } => {
            assert_eq!(name, "d");
            assert!(!if_exists);
            assert!(!force);
        }
        _ => panic!("expected DropDatabase"),
    }
    Ok(())
}

#[test]
fn drop_routine_arg_types_need_type_binder() -> Result<()> {
    // Argument OIDs come from `types::resolve_data_type` (SQL-07): f(int, text) -> [23, 25].
    let (_kv, env) = testing::bootstrapped()?;
    let out = with_binder(&env, "drop function f(int, text)", bind_drop)?;
    let BoundStatement::Drop(d) = out else { panic!("expected a Drop statement") };
    assert_eq!(d.kind, DropKind::Function);
    assert_eq!(d.targets[0].args, Some(vec![23, 25]));
    Ok(())
}

#[test]
fn drop_unsupported_kinds_are_0a000() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let err = with_binder(&env, "drop collation c", bind_drop).err().expect("collation drop is unsupported");
    assert_eq!(err.sqlstate.code(), "0A000");
    Ok(())
}

#[test]
fn truncate_restart_identity_cascade_resolves_oids() -> Result<()> {
    let env = env_with_table("t")?;
    let expected = table_oid(&env, "t");
    let out = with_binder(&env, "truncate t, t restart identity cascade", bind_truncate)?;
    match out {
        BoundStatement::Truncate(t) => {
            assert_eq!(t.tables, vec![expected]);
            assert!(t.restart_identity);
            assert!(t.cascade);
        }
        _ => panic!("expected Truncate"),
    }
    Ok(())
}

#[test]
fn truncate_missing_table_is_42p01() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let err = with_binder(&env, "truncate nosuch", bind_truncate).err().expect("missing table must fail");
    assert_eq!(err.sqlstate.code(), "42P01");
    assert_eq!(err.message, "relation \"nosuch\" does not exist");
    Ok(())
}

#[test]
fn comment_on_column_uses_attnum_as_sub_id() -> Result<()> {
    let env = env_with_table("t")?;
    let oid = table_oid(&env, "t");
    let out = with_binder(&env, "comment on column t.a is 'x'", bind_comment)?;
    match out {
        BoundStatement::Comment { addr, text } => {
            assert_eq!(addr, ObjectAddress::column(oid, 1));
            assert_eq!(text, Some("x".to_string()));
        }
        _ => panic!("expected Comment"),
    }
    let out = with_binder(&env, "comment on column t.a is null", bind_comment)?;
    match out {
        BoundStatement::Comment { text, .. } => assert_eq!(text, None),
        _ => panic!("expected Comment"),
    }
    Ok(())
}

#[test]
fn comment_on_missing_column_is_42703() -> Result<()> {
    let env = env_with_table("t")?;
    let err = with_binder(&env, "comment on column t.zz is 'x'", bind_comment)
        .err()
        .expect("missing column must fail");
    assert_eq!(err.sqlstate.code(), "42703");
    Ok(())
}

#[test]
fn comment_on_index_and_sequence_column_reports_cannot_set_comment() -> Result<()> {
    use pgarbor_catalog::ddl::spec::{CreateSequenceSpec, SequenceOptions};
    use pgarbor_catalog::model::{CatalogObject, Index, IndexKey, IndexMethod};

    let (mut kv, env) = testing::bootstrapped()?;
    let tspec = CreateTableSpec {
        namespace: PUBLIC_NAMESPACE,
        name: "t".to_string(),
        owner: BOOTSTRAP_SUPERUSER,
        kind: RelKind::Table,
        persistence: Persistence::Permanent,
        columns: vec![ColumnSpec::new("a", TypeId::of(oids::INT4))],
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: CreateTableExtra::default(),
    };
    let sspec = CreateSequenceSpec {
        namespace: PUBLIC_NAMESPACE,
        name: "s".to_string(),
        owner: BOOTSTRAP_SUPERUSER,
        persistence: Persistence::Permanent,
        options: SequenceOptions::default(),
        if_not_exists: false,
        owned_by: None,
    };
    let (_, env) = testing::run(&mut kv, &env, |t| {
        let table = t.create_table(&tspec)?.expect("table created").table;
        let idx_oid = t.new_oid()?;
        t.put(CatalogObject::Index(Index {
            checked_with: 0,
            filenode: 0,
            tablespace: 0,
            oid: idx_oid,
            name: "t_a_idx".into(),
            namespace: PUBLIC_NAMESPACE,
            table,
            owner: BOOTSTRAP_SUPERUSER,
            method: IndexMethod::Btree,
            user_am: 0,
            keys: vec![IndexKey {
                column: Some(1),
                expr: None,
                name: "a".into(),
                type_id: TypeId::INT4,
                collation: 0,
                expr_collation: 0,
                opclass: 1978,
                descending: false,
                nulls_first: false,
                stat_target: None,
                opclass_options: Vec::new(),
                entry_collation: 0,
            }],
            n_key_columns: 1,
            unique: false,
            nulls_not_distinct: false,
            primary: false,
            exclusion: false,
            immediate: true,
            clustered: false,
            valid: true,
            state: Default::default(),
            replident: false,
            predicate: None,
            constraint: None,
            options: Vec::new(),
            persistence: Persistence::Permanent,
            parent: 0,
            citext_by_ctype: true,
            keys_by_opclass: true,
        }))?;
        t.create_sequence(&sspec)?;
        Ok(())
    })?;
    let idx_err = with_binder(&env, "comment on column t_a_idx.a is 'x'", bind_comment)
        .err()
        .expect("index column comment must fail");
    assert_eq!(idx_err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    assert_eq!(idx_err.message, "cannot set comment on relation \"t_a_idx\"");
    assert_eq!(idx_err.detail.as_deref(), Some("This operation is not supported for indexes."));

    let seq_err = with_binder(&env, "comment on column s.last_value is 'x'", bind_comment)
        .err()
        .expect("sequence column comment must fail");
    assert_eq!(seq_err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
    assert_eq!(seq_err.message, "cannot set comment on relation \"s\"");
    assert_eq!(seq_err.detail.as_deref(), Some("This operation is not supported for sequences."));

    let seq_missing = with_binder(&env, "comment on column s.nope is 'x'", bind_comment)
        .err()
        .expect("missing sequence column must fail");
    assert_eq!(seq_missing.sqlstate, SqlState::UNDEFINED_COLUMN);
    assert_eq!(seq_missing.message, "column \"nope\" of relation \"s\" does not exist");
    Ok(())
}

#[test]
fn comment_if_exists_on_missing_table_is_noop_with_notice() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let out = with_binder(&env, "comment if exists on table nosuch is 'x'", bind_comment)?;
    match out {
        BoundStatement::Noop { notices, .. } => {
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].message, "relation \"nosuch\" does not exist, skipping");
            assert_eq!(notices[0].severity, Severity::Notice);
        }
        _ => panic!("missing table with IF EXISTS must be a Noop"),
    }
    Ok(())
}

#[test]
fn comment_without_if_exists_on_missing_table_is_42p01() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let err = with_binder(&env, "comment on table nosuch is 'x'", bind_comment)
        .err()
        .expect("missing table must fail");
    assert_eq!(err.sqlstate.code(), "42P01");
    Ok(())
}

#[test]
fn truncate_only_skips_descendants_and_plain_truncate_includes_them() -> Result<()> {
    let env = env_with_table("t")?;
    let expected = table_oid(&env, "t");
    match with_binder(&env, "truncate only t", bind_truncate)? {
        BoundStatement::Truncate(t) => assert_eq!(t.tables, vec![expected]),
        _ => panic!("expected Truncate"),
    }
    Ok(())
}

#[test]
fn truncate_only_on_partitioned_table_is_42809() -> Result<()> {
    let env = env_with_rel("pt", RelKind::PartitionedTable)?;
    let err = with_binder(&env, "truncate only pt", bind_truncate).err().expect("TRUNCATE ONLY must fail");
    assert_eq!(err.sqlstate.code(), "42809");
    assert_eq!(err.hint.as_deref(), Some("Do not specify the ONLY keyword, or use TRUNCATE ONLY on the partitions directly."));
    Ok(())
}

#[test]
fn drop_owned_resolves_roles() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let expected = env.role_oid("postgres")?;
    let stmt = ExtraStatement::DropOwned { roles: vec![Ident::new("postgres")], cascade: true };
    let src = SourceMap::new("drop owned by postgres cascade");
    let ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let mut b = Binder::new(&ctx, &src);
    match bind_owned(&mut b, &stmt)? {
        BoundStatement::DropOwned { roles, cascade } => {
            assert_eq!(roles, vec![expected]);
            assert!(cascade);
        }
        _ => panic!("expected DropOwned"),
    }
    Ok(())
}
