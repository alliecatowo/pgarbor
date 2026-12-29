use super::*;
use sqlparser::tokenizer::{Location, Span, Tokenizer};

/// Tokenize a chunk and terminate it with EOF, as `parser::parse` does.
fn lex(sql: &str) -> Vec<TokenWithSpan> {
    let dialect = PostgreSqlDialect {};
    let mut toks = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenize");
    let end = toks.last().map(|t| t.span.end).unwrap_or(Location { line: 1, column: 1 });
    toks.push(TokenWithSpan::new(Token::EOF, Span::new(end, end)));
    toks
}

fn run(sql: &str) -> Result<ExtraStatement> {
    let src = SourceMap::new(sql);
    parse_extra(lex(sql), &src)
}

#[test]
fn import_foreign_schema_parses_its_filter_and_options() {
    use crate::ext_stmt::{ExtStmt, ForeignStmt, ImportLimit};
    let ExtraStatement::Ext(ExtStmt::Foreign(ForeignStmt::ImportSchema { limit, local_schema, options, .. })) =
        ok("IMPORT FOREIGN SCHEMA s1 EXCEPT (t1, t2) FROM SERVER s9 INTO public OPTIONS (option1 'value1')")
    else {
        panic!("IMPORT FOREIGN SCHEMA is not parsed as a foreign statement");
    };
    assert_eq!(limit, ImportLimit::Except(vec![ident("t1"), ident("t2")]));
    assert_eq!(local_schema, ident("public"));
    assert_eq!(options.len(), 1);
    let ExtraStatement::Ext(ExtStmt::Foreign(ForeignStmt::ImportSchema { limit, .. })) =
        ok("IMPORT FOREIGN SCHEMA s1 FROM SERVER s9 INTO public")
    else {
        panic!("IMPORT FOREIGN SCHEMA is not parsed as a foreign statement");
    };
    assert_eq!(limit, ImportLimit::All);
}

#[test]
fn alter_database_forms_parse_to_their_actions() {
    let db = |action| ExtraStatement::AlterDatabase { name: "d".into(), action };
    assert_eq!(
        ok("ALTER DATABASE d"),
        db(AlterDatabaseAction::Options(vec![]))
    );
    assert_eq!(ok("ALTER DATABASE d RESET ALL"), db(AlterDatabaseAction::Setting(RoutineSetting::ResetAll)));
    assert_eq!(
        ok("ALTER DATABASE d SET TABLESPACE pg_default"),
        db(AlterDatabaseAction::SetTablespace("pg_default".into()))
    );
    assert!(run("ALTER DATABASE d SET TABLESPACE").is_err());
    assert!(run("ALTER DATABASE d SET enable_indexscan").is_err());
}

#[test]
fn create_transform_element_list_follows_gram_y() {
    let _ = ok("CREATE TRANSFORM FOR t LANGUAGE sql (FROM SQL WITH FUNCTION f(internal), TO SQL WITH FUNCTION g(internal))");
    let _ = ok("CREATE OR REPLACE TRANSFORM FOR t LANGUAGE sql (TO SQL WITH FUNCTION g(internal))");
    let _ = ok("DROP TRANSFORM IF EXISTS FOR t LANGUAGE sql CASCADE");
    // A side may be given only once, and the list cannot be empty.
    let dup = err("CREATE TRANSFORM FOR t LANGUAGE sql (FROM SQL WITH FUNCTION f(internal), FROM SQL WITH FUNCTION f(internal))");
    assert_eq!(dup.sqlstate, SqlState::SYNTAX_ERROR);
    let empty = err("CREATE TRANSFORM FOR t LANGUAGE sql ()");
    assert_eq!(empty.sqlstate, SqlState::SYNTAX_ERROR);
}

