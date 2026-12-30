use super::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::CatalogEnv;
    use crate::snapshot::ClassRef;
    use crate::testing;
    use pgarbor_common::MemKv;
    use pgarbor_types::TypeId;

    const PUBLIC: Oid = crate::builtin::PUBLIC_NAMESPACE;
    const OWNER: Oid = crate::builtin::BOOTSTRAP_SUPERUSER;

    fn table_spec(name: &str, columns: Vec<ColumnSpec>) -> CreateTableSpec {
        CreateTableSpec {
            namespace: PUBLIC,
            name: name.to_string(),
            owner: OWNER,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns,
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        }
    }

    fn table_oid(env: &CatalogEnv, name: &str) -> Oid {
        match env.snapshot().class_in_namespace(PUBLIC, name) {
            Some(crate::snapshot::ClassRef::Relation(o)) => o,
            other => panic!("no table {name}: {other:?}"),
        }
    }

    /// Bootstrapped catalog with table `t(columns)`.
    fn setup(columns: Vec<ColumnSpec>) -> Result<(MemKv, CatalogEnv, Oid)> {
        let (mut kv, env) = testing::bootstrapped()?;
        let spec = table_spec("t", columns);
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
        let oid = table_oid(&env, "t");
        Ok((kv, env, oid))
    }

    fn int_col(name: &str) -> ColumnSpec {
        ColumnSpec::new(name, TypeId::INT4)
    }

    fn rel_of(env: &CatalogEnv, oid: Oid) -> Relation {
        env.snapshot().relation(oid).expect("relation").clone()
    }

    // ------------------------------------------------------------------ pure helpers

    #[test]
    fn parse_bool_prefixes() {
        for t in ["true", "TRUE", "t", "tr", "yes", "y", "on", "1"] {
            assert_eq!(parse_bool(t), Some(true), "{t}");
        }
        for f in ["false", "f", "fa", "no", "n", "off", "of", "0"] {
            assert_eq!(parse_bool(f), Some(false), "{f}");
        }
        for bad in ["", "o", "maybe", "11", "tru e", "2"] {
            assert_eq!(parse_bool(bad), None, "{bad}");
        }
    }

    #[test]
    fn fillfactor_bounds() {
        let e = validate_option(HEAP_OPTIONS, "fillfactor", "5").unwrap_err();
        assert_eq!(e.sqlstate.code(), "22023");
        assert_eq!(e.message, "value 5 out of bounds for option \"fillfactor\"");
        assert_eq!(e.detail.as_deref(), Some("Valid values are between \"10\" and \"100\"."));
        assert!(validate_option(HEAP_OPTIONS, "fillfactor", "70").is_ok());
        let e = validate_option(HEAP_OPTIONS, "fillfactor", "abc").unwrap_err();
        assert_eq!(e.message, "invalid value for integer option \"fillfactor\": abc");
    }

    #[test]
    fn unknown_and_namespaced_options() {
        let e = validate_option(HEAP_OPTIONS, "nosuch", "1").unwrap_err();
        assert_eq!(e.message, "unrecognized parameter \"nosuch\"");
        assert!(validate_option(HEAP_OPTIONS, "toast.autovacuum_enabled", "false").is_ok());
        let e = validate_option(HEAP_OPTIONS, "toast.fillfactor", "50").unwrap_err();
        assert_eq!(e.message, "unrecognized parameter \"fillfactor\"");
        let e = validate_option(HEAP_OPTIONS, "foo.fillfactor", "50").unwrap_err();
        assert_eq!(e.message, "unrecognized parameter namespace \"foo\"");
    }

    #[test]
    fn real_and_bool_options() {
        assert!(validate_option(HEAP_OPTIONS, "autovacuum_vacuum_scale_factor", "0.2").is_ok());
        let e = validate_option(HEAP_OPTIONS, "autovacuum_vacuum_scale_factor", "101").unwrap_err();
        assert_eq!(e.detail.as_deref(), Some("Valid values are between \"0.000000\" and \"100.000000\"."));
        let e = validate_option(HEAP_OPTIONS, "autovacuum_enabled", "perhaps").unwrap_err();
        assert_eq!(e.message, "invalid value for boolean option \"autovacuum_enabled\": perhaps");
    }

    #[test]
    fn merge_replaces_and_resets() {
        let existing = vec!["fillfactor=70".to_string(), "autovacuum_enabled=off".to_string()];
        let out = merge_options(HEAP_OPTIONS, &existing, &["fillfactor=80".to_string()], &[]).unwrap();
        assert_eq!(out, vec!["autovacuum_enabled=off".to_string(), "fillfactor=80".to_string()]);
        let out = merge_options(HEAP_OPTIONS, &existing, &[], &["fillfactor".to_string()]).unwrap();
        assert_eq!(out, vec!["autovacuum_enabled=off".to_string()]);
        let dup = merge_options(HEAP_OPTIONS, &[], &["fillfactor=20".to_string(), "fillfactor=30".to_string()], &[]);
        assert_eq!(dup.unwrap_err().message, "parameter \"fillfactor\" specified more than once");
    }

    #[test]
    fn attribute_options() {
        assert!(validate_option(ATTRIBUTE_OPTIONS, "n_distinct", "-0.5").is_ok());
        assert!(validate_option(ATTRIBUTE_OPTIONS, "n_distinct", "5").is_ok());
        let e = validate_option(ATTRIBUTE_OPTIONS, "n_distinct", "-2").unwrap_err();
        assert_eq!(e.sqlstate.code(), "22023");
        assert_eq!(validate_option(ATTRIBUTE_OPTIONS, "fillfactor", "5").unwrap_err().message, "unrecognized parameter \"fillfactor\"");
    }

    #[test]
    fn split_option_forms() {
        assert_eq!(split_option("a = 5"), ("a".to_string(), "5".to_string()));
        assert_eq!(split_option("flag"), ("flag".to_string(), "true".to_string()));
    }

    // ------------------------------------------------------------------ catalog-backed

    #[test]
    fn add_identity_requires_not_null() -> Result<()> {
        let (mut kv, env, t) = setup(vec![int_col("a"), ColumnSpec::new("b", TypeId::TEXT)])?;
        let spec = IdentitySpec { kind: IdentityKind::Always, options: SequenceOptions::default(), sequence_name: None };
        let err = testing::run(&mut kv, &env, |c| c.add_identity(t, "a", &spec)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        assert_eq!(err.message, "column \"a\" of relation \"t\" must be declared NOT NULL before identity can be added");
        // The type check precedes the NOT NULL check.
        let err = testing::run(&mut kv, &env, |c| c.add_identity(t, "b", &spec)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "22023");
        let err = testing::run(&mut kv, &env, |c| c.add_identity(t, "zz", &spec)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42703");
        Ok(())
    }

    #[test]
    fn identity_lifecycle() -> Result<()> {
        let (mut kv, env, t) = setup(vec![int_col("a"), int_col("b")])?;
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_not_null(t, "a"))?;
        let spec = IdentitySpec { kind: IdentityKind::ByDefault, options: SequenceOptions::default(), sequence_name: None };
        let (res, env) = testing::run(&mut kv, &env, |c| c.add_identity(t, "a", &spec))?;
        let ident = rel_of(&env, t).columns[0].identity.expect("identity set");
        assert_eq!(ident.kind, IdentityKind::ByDefault);
        assert!(res.outcome.follow_ups.iter().any(|f| matches!(f, FollowUp::CreateSequenceState { sequence } if *sequence == ident.sequence)));
        assert_eq!(env.snapshot().sequence(ident.sequence).expect("sequence").name, "t_a_seq");

        // second ADD IDENTITY, SET DEFAULT and DROP NOT NULL are refused
        let err = testing::run(&mut kv, &env, |c| c.add_identity(t, "a", &spec)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        let err = testing::run(&mut kv, &env, |c| c.set_column_default(t, "a", Some(StoredExpr::new("1")))).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42601");
        assert_eq!(err.message, "column \"a\" of relation \"t\" is an identity column");
        assert!(err.hint.is_none());
        let err = testing::run(&mut kv, &env, |c| c.set_column_default(t, "a", None)).unwrap_err();
        assert_eq!(err.hint.as_deref(), Some("Use ALTER TABLE ... ALTER COLUMN ... DROP IDENTITY instead."));
        let err = testing::run(&mut kv, &env, |c| c.drop_not_null(t, "a")).unwrap_err();
        assert_eq!(err.message, "column \"a\" of relation \"t\" is an identity column");

        // SET GENERATED ALWAYS
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_identity(t, "a", Some(IdentityKind::Always), &SequenceOptions::default()))?;
        assert_eq!(rel_of(&env, t).columns[0].identity.map(|i| i.kind), Some(IdentityKind::Always));
        // not an identity column
        let err = testing::run(&mut kv, &env, |c| c.set_identity(t, "b", Some(IdentityKind::Always), &SequenceOptions::default())).unwrap_err();
        assert_eq!(err.message, "column \"b\" of relation \"t\" is not an identity column");

        // DROP IDENTITY IF EXISTS on a plain column is a notice
        let (res, env) = testing::run(&mut kv, &env, |c| c.drop_identity(t, "b", true))?;
        assert_eq!(res.outcome.notices.len(), 1);
        assert_eq!(res.outcome.notices[0].message, "column \"b\" of relation \"t\" is not an identity column, skipping");

        // DROP IDENTITY removes the sequence and keeps NOT NULL
        let (res, env) = testing::run(&mut kv, &env, |c| c.drop_identity(t, "a", false))?;
        assert!(res.outcome.follow_ups.iter().any(|f| matches!(f, FollowUp::DropSequenceState { sequence } if *sequence == ident.sequence)));
        assert!(env.snapshot().sequence(ident.sequence).is_none());
        let r = rel_of(&env, t);
        assert!(r.columns[0].identity.is_none());
        assert!(r.columns[0].not_null);
        Ok(())
    }

    #[test]
    fn default_set_and_drop() -> Result<()> {
        let (mut kv, env, t) = setup(vec![int_col("a")])?;
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_column_default(t, "a", Some(StoredExpr::new("42"))))?;
        let d = rel_of(&env, t).columns[0].default.clone().expect("default");
        assert_eq!(d.expr.sql, "42");
        // replacing the default keeps the attrdef OID
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_column_default(t, "a", Some(StoredExpr::new("43"))))?;
        let d2 = rel_of(&env, t).columns[0].default.clone().expect("default");
        assert_eq!((d2.oid, d2.expr.sql.as_str()), (d.oid, "43"));
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_column_default(t, "a", None))?;
        assert!(rel_of(&env, t).columns[0].default.is_none());
        // DROP DEFAULT when none is a no-op
        let (res, _) = testing::run(&mut kv, &env, |c| c.set_column_default(t, "a", None))?;
        assert!(!res.changed);
        let err = testing::run(&mut kv, &env, |c| c.set_column_default(t, "nosuch", None)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42703");
        let err = testing::run(&mut kv, &env, |c| c.set_column_default(t, "ctid", None)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");
        Ok(())
    }

    #[test]
    fn generated_column_rules() -> Result<()> {
        let mut g = int_col("b");
        g.generated = Some(GeneratedSpec {
            kind: GeneratedKind::Virtual,
            expr: StoredExpr::new("(a * 2)").with_deps(vec![ObjectAddress::column(SELF_REL, 1)]),
        });
        let (mut kv, env, t) = setup(vec![int_col("a"), g])?;
        let err = testing::run(&mut kv, &env, |c| c.set_column_default(t, "b", Some(StoredExpr::new("1")))).unwrap_err();
        assert_eq!(err.message, "column \"b\" of relation \"t\" is a generated column");
        assert_eq!(err.hint.as_deref(), Some("Use ALTER TABLE ... ALTER COLUMN ... SET EXPRESSION instead."));
        // not generated
        let err = testing::run(&mut kv, &env, |c| c.drop_expression(t, "a", false)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        let (res, env) = testing::run(&mut kv, &env, |c| c.drop_expression(t, "a", true))?;
        assert_eq!(res.outcome.notices[0].message, "column \"a\" of relation \"t\" is not a generated column, skipping");
        // virtual DROP EXPRESSION is not supported
        let err = testing::run(&mut kv, &env, |c| c.drop_expression(t, "b", false)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");
        assert_eq!(err.detail.as_deref(), Some("Column \"b\" of relation \"t\" is a virtual generated column."));
        // SET EXPRESSION replaces the expression, no rewrite for virtual
        let new_expr = StoredExpr::new("(a * 3)").with_deps(vec![ObjectAddress::column(t, 1)]);
        let (res, env) = testing::run(&mut kv, &env, |c| c.set_generation_expression(t, "b", new_expr.clone()))?;
        assert_eq!(rel_of(&env, t).columns[1].default.as_ref().map(|d| d.expr.sql.as_str()), Some("(a * 3)"));
        assert!(res.outcome.follow_ups.is_empty());
        let err = testing::run(&mut kv, &env, |c| c.set_generation_expression(t, "a", new_expr.clone())).unwrap_err();
        assert_eq!(err.sqlstate.code(), "55000");
        Ok(())
    }

    #[test]
    fn stored_generated_drop_expression_keeps_values() -> Result<()> {
        let mut g = int_col("b");
        g.generated = Some(GeneratedSpec {
            kind: GeneratedKind::Stored,
            expr: StoredExpr::new("(a * 2)").with_deps(vec![ObjectAddress::column(SELF_REL, 1)]),
        });
        let (mut kv, env, t) = setup(vec![int_col("a"), g])?;
        let new_expr = StoredExpr::new("(a * 3)").with_deps(vec![ObjectAddress::column(t, 1)]);
        let (res, env) = testing::run(&mut kv, &env, |c| c.set_generation_expression(t, "b", new_expr.clone()))?;
        assert!(res.outcome.follow_ups.contains(&FollowUp::RewriteTable { table: t }));
        let (res, env) = testing::run(&mut kv, &env, |c| c.drop_expression(t, "b", false))?;
        assert!(res.outcome.follow_ups.is_empty());
        let r = rel_of(&env, t);
        assert!(r.columns[1].generated.is_none() && r.columns[1].default.is_none());
        Ok(())
    }

    #[test]
    fn column_attributes() -> Result<()> {
        let (mut kv, env, t) = setup(vec![int_col("a"), ColumnSpec::new("s", TypeId::TEXT)])?;
        let err = testing::run(&mut kv, &env, |c| c.set_column_attribute(t, "a", &ColumnAttribute::Storage(b'e'))).unwrap_err();
        assert_eq!(err.message, "column data type integer can only have storage PLAIN");
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_column_attribute(t, "s", &ColumnAttribute::Storage(b'e')))?;
        assert_eq!(rel_of(&env, t).columns[1].storage, Some(b'e'));
        // back to the type default stores nothing
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_column_attribute(t, "s", &ColumnAttribute::Storage(b'x')))?;
        assert_eq!(rel_of(&env, t).columns[1].storage, None);

        let (res, env) = testing::run(&mut kv, &env, |c| c.set_column_attribute(t, "a", &ColumnAttribute::Statistics(20000)))?;
        assert_eq!(res.outcome.notices[0].message, "lowering statistics target to 10000");
        assert_eq!(rel_of(&env, t).columns[0].stat_target, Some(10000));
        let err = testing::run(&mut kv, &env, |c| c.set_column_attribute(t, "a", &ColumnAttribute::Statistics(-2))).unwrap_err();
        assert_eq!(err.message, "statistics target -2 is too low");
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_column_attribute(t, "a", &ColumnAttribute::Statistics(-1)))?;
        assert_eq!(rel_of(&env, t).columns[0].stat_target, None);

        let (_, env) = testing::run(&mut kv, &env, |c| {
            c.set_column_attribute(t, "a", &ColumnAttribute::Options(vec!["n_distinct=5".to_string()]))
        })?;
        assert_eq!(rel_of(&env, t).columns[0].options, vec!["n_distinct=5".to_string()]);
        let err = testing::run(&mut kv, &env, |c| {
            c.set_column_attribute(t, "a", &ColumnAttribute::Options(vec!["bogus=1".to_string()]))
        })
        .unwrap_err();
        assert_eq!(err.message, "unrecognized parameter \"bogus\"");
        let (_, env) = testing::run(&mut kv, &env, |c| {
            c.set_column_attribute(t, "a", &ColumnAttribute::ResetOptions(vec!["n_distinct".to_string()]))
        })?;
        assert!(rel_of(&env, t).columns[0].options.is_empty());

        let err = testing::run(&mut kv, &env, |c| c.set_column_attribute(t, "a", &ColumnAttribute::Compression(b'l'))).unwrap_err();
        assert_eq!(err.message, "column data type integer does not support compression");
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_column_attribute(t, "s", &ColumnAttribute::Compression(b'l')))?;
        assert_eq!(rel_of(&env, t).columns[1].compression, Some(b'l'));
        Ok(())
    }

    #[test]
    fn relation_options_flow() -> Result<()> {
        let (mut kv, env, t) = setup(vec![int_col("a")])?;
        let err = testing::run(&mut kv, &env, |c| c.set_relation_options(t, &["fillfactor=5".to_string()], &[])).unwrap_err();
        assert_eq!(err.message, "value 5 out of bounds for option \"fillfactor\"");
        let (_, env) = testing::run(&mut kv, &env, |c| {
            c.set_relation_options(t, &["fillfactor=70".to_string(), "autovacuum_enabled=false".to_string()], &[])
        })?;
        assert_eq!(rel_of(&env, t).options, vec!["fillfactor=70".to_string(), "autovacuum_enabled=false".to_string()]);
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_relation_options(t, &[], &["fillfactor".to_string()]))?;
        assert_eq!(rel_of(&env, t).options, vec!["autovacuum_enabled=false".to_string()]);
        Ok(())
    }

    #[test]
    fn rename_and_clash() -> Result<()> {
        let (mut kv, env, t) = setup(vec![int_col("a")])?;
        let other = table_spec("u", vec![int_col("x")]);
        let (_, env) = testing::run(&mut kv, &env, |c| c.create_table(&other).map(|_| ()))?;
        let err = testing::run(&mut kv, &env, |c| c.rename_relation(t, "u", &NoRewrite)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42P07");
        assert_eq!(err.message, "relation \"u\" already exists");
        let (_, env) = testing::run(&mut kv, &env, |c| c.rename_relation(t, "t2", &NoRewrite))?;
        assert_eq!(rel_of(&env, t).name, "t2");
        assert!(env.snapshot().class_in_namespace(PUBLIC, "t").is_none());
        assert!(matches!(env.snapshot().class_in_namespace(PUBLIC, "t2"), Some(ClassRef::Relation(o)) if o == t));
        Ok(())
    }

    #[test]
    fn row_security_persistence_and_replica_identity() -> Result<()> {
        let (mut kv, env, t) = setup(vec![int_col("a")])?;
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_row_security(t, Some(true), None))?;
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_row_security(t, None, Some(true)))?;
        let r = rel_of(&env, t);
        assert!(r.row_security && r.force_row_security);
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_row_security(t, Some(false), Some(false)))?;
        let r = rel_of(&env, t);
        assert!(!r.row_security && !r.force_row_security);

        let (_, env) = testing::run(&mut kv, &env, |c| c.set_persistence(t, Persistence::Unlogged))?;
        assert_eq!(rel_of(&env, t).persistence, Persistence::Unlogged);
        let (_, env) = testing::run(&mut kv, &env, |c| c.set_persistence(t, Persistence::Permanent))?;
        assert_eq!(rel_of(&env, t).persistence, Persistence::Permanent);

        let (_, env) = testing::run(&mut kv, &env, |c| c.set_replica_identity(t, &ReplicaIdentitySetting::Full))?;
        assert_eq!(rel_of(&env, t).replica_identity, ReplicaIdentity::Full);
        let err = testing::run(&mut kv, &env, |c| c.set_replica_identity(t, &ReplicaIdentitySetting::UsingIndex(1)))
            .unwrap_err();
        assert!(err.sqlstate.code() == "XX000" || err.sqlstate.code() == "42809");
        Ok(())
    }

    #[test]
    fn views_reject_table_only_actions() -> Result<()> {
        let (mut kv, env, t) = setup(vec![int_col("a")])?;
        let q = StoredExpr::new(" SELECT a\n   FROM t;").with_deps(vec![ObjectAddress::relation(t), ObjectAddress::column(t, 1)]);
        let view = ViewSpec {
            tablespace: None,
            namespace: PUBLIC,
            name: "v".to_string(),
            owner: OWNER,
            columns: vec![int_col("a")],
            query: q,
            or_replace: false,
            materialized: false,
            access_method: None,
            populated: true,
            options: Vec::new(),
            check_option: None,
            if_not_exists: false,
        };
        let (_, env) = testing::run(&mut kv, &env, |c| c.create_view(&view).map(|_| ()))?;
        let v = match env.snapshot().class_in_namespace(PUBLIC, "v") {
            Some(ClassRef::Relation(o)) => o,
            other => panic!("no view: {other:?}"),
        };
        let err = testing::run(&mut kv, &env, |c| c.set_not_null(v, "a")).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42809");
        assert_eq!(err.message, "ALTER action ALTER COLUMN ... SET NOT NULL cannot be performed on relation \"v\"");
        assert_eq!(err.detail.as_deref(), Some("This operation is not supported for views."));
        Ok(())
    }
}

#[cfg(test)]
mod check_heap_option_tests {
    use super::check_heap_option;

    #[test]
    fn create_table_storage_parameters_use_the_heap_reloptions() {
        assert!(check_heap_option("autovacuum_enabled", "off").is_ok());
        assert!(check_heap_option("autovacuum_enabled", "perhaps").is_err());
        assert!(check_heap_option("fillfactor", "70").is_ok());
        let e = check_heap_option("no_such_option", "1").unwrap_err();
        assert_eq!(e.message, "unrecognized parameter \"no_such_option\"");
    }
}
