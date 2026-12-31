use super::super::*;

#[test]
fn bare_view_option_name_parses_as_true_option() {
    let view = parse("CREATE VIEW sbx WITH (security_barrier, check_option = local) AS SELECT 1").expect("parse");
    assert!(matches!(view[0].as_ast(), Some(Statement::CreateView { .. })));
    let text = Tokenizer::new(&PostgreSqlDialect {}, "CREATE VIEW v WITH (security_barrier) AS SELECT 1")
        .tokenize_with_location()
        .expect("tokenize");
    let out = bare_view_options(&text);
    let eq = out.iter().filter(|t| matches!(t.token, Token::Eq)).count();
    assert_eq!(eq, 1);
    let untouched = Tokenizer::new(&PostgreSqlDialect {}, "CREATE TABLE t (a int) WITH (fillfactor)")
        .tokenize_with_location()
        .expect("tokenize");
    assert_eq!(bare_view_options(&untouched).len(), untouched.len());
}

#[test]
fn unnamed_procedure_params_get_marker_only_when_type_only() {
    let toks = Tokenizer::new(&PostgreSqlDialect {}, "CREATE PROCEDURE p(integer, IN x int, double precision, t DEFAULT 1)")
        .tokenize_with_location()
        .expect("tokenize");
    let mut markers = Vec::new();
    let out = unnamed_procedure_params(&toks, &mut markers);
    let marked: Vec<String> = out
        .iter()
        .enumerate()
        .filter(|(_, t)| {
            matches!(&t.token, Token::Word(w) if w.value == crate::table_layout::UNNAMED_PARAM_PLACEHOLDER)
                && markers.iter().any(|m| m.span == t.span && m.marker == crate::table_layout::SyntaxMarker::UnnamedParam)
        })
        .map(|(i, _)| match &out[i + 1].token {
            Token::Word(w) => w.value.clone(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(marked, vec!["integer".to_string(), "double".to_string(), "t".to_string()]);
}

#[test]
fn create_rule_action_list_semicolons_do_not_split() {
    // `DO ALSO ( stmt; stmt )`: the semicolon inside the parentheses belongs to the rule.
    let sql = "CREATE RULE r AS ON UPDATE TO t DO ALSO (UPDATE u SET a = 1; UPDATE v SET b = 2); SELECT 1";
    let toks = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokenize");
    let ranges = split_statements(&toks);
    assert_eq!(ranges.len(), 2);
    let (first, last) = ranges[0];
    assert!(matches!(&toks[first].token, Token::Word(w) if w.value == "CREATE"));
    assert!(matches!(&toks[last - 1].token, Token::RParen));
}



#[test]
fn json_unique_keys_clause_parses() {
    assert!(parse("SELECT JSON_OBJECTAGG(k : v ABSENT ON NULL WITH UNIQUE KEYS) FROM t").is_ok());
    assert!(parse("SELECT JSON_OBJECT('a' VALUE 1 WITHOUT UNIQUE KEYS)").is_ok());
    assert!(parse("CREATE UNIQUE INDEX i ON t (a)").is_ok());
}



#[test]
fn sql_json_table_alias_is_not_mistaken_for_a_cte() {
    let sql = r#"SELECT * FROM JSON_VALUE('{"n":7}', '$.n' RETURNING int) AS materialized(n)"#;
    assert!(parse(sql).is_ok(), "{sql}");
}

#[test]
fn a_cte_may_be_named_like_a_json_function() {
    for name in ["json_value", "json_query", "json_table", "json", "json_object"] {
        for sql in [
            format!("WITH {name}(a) AS (SELECT 1) SELECT a FROM {name}"),
            format!("WITH RECURSIVE {name}(a) AS MATERIALIZED (SELECT 1) SELECT a FROM {name}"),
            format!("WITH first AS (SELECT 1), {name}(a) AS NOT MATERIALIZED (SELECT 1) SELECT a FROM {name}"),
        ] {
            assert!(parse(&sql).is_ok(), "{sql}");
        }
    }
}

#[test]
fn returning_with_old_new_alias_parses() {
    assert!(parse("DELETE FROM t RETURNING WITH (OLD AS o, NEW AS n) o.a, n.a").is_ok());
    let r = parse("DELETE FROM t RETURNING WITH (OLD o) o.a");
    assert!(matches!(r, Err(ref e) if e.message == "syntax error at or near \"o\""));
}


#[test]
fn cte_search_and_cycle_clauses_parse() {
    for tail in [
        "SEARCH BREADTH FIRST BY id SET o",
        "CYCLE id SET c USING p",
        "SEARCH DEPTH FIRST BY id, x SET o CYCLE id SET c TO 'Y' DEFAULT 'N' USING p",
    ] {
        let sql = format!("WITH RECURSIVE s(id, x) AS (SELECT 1, 2 UNION ALL SELECT id, x FROM s) {tail} SELECT * FROM s");
        assert!(parse(&sql).is_ok(), "{sql}");
    }
}

#[test]
fn create_table_of_type_parses() {
    for sql in ["CREATE TABLE tt OF pt", "CREATE TEMP TABLE IF NOT EXISTS s.tt OF pt (a WITH OPTIONS NOT NULL)"] {
        assert!(parse(sql).is_ok(), "{sql}");
    }
}

#[test]
fn select_into_takes_an_empty_target_list() {
    for sql in ["SELECT INTO t FROM s", "WITH q AS (SELECT 1) SELECT INTO TEMP TABLE t FROM q", "SELECT INTO t"] {
        let stmt = parse(sql).expect("parse");
        let Some(Statement::Query(q)) = stmt[0].as_ast() else { panic!("{sql}") };
        assert!(matches!(&*q.body, sqlparser::ast::SetExpr::Select(s) if s.projection.is_empty() && s.into.is_some()), "{sql}");
    }
}

#[test]
fn the_operator_right_of_or_overlaps_ends_where_its_characters_do() {
    assert!(parse("SELECT box '(1,1),(0,0)' &>box '(1,1),(0,0)', a &>b, a &>/*x*/ b FROM t").is_ok());
    assert!(parse("CREATE OPERATOR CLASS c FOR TYPE box USING gist AS OPERATOR 4 &>, OPERATOR 5 >>").is_ok());
}

#[test]
fn storage_parameters_may_have_a_namespace_and_no_value() {
    let options = |sql: &str| match parse(sql).expect("parse")[0].as_ast() {
        Some(Statement::CreateTable(ct)) => ct.table_options.to_string(),
        Some(Statement::AlterTable(a)) => a.operations.iter().map(|o| o.to_string()).collect(),
        Some(Statement::CreateIndex(i)) => i.with.iter().map(|o| o.to_string()).collect::<Vec<_>>().join(", "),
        _ => panic!("{sql}"),
    };
    assert_eq!(
        options("CREATE TABLE t (a int) WITH (fillfactor, toast.autovacuum_enabled, nn.x = 2)"),
        "WITH (fillfactor = true, \"toast.autovacuum_enabled\" = true, \"nn.x\" = 2)"
    );
    assert_eq!(options("ALTER TABLE t SET (autovacuum_enabled, fillfactor = 32)"), "SET (autovacuum_enabled = true, fillfactor = 32)");
    assert_eq!(options("CREATE INDEX i ON t (a) WITH (nn.fillfactor = 2, fastupdate)"), "\"nn.fillfactor\" = 2, fastupdate = true");
    assert!(parse("CREATE TABLE p1 PARTITION OF p FOR VALUES WITH (MODULUS 4, REMAINDER 0)").is_ok());
}

#[test]
fn typed_element_list_takes_no_as_and_fails_at_that_as() {
    // gram.y: `(a int)` is the table-element form, which cannot be followed by AS (oracle: at or near "as").
    let err = parse("CREATE TABLE w (a int) AS SELECT 1").err().expect("typed list takes no AS");
    assert_eq!(err.message, "syntax error at or near \"AS\"");
    assert_eq!(err.position, Some(24));
    let err = parse("CREATE TABLE w(a int) WITH (fillfactor=10) AS SELECT 1").err().expect("WITH does not change it");
    assert_eq!(err.message, "syntax error at or near \"AS\"");
    // A bare name list is still a CTAS column list.
    assert!(parse("CREATE TABLE w (a) AS SELECT 1").is_ok());
}

#[test]
fn ctas_with_column_name_list_parses_as_untyped_columns() {
    let stmt = parse("CREATE TEMP TABLE temptest (col) ON COMMIT DELETE ROWS AS SELECT 1").expect("parse");
    assert!(matches!(stmt[0].as_ast(), Some(Statement::CreateTable(ct)) if ct.columns.len() == 1 && ct.query.is_some()));
    assert!(parse("CREATE TABLE renamed (a, b) AS SELECT 1 AS x, 'two' AS y").is_ok());
    for sql in ["CREATE TEMP TABLE g AS SELECT lower(a) AS b FROM t", "CREATE TABLE s.g AS SELECT f(a, b) AS c"] {
        let stmt = parse(sql).expect("parse");
        assert!(matches!(stmt[0].as_ast(), Some(Statement::CreateTable(ct)) if ct.columns.is_empty()), "{sql}");
    }
}

#[test]
fn create_domain_null_constraints_and_late_default() {
    for sql in [
        "CREATE DOMAIN d AS int NOT NULL DEFAULT NULL",
        "CREATE DOMAIN d AS int DEFAULT 1 NOT NULL CHECK (VALUE > 0)",
        "CREATE DOMAIN d AS int CONSTRAINT c NOT NULL NULL",
        "CREATE DOMAIN d varchar(5)",
        "CREATE DOMAIN s.d int NOT NULL",
        "CREATE DOMAIN positiveint int4 CHECK (VALUE > 0)",
    ] {
        let list = parse(sql).expect("parse");
        assert!(matches!(list[0].as_ast(), Some(Statement::CreateDomain(_))), "{sql}");
    }
}

/// A qualifier word after a period is a field of a function name in the DEFAULT, not a constraint.
/// The comma of `ARRAY[1, 2]` is not a table element: the NOT NULL NO INHERIT attribute moves behind column `a`.
#[test]
fn not_null_no_inherit_after_an_array_literal_names_the_column() {
    let sql = "CREATE TABLE t (a integer[] DEFAULT ARRAY[1, 2] NOT NULL NO INHERIT, b int)";
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokenizes");
    let words: Vec<String> = column_not_null_no_inherit(tokens).iter().filter_map(|t| bare_word(&t.token)).collect();
    assert!(words.windows(5).any(|w| w.join(" ") == "NOT NULL A NO INHERIT"), "{words:?}");
}

/// PostgreSQL 18.6 accepts a NOT NULL NO INHERIT column constraint on a column added by ALTER TABLE.
#[test]
fn alter_add_column_not_null_no_inherit_parses() {
    for sql in [
        "ALTER TABLE tb ADD COLUMN a integer NOT NULL NO INHERIT",
        "ALTER TABLE tb ADD COLUMN c integer[] DEFAULT ARRAY[1, 2] NOT NULL NO INHERIT",
    ] {
        assert!(parse(sql).is_ok(), "{sql}");
    }
}

#[test]
fn domain_default_with_a_qualified_function_keeps_the_call() {
    for sql in [
        "CREATE DOMAIN d AS integer DEFAULT public.generated()",
        "CREATE DOMAIN d AS integer DEFAULT public.generated() NOT NULL",
        "CREATE DOMAIN d AS integer NOT NULL DEFAULT public.generated()",
    ] {
        let list = parse(sql).expect("parse");
        assert!(matches!(list[0].as_ast(), Some(Statement::CreateDomain(_))), "{sql}");
    }
}

#[test]
fn drop_domain_name_list_parses_as_drop_type_rewrite() {
    let list = parse("DROP DOMAIN IF EXISTS d_two, no_such_domain").expect("parse");
    assert!(matches!(list[0].as_ast(), Some(Statement::Drop { .. })));
    let single = parse("DROP DOMAIN d_one").expect("parse");
    assert!(matches!(single[0].as_ast(), Some(Statement::DropDomain(_))));
    assert!(is_drop_domain_text("  drop /* c */ domain d"));
}

#[test]
fn table_command_rejects_where_but_allows_order_by() {
    assert!(parse("TABLE t ORDER BY id LIMIT 2").is_ok());
    assert!(parse("TABLE s.t").is_ok());
    let err = parse("TABLE t WHERE id = 1").err().map(|e| e.into_inner().message);
    assert_eq!(err.as_deref(), Some("syntax error at or near \"WHERE\""));
}

#[test]
fn invalid_grant_privilege_forms_report_pg_errors() {
    let lang = parse_one("GRANT EXECUTE ON LANGUAGE sql TO r").err().map(|e| (e.sqlstate.code().to_string(), e.into_inner().message));
    assert_eq!(lang, Some(("0LP01".to_string(), "invalid privilege type EXECUTE for language".to_string())));
    let col = parse_one("GRANT DELETE (a) ON t TO r").err().map(|e| (e.sqlstate.code().to_string(), e.into_inner().message));
    assert_eq!(col, Some(("0LP01".to_string(), "invalid privilege type DELETE for column".to_string())));
    assert!(parse_one("GRANT TEMP ON SCHEMA s TO r").is_ok());
}

#[test]
fn tables_named_like_routine_keywords_keep_every_target() {
    // PG gram.y: `routine`, `function` and `procedure` are unreserved; before `.` or `,` they name a table.
    assert!(parse_one("GRANT SELECT ON routine.t, public.u TO r").is_ok());
    assert!(grant_further_routines("GRANT SELECT ON routine.t, public.u TO r").is_empty());
    assert!(grant_further_routines("REVOKE SELECT ON function, public.u FROM r").is_empty());
    assert!(grant_further_routines("GRANT SELECT ON procedure TO r").is_empty());
    assert_eq!(grant_further_routines("GRANT EXECUTE ON ROUTINE routine.f(), public.g TO r").len(), 1);
}

#[test]
fn later_routine_names_are_syntax_checked_before_they_are_removed() {
    // PG gram.y `function_with_argtypes`: each later routine is `func_name [ ( args ) ]`; the error names the
    // first token that is not part of it, at its position.
    let err = |sql: &str| parse_one(sql).err().map(|e| { let e = e.into_inner(); (e.sqlstate.code().to_string(), e.message, e.position) });
    let syntax = |at: &str, pos: u32| Some(("42601".to_string(), format!("syntax error at or near \"{at}\""), Some(pos)));
    assert_eq!(err("GRANT EXECUTE ON FUNCTION f(), 42 TO PUBLIC"), syntax("42", 32));
    assert_eq!(err("GRANT EXECUTE ON FUNCTION f(), g x TO r"), syntax("x", 34));
    assert_eq!(err("GRANT EXECUTE ON ROUTINE f(), g. TO r"), syntax("TO", 34));
    assert_eq!(err("GRANT EXECUTE ON FUNCTION f(), TO r"), syntax("TO", 32));
    assert!(parse_one("GRANT EXECUTE ON FUNCTION f(), \"public\".g(int), h TO r").is_ok());
}

#[test]
fn empty_routine_signature_entry_is_a_syntax_error() {
    // PG gram.y: `func_args` takes no empty entries; only `f()` names a routine with no arguments.
    let err = |sql: &str| parse_one(sql).err().map(|e| (e.sqlstate.code().to_string(), e.into_inner().message));
    let syntax = |at: &str| Some(("42601".to_string(), format!("syntax error at or near \"{at}\"")));
    assert_eq!(err("GRANT EXECUTE ON FUNCTION f(, int) TO r"), syntax(","));
    assert_eq!(err("GRANT EXECUTE ON FUNCTION f(int,) TO r"), syntax(")"));
    assert!(parse_one("GRANT EXECUTE ON FUNCTION f() TO r").is_ok());
    assert!(parse_one("GRANT EXECUTE ON FUNCTION f(OUT x int, int) TO r").is_ok());
}

#[test]
fn malformed_routine_signature_entry_is_not_the_empty_signature() {
    // PostgreSQL 18.6: `f(IN)` and `f(OUT)` are syntax errors at ")"; `f(1 int)` at "1". `f(OUT int)` is `f()`.
    let err = |sql: &str| parse_one(sql).err().map(|e| (e.sqlstate.code().to_string(), e.into_inner().message));
    let syntax = |at: &str| Some(("42601".to_string(), format!("syntax error at or near \"{at}\"")));
    assert_eq!(err("GRANT EXECUTE ON FUNCTION f(IN) TO r"), syntax(")"));
    assert_eq!(err("GRANT EXECUTE ON FUNCTION f(OUT) TO r"), syntax(")"));
    assert_eq!(err("GRANT EXECUTE ON FUNCTION f(1 int) TO r"), syntax("1"));
    assert_eq!(err("REVOKE EXECUTE ON FUNCTION f(IN) FROM r"), syntax(")"));
    assert_eq!(err("GRANT EXECUTE ON FUNCTION f(IN, int) TO r"), syntax(","));
    assert_eq!(err("GRANT EXECUTE ON FUNCTION f(int, OUT) TO r"), syntax(")"));
    assert_eq!(err("GRANT EXECUTE ON FUNCTION f(int, 2 text) TO r"), syntax("2"));
    assert!(parse_one("GRANT EXECUTE ON FUNCTION f(OUT int) TO r").is_ok());
    assert!(parse_one("GRANT EXECUTE ON FUNCTION f(IN int) TO r").is_ok());
}

#[test]
fn index_include_rejects_expressions_but_not_names() {
    assert!(parse("CREATE INDEX i ON t (include(lower(a)))").is_ok());
    assert!(parse("CREATE INDEX i ON t (a) WHERE include(lower(a))").is_ok());
    let err = parse_one("CREATE INDEX i ON t (x) INCLUDE (lower(y))").err().map(|e| (e.sqlstate.code().to_string(), e.into_inner().message));
    assert_eq!(err, Some(("0A000".to_string(), "expressions are not supported in included columns".to_string())));
    assert!(parse_one("CREATE INDEX i ON t (x) INCLUDE (y, z)").is_ok());
    assert!(parse_one("CREATE INDEX i ON t (x) INCLUDE (lower)").is_ok());
    assert!(parse_one("CREATE UNIQUE INDEX i ON t (x) INCLUDE (lower(y))").is_err());
    // `index` is an unreserved word, so it can name a table; this is not an index statement.
    assert!(parse_one("CREATE TABLE index AS SELECT (1) AS a, include(abs(2)) AS b").is_ok());
}

#[test]
fn maintain_privilege_is_marked_only_in_privilege_lists() {
    let toks = |sql: &str| {
        let dialect = PostgreSqlDialect {};
        Tokenizer::new(&dialect, sql).tokenize_with_location().unwrap_or_default()
    };
    let marked = |sql: &str| maintain_privilege_marker(&toks(sql), &mut Vec::new()).len() != toks(sql).len();
    assert!(marked("REVOKE MAINTAIN ON t FROM r"));
    assert!(marked("GRANT SELECT, MAINTAIN ON t TO r"));
    assert!(!marked("GRANT maintain TO r"));
    assert!(!marked("GRANT SELECT (maintain) ON t TO r"));
}

#[test]
fn type_and_domain_grants_parse_and_notify_accepts_dollar_payload() {
    for sql in ["GRANT USAGE ON TYPE public.e TO r", "REVOKE USAGE ON DOMAIN public.d FROM PUBLIC"] {
        assert!(parse_one(sql).is_ok(), "{sql}");
    }
    // A table named type is still a table.
    let table = parse_one("GRANT SELECT ON type TO r").err();
    assert!(!table.is_some_and(|e| e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED));
    assert!(parse_one("NOTIFY ch, $$dollar 'quoted' payload$$").is_ok());
    assert!(parse_one("NOTIFY ch, U&'\\0061'").is_ok());
}

#[test]
fn grant_routine_keyword_is_read_from_text() {
    assert_eq!(grant_routine_text("GRANT EXECUTE ON ROUTINE f TO r"), Some("routine"));
    assert_eq!(grant_routine_text("REVOKE EXECUTE ON ALL ROUTINES IN SCHEMA s FROM PUBLIC"), Some("all routines"));
    assert_eq!(grant_routine_text("GRANT EXECUTE ON ALL PROCEDURES IN SCHEMA s TO r"), Some("all procedures"));
    assert_eq!(grant_routine_text("GRANT SELECT ON routine TO r"), None);
    assert_eq!(grant_routine_text("GRANT EXECUTE ON FUNCTION f TO r"), None);
}

#[test]
fn create_schema_if_not_exists_takes_no_elements() {
    let e = parse("CREATE SCHEMA IF NOT EXISTS s20 CREATE SEQUENCE seq20").err().expect("unsupported");
    assert_eq!(e.sqlstate.code(), "0A000");
    assert_eq!(e.message, "CREATE SCHEMA IF NOT EXISTS cannot include schema elements");
    assert_eq!(e.position, Some(33));
}

#[test]
fn a_query_at_the_bottom_of_a_deep_join_keeps_its_parentheses() {
    let sql = format!(
        "SELECT 1 FROM {}(SELECT a.id FROM a JOIN b USING (id)) JOIN c ON true){}",
        "(".repeat(17),
        " JOIN d ON true)".repeat(16)
    );
    let toks = Tokenizer::new(&PostgreSqlDialect {}, &sql).tokenize_with_location().expect("tokenizes");
    let kept: String = unwrap_left_joins(toks).iter().map(|t| t.token.to_string()).collect();
    assert!(kept.contains("(SELECT a.id FROM a JOIN b USING (id)) JOIN c"), "{kept}");
    parse(&sql).expect("parses");
}

#[test]
fn pg_lexical_forms_are_normalized() {
    let norm = |sql: &str| -> String {
        let toks = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokenizes");
        pg_lexical_tokens(toks).iter().map(|t| t.token.to_string()).collect()
    };
    assert_eq!(norm("select 0b_10_01, 0O273"), "select 0b_10_01, 0O273");
    assert_eq!(norm("select 'foo'\n'bar'"), "select 'foobar'");
    assert_eq!(norm("select 'foo' 'bar'"), "select 'foo' 'bar'");
    assert_eq!(norm("select 1 isnull, 2 NOTNULL"), "select 1 IS NULL, 2 IS NOT NULL");
    assert_eq!(norm("select isnull(1)"), "select isnull(1)");
    assert_eq!(norm("select 0b12"), "select 0b12");
}

#[test]
fn doc_lexical_and_call_forms_parse() {
    assert!(parse("SELECT 0XFFFF, 0x42f").is_ok());
    let e = parse("SELECT 1__0").err().expect("junk");
    assert_eq!(e.message, "trailing junk after numeric literal at or near \"1__0\"");
    assert!(parse("SELECT OPERATOR(pg_catalog.@) '-4.5', 1 OPERATOR(pg_catalog.+) 2, OPERATOR(pg_catalog.-) 5").is_ok());
    // A subscript takes any a_expr: an other-level operator inside `[ ]` does not end it early.
    assert!(parse("SELECT (ARRAY[10, 20, 30])[3 OPERATOR(pg_catalog.-) 1], (ARRAY[10, 20, 30])[1 | 0]").is_ok());
    assert!(parse("SELECT ARRAY[1 OPERATOR(pg_catalog.+) 1, 5], (ARRAY[1, 2])[1:2]").is_ok());
    assert!(parse("SELECT f(a := 1, b := 2)").is_ok());
    assert!(parse("CREATE TABLE u_t (U&\"d\\0061t\\+000061\" int4)").is_ok());
    assert!(parse("SELECT 1 AS U&\"a!!b\" UESCAPE '!'").is_ok());
    let e = parse("SELECT U&\"x\\zz\"").err().expect("bad escape");
    assert_eq!(e.sqlstate.code(), "42601");
    assert!(parse("ALTER TABLE fk ALTER CONSTRAINT fk_ne ENFORCED").is_ok());
    assert!(parse("ALTER TABLE fk ALTER CONSTRAINT fk_ne NO INHERIT").is_ok());
    let e = parse("ALTER TABLE fk ALTER CONSTRAINT fk_ne NOT VALID").err().expect("refused");
    assert_eq!(e.sqlstate.code(), "0A000");
    // PostgreSQL 18.6: `NO` is only `NO INHERIT`; the error names the word after it.
    let e = parse("ALTER TABLE fk ALTER CONSTRAINT fk_ne NO DEFERRABLE").err().expect("refused");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42601", "syntax error at or near \"DEFERRABLE\""));
    let e = parse("ALTER TABLE fk ALTER CONSTRAINT fk_ne NO").err().expect("refused");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42601", "syntax error at end of input"));
}

#[test]
fn join_using_alias_parses() {
    assert_eq!(parse("select * from a join b using (i) as x where x.i = 1").expect("parses").len(), 1);
    // The alias is a `ColId`: a quoted or column-name keyword, not a reserved or type-function one.
    for alias in ["\"select\"", "between"] {
        let sql = format!("select * from a join b using (i) as {alias}");
        assert_eq!(parse(&sql).expect(&sql).len(), 1, "{sql}");
    }
    for alias in ["SeLeCt", "left"] {
        let err = parse(&format!("select * from a join b using (i) as {alias}")).expect_err(alias);
        assert_eq!(err.message, format!("syntax error at or near \"{alias}\""));
        assert_eq!(err.position, Some(37));
    }
}

#[test]
fn rows_from_and_paren_star_parse() {
    for sql in [
        "select * from rows from (generate_series(1,3), generate_series(10,11)) with ordinality as g(i,j,o)",
        "select * from rows from (json_to_recordset('[]') as (a integer, b numeric(10,2)), generate_series(1,3)) as x(p,q,r,s)",
        "select (c).* from t c",
        "select (f(x)).* from t",
        "select a, rows from (select 1 as rows) s",
    ] {
        assert_eq!(parse(sql).expect(sql).len(), 1, "{sql}");
    }
}
#[test]
fn pg_only_clauses_reach_the_ast() {
    for sql in [
        "DROP INDEX CONCURRENTLY IF EXISTS i",
        "COMMENT ON TABLE t IS $$a 'b' -- c$$",
        "CREATE FUNCTION f(int) RETURNS int LANGUAGE sql IMMUTABLE COST 7 AS 'select $1'",
        "CREATE FUNCTION f(int) RETURNS SETOF int LANGUAGE sql ROWS 5 NOT LEAKPROOF AS 'select $1'",
        "CREATE PROCEDURE p(x t.id%TYPE, y s.t.label%TYPE) LANGUAGE sql AS 'select 1'",
        "CREATE RECURSIVE VIEW public.v (n) AS VALUES (1) UNION ALL SELECT n+1 FROM v WHERE n < 100",
    ] {
        assert_eq!(parse(sql).expect(sql).len(), 1, "{sql}");
    }
}

#[test]
fn drop_index_concurrently_rejects_lists_and_cascade() {
    for sql in ["DROP INDEX CONCURRENTLY a, b", "DROP INDEX CONCURRENTLY a CASCADE"] {
        let e = parse(sql).err().expect(sql);
        assert_eq!(e.sqlstate, pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "{sql}");
    }
}

#[test]
fn legacy_operator_options_are_not_syntax_errors() {
    // The obsolete SORT1/LTCMP options parse; the catalog layer rejects them.
    assert!(parse("CREATE OPERATOR ## (LEFTARG = int8, PROCEDURE = f, SORT1 = int8lt, LTCMP = int8lt)").is_ok());
}

#[test]
fn recursive_view_with_check_option_is_rejected() {
    let e = parse("CREATE RECURSIVE VIEW v (n) AS VALUES (1) WITH CHECK OPTION").err().expect("rejected");
    assert_eq!(e.message, "WITH CHECK OPTION not supported on recursive views");
}