#[test]
fn alter_table_cluster_forms() {
    assert_eq!(
        ok("ALTER TABLE IF EXISTS ONLY s.t CLUSTER ON t_idx"),
        ExtraStatement::AlterTableCluster { if_exists: true, name: name(&["s", "t"]), index: Some(ident("t_idx")) }
    );
    assert_eq!(
        ok("ALTER TABLE t SET WITHOUT CLUSTER"),
        ExtraStatement::AlterTableCluster { if_exists: false, name: name(&["t"]), index: None }
    );
}

#[test]
fn create_language_clauses_follow_gram_order() {
    let stmt = ok("CREATE OR REPLACE TRUSTED PROCEDURAL LANGUAGE 'mylang' HANDLER h.f INLINE i NO VALIDATOR");
    assert!(matches!(
        stmt,
        ExtraStatement::Ext(crate::ext_stmt::ExtStmt::CreateLanguage {
            or_replace: true,
            trusted: true,
            handler: _,
            inline: Some(_),
            validator: None,
            ..
        })
    ));
    let e = err("CREATE LANGUAGE x HANDLER h VALIDATOR v INLINE i");
    assert_eq!(e.sqlstate.code(), "42601");
}

#[test]
fn drop_aggregate_parses() {
    assert!(matches!(
        ok("DROP AGGREGATE IF EXISTS nosuch(integer)"),
        ExtraStatement::Ext(crate::ext_stmt::ExtStmt::DropAggregate { .. })
    ));
}

fn ok(sql: &str) -> ExtraStatement {
    match run(sql) {
        Ok(s) => s,
        Err(e) => panic!("{sql}: unexpected error {}", e.message),
    }
}

fn err(sql: &str) -> PgError {
    match run(sql) {
        Ok(s) => panic!("{sql}: expected an error, got {s:?}"),
        Err(e) => e,
    }
}

fn name(parts: &[&str]) -> ObjectName {
    ObjectName::from(parts.iter().map(|p| Ident::new(*p)).collect::<Vec<_>>())
}

fn ident(s: &str) -> Ident {
    Ident::new(s)
}

fn granted(s: &str) -> GrantedRole {
    GrantedRole { name: Ident::new(s), columns: false }
}

fn is_extra(sql: &str) -> bool {
    is_extra_statement(&lex(sql)).expect("is_extra_statement")
}

#[test]
fn attach_partition_takes_nothing_after_the_bound() {
    for bound in ["DEFAULT", "FOR VALUES IN (1, (2))", "FOR VALUES FROM (0) TO (10)", "FOR VALUES WITH (MODULUS 2, REMAINDER 0)"] {
        ok(&format!("ALTER TABLE p ATTACH PARTITION c {bound}"));
        for tail in ["partition by range (id)", "tablespace t", "with (fillfactor=10)", "using heap", "on commit drop", "(a int)"] {
            let sql = format!("ALTER TABLE p ATTACH PARTITION c {bound} {tail}");
            let e = err(&sql);
            let near = tail.split_whitespace().next().filter(|w| !w.starts_with('(')).unwrap_or("(");
            assert_eq!(e.message, format!("syntax error at or near \"{near}\""), "{sql}");
            assert_eq!(e.position, Some(34 + bound.len() as u32 + 1), "{sql}");
        }
    }
}

#[test]
fn alter_index_view_type_routing() {
    assert!(is_extra("ALTER INDEX s.i SET (fillfactor = 75)"));
    assert!(is_extra("ALTER INDEX IF EXISTS i SET TABLESPACE pg_default"));
    assert!(is_extra("ALTER INDEX ALL IN TABLESPACE pg_default SET TABLESPACE pg_default NOWAIT"));
    assert!(is_extra("ALTER VIEW v RESET (check_option)"));
    assert!(is_extra("ALTER VIEW IF EXISTS s.v ALTER COLUMN c SET DEFAULT 1"));
    assert!(is_extra("ALTER TEXT SEARCH CONFIGURATION c ALTER MAPPING FOR asciiword WITH d"));
    assert!(is_extra("ALTER TYPE s.t SET SCHEMA c"));
    assert!(!is_extra("ALTER INDEX i RENAME TO j"));
    assert!(!is_extra("ALTER TYPE t RENAME TO u"));
    assert!(is_extra("ALTER INDEX IF EXISTS i RENAME TO j"));
    assert!(is_extra("ALTER VIEW IF EXISTS v SET SCHEMA s"));
    assert!(is_extra("ALTER INDEX p ATTACH PARTITION c"));
    assert!(is_extra("ALTER TABLE ONLY p ATTACH PARTITION c FOR VALUES FROM (0) TO (10)"));
    assert!(is_extra("ALTER TABLE p DETACH PARTITION c CONCURRENTLY"));
}

