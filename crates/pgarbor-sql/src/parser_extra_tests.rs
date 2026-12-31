use super::*;
use pgarbor_common::{PgError, SqlState};
use sqlparser::ast::{Expr, ObjectName};
use crate::extra_stmt::{
    AlterDatabaseAction, AlterDomainAction, AlterMatViewAction,
    AlterSequenceAction, ColumnAttrAction, DatabaseOption, DatabaseOptionValue, DefaultAclObject,
    GrantedRole, MaintenanceTarget, MatViewCmd, ReindexKind, RelOptionAction, RoleOptionAst,
    RoleStmtKind, RoutineSetting, SequenceOptionAst, TxnCommandKind,
};
use pgarbor_catalog::ddl::spec::IndexColumnSpec;
use pgarbor_catalog::ddl::tablespace::MovedKind;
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
    parse_extra(lex(sql), &src, &mut Vec::new())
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


#[path = "parser_extra_tests_more.rs"]
mod more;