#[test]
fn alter_index_rename_view_set_schema_and_partition_cmds_parse() {
    assert_eq!(
        ok("ALTER INDEX IF EXISTS s.i RENAME TO j"),
        ExtraStatement::AlterIndexRename { if_exists: true, name: name(&["s", "i"]), new_name: ident("j") }
    );
    assert_eq!(
        ok("ALTER VIEW v SET SCHEMA s"),
        ExtraStatement::AlterViewRename {
            if_exists: false,
            name: name(&["v"]),
            action: AlterMatViewAction::SetSchema(ident("s")),
        }
    );
    assert!(matches!(ok("ALTER TABLE p ATTACH PARTITION c FOR VALUES FROM (0) TO (10)"), ExtraStatement::AttachPartition { .. }));
    assert!(!matches!(ok("ALTER TABLE p DETACH PARTITION c CONCURRENTLY"), ExtraStatement::Unsupported { .. }));
    assert_eq!(
        ok("ALTER INDEX p ATTACH PARTITION c"),
        ExtraStatement::AttachIndexPartition { name: name(&["p"]), partition: name(&["c"]) }
    );
}

#[test]
fn alter_index_view_type_parse() {
    assert_eq!(
        ok("ALTER INDEX IF EXISTS s.i SET (fillfactor = 'abc', deduplicate_items), RESET (x)"),
        ExtraStatement::AlterIndex {
            if_exists: true,
            name: name(&["s", "i"]),
            actions: vec![
                RelOptionAction::SetOptions(vec!["fillfactor=abc".into(), "deduplicate_items".into()]),
                RelOptionAction::ResetOptions(vec!["x".into()]),
            ],
        }
    );
    assert_eq!(
        ok("ALTER INDEX i SET TABLESPACE pg_default"),
        ExtraStatement::AlterIndex {
            if_exists: false,
            name: name(&["i"]),
            actions: vec![RelOptionAction::SetTablespace(ident("pg_default"))],
        }
    );
    assert_eq!(
        ok("ALTER INDEX ALL IN TABLESPACE a SET TABLESPACE b NOWAIT"),
        ExtraStatement::AlterAllInTablespace { kind: MovedKind::Index, from: ident("a"), owners: Vec::new(), to: ident("b"), nowait: true }
    );
    assert_eq!(
        ok("ALTER VIEW v SET (check_option = LOCAL)"),
        ExtraStatement::AlterView {
            if_exists: false,
            name: name(&["v"]),
            actions: vec![RelOptionAction::SetOptions(vec!["check_option=local".into()])],
        }
    );
    assert!(matches!(
        ok("ALTER VIEW IF EXISTS s.v ALTER c DROP DEFAULT"),
        ExtraStatement::AlterViewColumnDefault { if_exists: true, default: None, .. }
    ));
    assert!(matches!(
        ok("ALTER VIEW v ALTER COLUMN c SET DEFAULT 1"),
        ExtraStatement::AlterViewColumnDefault { if_exists: false, default: Some(_), .. }
    ));
    assert!(matches!(
        ok("ALTER VIEW v RENAME TO w"),
        ExtraStatement::AlterViewRename { if_exists: false, action: AlterMatViewAction::RenameTo(_), .. }
    ));
    assert!(matches!(
        ok("ALTER VIEW IF EXISTS v RENAME a TO b"),
        ExtraStatement::AlterViewRename { if_exists: true, action: AlterMatViewAction::RenameColumn { .. }, .. }
    ));
    assert!(matches!(
        ok("ALTER TYPE t RENAME ATTRIBUTE a TO b CASCADE"),
        ExtraStatement::AlterTypeRenameAttribute { cascade: true, .. }
    ));
    assert_eq!(
        ok("ALTER TYPE customers.email SET SCHEMA other"),
        ExtraStatement::AlterTypeSetSchema { name: name(&["customers", "email"]), schema: ident("other") }
    );
    assert_eq!(
        ok("ALTER TYPE email OWNER TO CURRENT_ROLE"),
        ExtraStatement::AlterTypeOwner { name: name(&["email"]), role: ident("CURRENT_ROLE") }
    );
    assert_eq!(
        ok("ALTER VIEW IF EXISTS v OWNER TO joe"),
        ExtraStatement::AlterViewOwner { if_exists: true, name: name(&["v"]), role: ident("joe") }
    );
}

#[test]
fn role_membership_rejects_group_noise_word() {
    assert_eq!(err("GRANT a TO GROUP b").message, "syntax error at or near \"GROUP\"");
    assert_eq!(err("REVOKE a FROM GROUP b").message, "syntax error at or near \"GROUP\"");
    assert!(matches!(ok("REASSIGN OWNED BY CURRENT_ROLE TO m"), ExtraStatement::ReassignOwned { .. }));
}

#[test]
fn role_membership_takes_names_and_not_role_keywords() {
    for (sql, near) in [
        ("GRANT current_user TO c", "current_user"),
        ("GRANT a, session_user TO c", "session_user"),
        ("GRANT user TO c", "user"),
        ("REVOKE a, current_role FROM c", "current_role"),
        ("REVOKE ADMIN OPTION FOR current_user FROM a", "current_user"),
        ("GRANT ALL TO c", "TO"),
        ("GRANT a TO user", "user"),
    ] {
        let e = err(sql);
        assert_eq!(e.message, format!("syntax error at or near \"{near}\""), "{sql}");
        assert_eq!(e.position, sql.rfind(near).map(|p| p as u32 + 1), "{sql}");
    }
    ok("GRANT \"current_user\", none, select TO current_user, session_user");
    for sql in ["GRANT a TO none", "REVOKE a FROM \"none\""] {
        let e = err(sql);
        assert_eq!((e.sqlstate, e.message.as_str()), (SqlState::RESERVED_NAME, "role name \"none\" is reserved"), "{sql}");
    }
    let ExtraStatement::GrantRole { roles, .. } = ok("GRANT a (x, y), b TO c") else { panic!("GRANT of roles") };
    assert_eq!(roles.iter().map(|r| r.columns).collect::<Vec<_>>(), [true, false]);
}

#[test]
fn role_membership_grant_revoke_and_misc_alter_forms() {
    assert!(!is_extra("GRANT SELECT ON t TO r"));
    assert_eq!(
        ok("GRANT a, b TO m WITH ADMIN OPTION, INHERIT FALSE GRANTED BY g"),
        ExtraStatement::GrantRole {
            roles: vec![granted("a"), granted("b")],
            grantees: vec![ident("m")],
            options: vec![(ident("ADMIN"), true), (ident("INHERIT"), false)],
            grantor: Some(ident("g")),
        }
    );
    assert_eq!(
        ok("REVOKE ADMIN OPTION FOR a FROM m CASCADE"),
        ExtraStatement::RevokeRole {
            option_for: Some(ident("ADMIN")),
            roles: vec![granted("a")],
            grantees: vec![ident("m")],
            grantor: None,
            cascade: true,
        }
    );
    assert_eq!(
        ok("REVOKE a, b FROM m"),
        ExtraStatement::RevokeRole {
            option_for: None,
            roles: vec![granted("a"), granted("b")],
            grantees: vec![ident("m")],
            grantor: None,
            cascade: false,
        }
    );
    assert!(matches!(
        ok("ALTER TABLE IF EXISTS t RESET (fillfactor)"),
        ExtraStatement::AlterTableOptions { if_exists: true, .. }
    ));
    // Parsed by `parser_ext`, which runs it.
    let parsed = crate::parser::parse("ALTER INDEX i NO DEPENDS ON EXTENSION plpgsql").expect("parses");
    assert!(format!("{parsed:?}").contains("DependsOnExtension"), "{parsed:?}");
    assert!(is_extra("ALTER PROCEDURAL LANGUAGE plpgsql RENAME TO x"));
}

/// `IF EXISTS` belongs to the other forms of these ALTERs, so PostgreSQL fails at DEPENDS.
#[test]
fn depends_on_extension_takes_no_if_exists() {
    for (sql, at) in [
        ("ALTER INDEX IF EXISTS i DEPENDS ON EXTENSION plpgsql", "DEPENDS"),
        ("ALTER INDEX IF EXISTS s.i NO DEPENDS ON EXTENSION plpgsql", "DEPENDS"),
        ("ALTER MATERIALIZED VIEW IF EXISTS m DEPENDS ON EXTENSION plpgsql", "DEPENDS"),
        ("ALTER FUNCTION IF EXISTS f() DEPENDS ON EXTENSION plpgsql", "EXISTS"),
    ] {
        let error = crate::parser::parse(sql).expect_err(sql).into_inner();
        let position = sql.find(at).map(|i| i as u32 + 1);
        assert_eq!((error.message, error.position), (format!("syntax error at or near \"{at}\""), position), "{sql}");
    }
}

#[test]
fn alter_table_set_schema_and_create_extension_without_with() {
    assert_eq!(
        ok("ALTER TABLE IF EXISTS ONLY a.t SET SCHEMA s"),
        ExtraStatement::AlterTableSetSchema { if_exists: true, name: name(&["a", "t"]), schema: ident("s") }
    );
    assert!(matches!(
        ok("CREATE EXTENSION hstore SCHEMA addons"),
        ExtraStatement::Ext(crate::ext_stmt::ExtStmt::CreateExtension { .. })
    ));
    assert!(is_extra("create extension if not exists x version '1.0' cascade"));
    assert!(is_extra("create extension x with schema s"));
}

#[test]
fn text_search_mapping_forms_use_their_own_sub_grammar() {
    use crate::ext_stmt::{ExtStmt, TsMappingAst};
    assert_eq!(
        ok("ALTER TEXT SEARCH CONFIGURATION public.onlystop ALTER MAPPING FOR asciiword WITH my_stop"),
        ExtraStatement::Ext(ExtStmt::MapTsConfig {
            name: name(&["public", "onlystop"]),
            tokens: vec![ident("asciiword")],
            action: TsMappingAst::Set { overwrite: true, dictionaries: vec![name(&["my_stop"])] },
        })
    );
    assert_eq!(err("ALTER TEXT SEARCH CONFIGURATION c ALTER MAPPING FOR asciiword").sqlstate, SqlState::SYNTAX_ERROR);
    let parsed = ok("ALTER TEXT SEARCH DICTIONARY d (STOPWORDS = english)");
    let ExtraStatement::Ext(ExtStmt::AlterTsDictionaryOptions { name: n, defs }) = parsed else {
        return assert!(false, "expected AlterTsDictionaryOptions");
    };
    assert_eq!(n, name(&["d"]));
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].name, "stopwords");
}

#[test]
fn create_table_as_execute_parses_both_halves() {
    assert!(matches!(
        ok("CREATE TEMP TABLE r ON COMMIT DROP AS EXECUTE p('2002-01-01')"),
        ExtraStatement::CreateTableAsExecute { .. }
    ));
    assert!(matches!(
        ok("CREATE TABLE r (a) AS EXECUTE q WITH NO DATA;"),
        ExtraStatement::CreateTableAsExecute { .. }
    ));
    assert!(is_extra("CREATE TABLE IF NOT EXISTS r (a) AS EXECUTE q WITH NO DATA"));
    assert!(!is_extra("CREATE TABLE r AS SELECT 1"));
}

#[test]
fn statistics_mapping_and_attribute_dispatch() {
    assert!(is_extra("ALTER INDEX coord_idx ALTER COLUMN 3 SET STATISTICS 1000"));
    assert!(is_extra("ALTER TEXT SEARCH CONFIGURATION my_config DROP MAPPING IF EXISTS FOR word"));
    assert!(is_extra("ALTER TYPE compfoo ALTER ATTRIBUTE f1 TYPE text, ADD ATTRIBUTE f4 int, DROP ATTRIBUTE f2"));
    assert_eq!(err("ALTER TEXT SEARCH CONFIGURATION c SET (x = 1)").sqlstate, SqlState::SYNTAX_ERROR);
    assert!(!is_extra("ALTER TYPE t ADD VALUE 'x'"));
    assert!(matches!(
        ok("ALTER INDEX coord_idx ALTER COLUMN 3 SET STATISTICS DEFAULT"),
        ExtraStatement::AlterIndexColumnStatistics { column: IndexColumnSpec::Number(3), target: -1, .. }
    ));
    assert_eq!(err("ALTER INDEX i ALTER COLUMN 0 SET STATISTICS 1").sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert!(matches!(
        ok("ALTER TYPE compfoo ALTER ATTRIBUTE f4 SET DATA TYPE bigint"),
        ExtraStatement::Ext(crate::ext_stmt::ExtStmt::AlterTypeAttributes { .. })
    ));
    assert!(matches!(
        ok("ALTER TEXT SEARCH CONFIGURATION my_config ALTER MAPPING FOR asciiword, word REPLACE swedish WITH english"),
        ExtraStatement::Ext(crate::ext_stmt::ExtStmt::MapTsConfig { .. })
    ));
    assert!(matches!(
        ok("ALTER TEXT SEARCH CONFIGURATION my_config ALTER MAPPING REPLACE swedish WITH english"),
        ExtraStatement::Ext(crate::ext_stmt::ExtStmt::MapTsConfig { .. })
    ));
    assert!(matches!(
        ok("ALTER TEXT SEARCH CONFIGURATION my_config ADD MAPPING FOR asciiword WITH simple"),
        ExtraStatement::Ext(crate::ext_stmt::ExtStmt::MapTsConfig { .. })
    ));
    assert_eq!(err("ALTER INDEX i ALTER COLUMN 1 SET STATISTICS").sqlstate, SqlState::SYNTAX_ERROR);
}

#[test]
fn detection_table() {
    assert!(is_extra("refresh materialized view v"));
    assert!(is_extra("  -- note\n REINDEX TABLE t"));
    assert!(is_extra("CREATE OR REPLACE RULE r AS ON INSERT TO t DO INSTEAD NOTHING"));
    assert!(is_extra("create trusted procedural language x"));
    assert!(is_extra("DROP FOREIGN DATA WRAPPER w"));
    assert!(is_extra("ALTER DEFAULT PRIVILEGES GRANT ALL ON TABLES TO r"));
    assert!(is_extra("COMMIT PREPARED 'x'"));
    assert!(!is_extra("refresh view v"));
    assert!(!is_extra("select 1"));
    assert!(!is_extra("create table t (a int)"));
    assert!(!is_extra("alter table t add column a int"));
    assert!(!is_extra("drop table t"));
    assert!(!is_extra("commit"));
    assert!(is_extra("create extension hstore"));
    assert!(!is_extra("set search_path to a"));
}

#[test]
fn refresh_matview_forms() {
    assert_eq!(
        ok("REFRESH MATERIALIZED VIEW CONCURRENTLY s.v WITH NO DATA"),
        ExtraStatement::RefreshMaterializedView { name: name(&["s", "v"]), concurrently: true, with_data: false }
    );
    assert_eq!(
        ok("refresh materialized view v"),
        ExtraStatement::RefreshMaterializedView { name: name(&["v"]), concurrently: false, with_data: true }
    );
    assert_eq!(
        ok("REFRESH MATERIALIZED VIEW v WITH DATA"),
        ExtraStatement::RefreshMaterializedView { name: name(&["v"]), concurrently: false, with_data: true }
    );
    // "REFRESH MATERIALIZED VIEW v WITH NO" is 35 characters; end of input is position 36.
    let e = err("REFRESH MATERIALIZED VIEW v WITH NO");
    assert_eq!(e.message, "syntax error at end of input");
    assert_eq!(e.position, Some(36));
}

#[test]
fn reindex_option_list() {
    let ExtraStatement::Reindex { kind, options, name: target, concurrently } =
        ok("REINDEX (VERBOSE, tablespace pg_default) TABLE t")
    else {
        panic!("expected REINDEX");
    };
    assert_eq!(kind, ReindexKind::Table);
    assert_eq!(target, Some(name(&["t"])));
    assert!(!concurrently);
    let names: Vec<&str> = options.iter().map(|o| o.name.as_str()).collect();
    assert_eq!(names, ["VERBOSE", "TABLESPACE"]);
    assert_eq!(options[1].value.as_deref(), Some("pg_default"));
}

#[test]
fn reindex_forms() {
    assert_eq!(
        ok("REINDEX DATABASE CONCURRENTLY"),
        ExtraStatement::Reindex { kind: ReindexKind::Database, options: Vec::new(), name: None, concurrently: true }
    );
    assert_eq!(
        ok("REINDEX TABLE s.t"),
        ExtraStatement::Reindex { kind: ReindexKind::Table, options: Vec::new(), name: Some(name(&["s", "t"])), concurrently: false }
    );
    assert_eq!(
        ok("REINDEX SCHEMA x"),
        ExtraStatement::Reindex { kind: ReindexKind::Schema, options: Vec::new(), name: Some(name(&["x"])), concurrently: false }
    );
    assert_eq!(
        ok("REINDEX SYSTEM"),
        ExtraStatement::Reindex { kind: ReindexKind::System, options: Vec::new(), name: None, concurrently: false }
    );
    let e = err("REINDEX SCHEMA");
    assert_eq!(e.message, "syntax error at end of input");
    assert_eq!(e.position, Some(15));
    let e = err("REINDEX TABLE t extra");
    assert_eq!(e.message, "syntax error at or near \"extra\"");
    assert_eq!(e.position, Some(17));
}

#[test]
fn cluster_forms() {
    assert_eq!(ok("CLUSTER"), ExtraStatement::Cluster { table: None, index: None, verbose: false });
    assert_eq!(ok("CLUSTER (VERBOSE OFF, VERBOSE)"), ExtraStatement::Cluster { table: None, index: None, verbose: true });
    assert_eq!(
        ok("CLUSTER VERBOSE i ON t"),
        ExtraStatement::Cluster { table: Some(name(&["t"])), index: Some(ident("i")), verbose: true }
    );
    assert_eq!(
        ok("CLUSTER t USING i"),
        ExtraStatement::Cluster { table: Some(name(&["t"])), index: Some(ident("i")), verbose: false }
    );
    assert_eq!(ok("CLUSTER t"), ExtraStatement::Cluster { table: Some(name(&["t"])), index: None, verbose: false });
    assert_eq!(ok("CLUSTER VERBOSE"), ExtraStatement::Cluster { table: None, index: None, verbose: true });
    assert_eq!(
        ok("CLUSTER (VERBOSE OFF) t"),
        ExtraStatement::Cluster { table: Some(name(&["t"])), index: None, verbose: false }
    );
    let e = err("CLUSTER (Bogus) t");
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "unrecognized CLUSTER option \"bogus\"");
    assert_eq!(e.position, Some(10));
}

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
