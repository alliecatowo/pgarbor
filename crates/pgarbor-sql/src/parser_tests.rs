use super::*;

/// The tokens of `sql` after `not_valid_last`: unquoted words upper-cased, brackets and commas as written.
fn tokens_after_not_valid_last(sql: &str) -> Vec<String> {
    let dialect = PostgreSqlDialect {};
    let tokens = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenizes");
    not_valid_last(tokens)
        .iter()
        .filter_map(|t| match &t.token {
            Token::LParen => Some("(".to_string()),
            Token::RParen => Some(")".to_string()),
            Token::Comma => Some(",".to_string()),
            other => bare_word(other),
        })
        .collect()
}

#[test]
fn column_unique_takes_no_enforceability() {
    let sql = "CREATE TABLE UNIQUE_NOTEN_TBL(i int UNIQUE NOT ENFORCED);";
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("tokenizes");
    let err = misplaced_key_enforced(&tokens, &SourceMap::new(sql)).expect_err("misplaced");
    assert_eq!(err.message, "misplaced NOT ENFORCED clause");
    assert_eq!(err.position, Some(44));
    let table = "CREATE TABLE t(i int, UNIQUE (i) NOT ENFORCED)";
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, table).tokenize_with_location().expect("tokenizes");
    assert!(misplaced_key_enforced(&tokens, &SourceMap::new(table)).is_ok());
}

#[test]
fn not_valid_moves_after_the_other_attributes_of_its_action() {
    assert_eq!(
        tokens_after_not_valid_last("ALTER TABLE t ADD CONSTRAINT c FOREIGN KEY (a) REFERENCES p NOT VALID NOT ENFORCED, ADD CHECK (true)"),
        ["ALTER", "TABLE", "T", "ADD", "CONSTRAINT", "C", "FOREIGN", "KEY", "(", "A", ")", "REFERENCES", "P", "NOT", "ENFORCED", "NOT", "VALID", ",", "ADD", "CHECK", "(", "TRUE", ")"]
    );
    // Without another attribute after it, `NOT VALID` stays where it is.
    assert_eq!(
        tokens_after_not_valid_last("ALTER TABLE t ADD CHECK (true) NOT VALID"),
        ["ALTER", "TABLE", "T", "ADD", "CHECK", "(", "TRUE", ")", "NOT", "VALID"]
    );
}

/// The storage-clause scan of `CREATE TABLE [AS]` stops at the AS that starts the query, so an unquoted
/// `tablespace` or `using` in the query's select list is a column.
#[test]
fn tablespace_word_in_a_select_list_is_a_column() {
    for sql in [
        "CREATE TABLE dst AS SELECT tablespace, id FROM src",
        "CREATE MATERIALIZED VIEW mv AS SELECT tablespace, id FROM src",
        "CREATE TABLE dst TABLESPACE pg_default AS SELECT tablespace, id FROM src",
    ] {
        assert!(parse(sql).is_ok(), "{sql}");
    }
}

#[test]
fn not_valid_inside_an_alter_column_expression_stays_put() {
    // `USING NOT valid NOT IN (true)` is an expression: the first NOT is not a constraint attribute.
    assert_eq!(
        tokens_after_not_valid_last("ALTER TABLE t ALTER COLUMN valid TYPE boolean USING NOT valid NOT IN (true)"),
        ["ALTER", "TABLE", "T", "ALTER", "COLUMN", "VALID", "TYPE", "BOOLEAN", "USING", "NOT", "VALID", "NOT", "IN", "(", "TRUE", ")"]
    );
}

/// Tokenize and split without running the extra-statement or AST parsers, so these tests do
/// not depend on `parser_extra` (SQL-02) or the syntax-error translation (SQL-03).
fn chunk_texts(sql: &str) -> Vec<(String, u32)> {
    let src = SourceMap::new(sql);
    let dialect = PostgreSqlDialect {};
    let tokens = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenizes");
    split_statements(&tokens)
        .into_iter()
        .map(|(s, e)| {
            let (b0, _) = token_bytes(&src, &tokens[s].span).expect("start");
            let (_, b1) = token_bytes(&src, &tokens[e - 1].span).expect("end");
            let pos = src.char_pos(tokens[s].span.start).expect("pos");
            (src.slice(b0, b1).to_string(), pos)
        })
        .collect()
}

#[test]
fn set_access_method_named_set_starts_no_second_clause() {
    let err = parse("ALTER TABLE t SET ACCESS METHOD set ACCESS METHOD heap").expect_err("syntax error");
    assert_eq!(err.sqlstate, pgarbor_common::SqlState::SYNTAX_ERROR);
    assert_eq!(err.message, "syntax error at or near \"ACCESS\"");
    assert!(parse("ALTER TABLE t SET ACCESS METHOD set").is_ok());
}

#[test]
fn splits_on_semicolons_with_positions() {
    assert_eq!(
        chunk_texts("select 1; select 2"),
        vec![("select 1".to_string(), 1), ("select 2".to_string(), 11)]
    );
}

#[test]
fn semicolons_inside_literals_do_not_split() {
    assert_eq!(chunk_texts("select ';'; select 2").len(), 2);
    assert_eq!(chunk_texts("select $$a;b$$").len(), 1);
    assert_eq!(chunk_texts("select 'x;y' /* ; */ ").len(), 1);
}

#[test]
fn empty_statements_are_dropped() {
    assert!(chunk_texts("").is_empty());
    assert!(chunk_texts(";;").is_empty());
    assert!(chunk_texts("-- c").is_empty());
    assert!(chunk_texts("  ;  -- c\n ; ").is_empty());
}

#[test]
fn position_counts_across_newlines() {
    let v = chunk_texts("select 1;\nselect from from");
    assert_eq!(v.len(), 2);
    assert_eq!(v[1], ("select from from".to_string(), 11));
}

#[test]
fn begin_atomic_body_is_one_statement() {
    let v = chunk_texts("create function f() returns int language sql begin atomic select 1; select 2; end");
    assert_eq!(v.len(), 1);
    assert!(v[0].0.ends_with("select 2; end"));
    let v = chunk_texts(
        "create or replace function f() returns int language sql begin atomic select case when true then 1 end; end; select 3",
    );
    assert_eq!(v.len(), 2);
    assert_eq!(v[1].0, "select 3");
}

#[test]
fn quoted_begin_atomic_does_not_join() {
    // Not a function header: the semicolon still splits.
    assert_eq!(chunk_texts("select 'begin atomic'; select 2").len(), 2);
}

/// Indirected SET targets and INSERT column entries are marked; subscripts in values, query bodies and
/// An indirected INSERT column entry is one marker identifier carrying its source text, so the
/// binder can parse the subscripts and fields; a whole column name is left alone.
#[test]
fn insert_column_entry_carries_its_source_text() {
    let sql = "insert into t (k, b[1:3], c . x, d) values (1, '{}', 5, 6)";
    let dialect = PostgreSqlDialect {};
    let toks = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenizes");
    let mut markers = Vec::new();
    let marked = mark_subscript_targets(&toks, &SourceMap::new(sql), &mut markers).expect("marks");
    let texts: Vec<String> = marked
        .iter()
        .filter_map(|t| match markers.iter().find(|m| m.span == t.span).map(|m| &m.marker) {
            Some(crate::table_layout::SyntaxMarker::InsertTarget(s)) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["b[1:3]".to_string(), "c . x".to_string()]);
}

/// WHERE clauses are expressions and stay as they are.
#[test]
fn subscripted_targets_are_marked_only_in_target_lists() {
    let marked = |sql: &str| -> bool {
        let dialect = PostgreSqlDialect {};
        let toks = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenizes");
        let mut markers = Vec::new();
        mark_subscript_targets(&toks, &SourceMap::new(sql), &mut markers)
            .expect("marks")
            .iter()
            .any(|t| {
                matches!(
                    markers.iter().find(|m| m.span == t.span).map(|m| &m.marker),
                    Some(
                        crate::table_layout::SyntaxMarker::SubscriptTarget
                            | crate::table_layout::SyntaxMarker::InsertTarget(_)
                    )
                )
            })
    };
    assert!(marked("update t set a[2] = 1, b[1:2][3] = 4 where k = 1"));
    assert!(marked("insert into t (k, b[1:3][1:3]) values (1, '{}')"));
    assert!(marked("insert into t (k, c.x) values (1, 5)"));
    assert!(marked("insert into t (k) values (1) on conflict (k) do update set b[1] = 2"));
    assert!(!marked("update t set c.x = 9 where a[1] = 2"));
    assert!(!marked("insert into t values (a[1])"));
    assert!(!marked("insert into t (select a[1] from u)"));
    assert!(!marked("select a[1], b[2:3] from t"));
    // EXPLAIN options come before the explained UPDATE, which is still a target list.
    assert!(marked("explain (verbose, costs off) update t set a[1].r = 1 where a[1].i > 0"));
    assert!(marked("explain analyze update t set a[1] = 1"));
    assert!(!marked("explain (verbose) select a[1] from t"));
}

/// `COLLATION FOR (expr)` becomes the call `pg_collation_for(expr)`; other `COLLATION` uses are untouched.
#[test]
fn index_if_not_exists_requires_name() {
    let e = parse("CREATE INDEX IF NOT EXISTS ON t (a)").err().expect("syntax error");
    assert_eq!(e.message, "syntax error at or near \"ON\"");
    assert_eq!(e.position, Some(28));
    assert!(parse("CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS i ON t (a)").is_ok());
}

#[test]
fn collation_for_rewrites_to_function_name() {
    let lex = |sql: &str| {
        Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("test SQL tokenizes")
    };
    let words = |toks: &[TokenWithSpan]| -> Vec<String> { toks.iter().filter_map(|t| bare_word(&t.token)).collect() };
    let out = collation_for_as_function(&lex("SELECT COLLATION FOR (1) AS c"));
    assert_eq!(words(&out), vec!["SELECT", "PG_COLLATION_FOR", "AS", "C"]);
    let plain = lex("SELECT collation_name FROM pg_collation");
    assert_eq!(collation_for_as_function(&plain).len(), plain.len());
}

/// `expr::type COLLATE name` parses (the cast and its operand are wrapped); a column-level `COLLATE` and a
/// `COLLATE` after a clause keyword are left alone.
#[test]
fn collate_after_cast_parses() {
    assert!(parse_one("SELECT NULL::text COLLATE \"C\" < 'a' COLLATE \"C\" AS c").is_ok());
    assert!(parse_one("SELECT array_sort('{b,a}'::text[] COLLATE \"C\")").is_ok());
    assert!(parse_one("SELECT lower(x)::varchar(5) COLLATE \"C\", (y)::text COLLATE \"C\" FROM t").is_ok());
    assert!(parse_one("SELECT 1::int::text COLLATE \"C\"").is_ok());
    assert!(parse_expr_text("(x = ('z'::text COLLATE \"C\"))").is_ok());
    let lex = |sql: &str| {
        Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().expect("test SQL tokenizes")
    };
    assert!(cast_collate_as_nested(&lex("CREATE TABLE t (a int, b text COLLATE \"C\")")).is_none());
    assert!(cast_collate_as_nested(&lex("SELECT a::text FROM t ORDER BY b COLLATE \"C\"")).is_none());
}

/// Expression elements of an ON CONFLICT inference list parse as gram.y's `index_elem` allows.
#[test]
fn clauses_sqlparser_cannot_read_parse() {
    for sql in [
        "select a from t group by distinct rollup(a), rollup(a)",
        "select a from t group by all a",
        "select a from t order by a fetch first (1 + 1) rows with ties",
        "select a from t offset 1 fetch next (2) rows only",
        "select sum(a) over (order by a range between '1' preceding and '1'::int following) from t",
        "with w as (select 1) insert into m(id) values (1) on conflict (id) where v > 0 do nothing",
    ] {
        assert!(parse(sql).is_ok(), "{sql}");
    }
}

#[test]
fn conflict_expression_elements_parse() {
    assert!(parse("insert into t values (21, 'QUINCE') on conflict (lower(fruit)) do update set fruit = excluded.fruit").is_ok());
    assert!(parse("insert into t values (1, 2) on conflict ((a + 1), b) do nothing").is_ok());
    // Ordering is left to analysis (42P10); an expression needs its parentheses.
    assert!(parse("insert into t values (1) on conflict ((a + 1) desc) do nothing").is_ok());
    let err = parse("insert into t values (1) on conflict (a + 1 desc) do nothing").err().expect("rejected");
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("42601", "syntax error at or near \"+\""));
}

#[test]
fn gist_siglen_is_recorded_per_key() {
    let stmts = parse("CREATE INDEX i ON d USING GIST (a, tsv tsvector_ops (siglen = 1024))").unwrap();
    assert_eq!(
        stmts[0].index_opclass_opts,
        vec![IndexOpclassOpts { key: 1, options: vec![("siglen".to_string(), "1024".to_string())] }]
    );
    let plain = parse("CREATE INDEX i ON d USING GIST (a tsvector_ops, b)").unwrap();
    assert!(plain[0].index_opclass_opts.is_empty());
}

/// GiST `tsvector_ops (siglen = n)`: range errors are 22023, `DEFAULT (..)` is a syntax error.
#[test]
fn gist_siglen_validation() {
    let code = |sql: &str| parse(sql).err().map(|e| e.sqlstate.code().to_string());
    assert_eq!(code("CREATE INDEX i ON d USING GIST (tsv tsvector_ops (siglen = 0))").as_deref(), Some("22023"));
    assert_eq!(code("CREATE INDEX i ON d USING GIST (tsv tsvector_ops (siglen = 2025))").as_deref(), Some("22023"));
    assert_eq!(code("CREATE INDEX i ON d USING GIST (tsv tsvector_ops (siglen = 'abc'))").as_deref(), Some("22023"));
    assert_eq!(code("CREATE INDEX i ON d USING GIST (tsv DEFAULT (siglen = 100))").as_deref(), Some("42601"));
    assert!(parse("CREATE INDEX i ON d USING GIST (tsv tsvector_ops (siglen = 2024))").is_ok());
    assert_eq!(code("CREATE INDEX i ON d (a) INCLUDE (lower(b))").as_deref(), Some("0A000"));
    assert!(parse("CREATE INDEX i ON d (a) INCLUDE (b, c)").is_ok());
    // Opclasses without an options support procedure reject any parameter list: GIN classes,
    // and the GiST tsquery_ops class.
    assert_eq!(code("CREATE INDEX i ON d USING GIN (tsv tsvector_ops (siglen = 10))").as_deref(), Some("22023"));
    assert_eq!(code("CREATE INDEX i ON d USING GIST (q tsquery_ops (siglen = 50))").as_deref(), Some("22023"));
}

/// SQL/JSON parse-analysis errors: WITH WRAPPER + OMIT QUOTES, bad top-level ON ERROR, double ORDINALITY.

/// Nested `GROUPING SETS`, `CUBE` and `ROLLUP` elements inside `GROUPING SETS` parse (flattened).
#[test]
fn nested_grouping_sets_parse() {
    for sql in [
        "SELECT sum(c) FROM t GROUP BY GROUPING SETS ((), GROUPING SETS ((), GROUPING SETS (())))",
        "SELECT a FROM t GROUP BY GROUPING SETS (a, GROUPING SETS (a, CUBE (b)))",
        "SELECT a FROM t GROUP BY GROUPING SETS (ROLLUP (a, (b, c)), d)",
    ] {
        assert!(parse(sql).is_ok(), "{sql}");
    }
}

/// `ON CONFLICT (cols) WHERE pred`, `substring(x SIMILAR p ESCAPE e)` and the SQL/XML call forms parse.
#[test]
fn conflict_where_substring_similar_and_xml_parse() {
    assert!(parse("insert into t values (1, true) on conflict (a) where ok do nothing").is_ok());
    assert!(parse("insert into t values (1, true) on conflict (a) where (ok and a > 0) do update set a = 2").is_ok());
    assert!(parse("select substring('foobar' similar '%#\"o_b#\"%' escape '#')").is_ok());
    assert!(parse("select 'a' similar to 'a' escape '#'").is_ok());
    assert!(parse("select xmlelement(name foo, xmlattributes('x' as bar)), xmlpi(name foo, 'bar')").is_ok());
}

#[test]
fn parse_column_unique_nulls_not_distinct() {
    let sql = "CREATE TABLE t (i int UNIQUE NULLS NOT DISTINCT, j int UNIQUE, k int UNIQUE NULLS DISTINCT)";
    assert!(parse_one(sql).is_ok());
}

#[test]
fn between_symmetric_and_trim_list_forms_parse() {
    assert!(parse("select 2 between symmetric 3 and 1, 2 not between symmetric (1 + 2) and 1").is_ok());
    assert!(parse("select x between symmetric 1 and 2 and y > 0 from t").is_ok());
    assert!(parse("select trim(both from 'ab', 'a'), trim(leading from 'ab'), trim(trailing 'ab', 'b')").is_ok());
    assert!(parse("select trim('a' from 'ab'), trim(both 'a' from 'ab'), trim('ab')").is_ok());
    assert!(parse("select substring('Thomas' for 2)").is_ok());
}

#[test]
fn stored_expr_text_applies_expression_rewrites() {
    for expr in [
        "TRIM(BOTH FROM x)",
        "TRIM(LEADING FROM x)",
        "TRIM(TRAILING FROM x)",
        "TRIM(BOTH FROM x, 'a')",
        "TRIM(LEADING x, 'a')",
        "TRIM(TRAILING x, 'a')",
        "TRIM(BOTH ' ' FROM TRIM(LEADING FROM x))",
        "(x AT LOCAL)",
        "now() AT LOCAL", "COLLATION FOR (x)", "COLLATION FOR (a || b)",
        "SUBSTRING(x SIMILAR '%#\"o_b#\"%' ESCAPE '#')",
        "SUBSTRING(TRIM(BOTH FROM x) SIMILAR 'a%' ESCAPE '#')",
        "x BETWEEN SYMMETRIC 3 AND 1", "x NOT BETWEEN SYMMETRIC (1 + 2) AND 1",
        "x BETWEEN SYMMETRIC TRIM(BOTH FROM a) AND TRIM(BOTH FROM b)",
        "2 BETWEEN SYMMETRIC CASE WHEN true AND true THEN 1 ELSE 0 END AND 3",
        "x + ANY (ARRAY[y * ANY (ARRAY[1])])",
        "EXISTS (SELECT 1 FROM CAST(x AS text))",
        "EXISTS (SELECT 1 FROM SUBSTRING(x FROM 1 FOR 2))",
        "EXISTS (SELECT 1 FROM COLLATION FOR (x))",
        "EXISTS (SELECT 1 FROM TRIM(BOTH FROM x))",
        "pg_catalog.substring(x, 1, 2)",
        "pg_catalog.trim(x)",
        "inet '10.0.0.1' = x",
        "oid '42' = y",
        "xid8 '7616' = z",
        "INTERVAL (3) '1 second'",
        "x[1 | 0]",
        "NOT EXISTS (SELECT 1) IS NULL",
        "f(a := 1)",
        "f(VARIADIC ARRAY[1, 2])",
        "(r).*",
        "t.* IS DISTINCT FROM u.*",
        "x = ANY (VALUES (1), (2))",
        "x = ANY ((SELECT 1 UNION SELECT 2))",
        "(x = ('z'::text COLLATE \"C\"))",
        "JSON_OBJECT('a': 1 WITH UNIQUE KEYS)",
        "XMLELEMENT(NAME foo, x)",
        "x *= y",
    ] {
        assert!(parse_expr_text(expr).is_ok(), "parse_expr_text failed for: {expr}");
    }
}

#[test]
fn window_frame_exclusion_parses() {
    assert!(parse("select sum(v) over (order by id rows between 1 preceding and 1 following exclude current row) from f").is_ok());
    assert!(parse("select sum(v) over (order by id groups current row exclude no others) from f").is_ok());
    assert!(parse("select sum(v) over (order by id range unbounded preceding exclude ties) from f").is_ok());
    assert!(parse("select sum(v) over (order by id exclude ties) from f").is_err());
    assert!(parse("select sum(v) over (rows between unbounded(1) preceding and unbounded.x following) from f").is_ok());
    assert!(parse("select sum(v) over (rows unbounded) from f").is_err());
}

#[test]
fn row_locking_strengths_parse_inside_and_outside_queries() {
    assert!(parse("select * from a, b for key share of a, b skip locked").is_ok());
    assert!(parse("create view v as select * from t for no key update").is_ok());
    assert!(parse("create table c as select * from t for key share of t").is_ok());
    // Refused when the query is analysed, after the errors that come first.
    assert!(parse("select * from t for update of public.t").is_ok());
    assert!(parse("select * from t for update of a.b.c.d").is_err());
}

#[path = "parser_tests_clauses.rs"]
mod clauses;
#[path = "parser_tests_ddl_grants.rs"]
mod ddl_grants;

mod tablesample_tests {
    use super::super::{follows_relation, mark_tablesample};
    use crate::source::SourceMap;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::tokenizer::Tokenizer;

    #[test]
    fn tablesample_as_a_column_label_is_left_alone() {
        for sql in [
            "SELECT 1 AS tablesample FROM (VALUES (1)) AS v(x)",
            "SELECT 1 tablesample FROM (VALUES (1)) AS v(x)",
            "SELECT v.tablesample FROM (SELECT 1) v",
        ] {
            let toks = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().unwrap_or_default();
            assert!(!toks.is_empty());
            let mut markers = Vec::new();
            let marked = mark_tablesample(toks.clone(), &SourceMap::new(sql), &mut markers);
            assert!(marked.is_ok_and(|out| out == toks) && markers.is_empty(), "{sql}");
        }
    }

    #[test]
    fn tablesample_follows_relations_only() {
        for (prefix, relation) in [
            ("FROM t", true),
            ("FROM s.t AS x(a, b)", true),
            ("FROM t * x", true),
            ("FROM ONLY (t) x(a)", true),
            ("FROM ONLY (t)", true),
            ("FROM (SELECT 1) AS q", false),
            ("FROM (SELECT 1) q(a)", false),
            ("FROM f(1)", false),
            ("JOIN generate_series(1, 2) g", false),
        ] {
            let toks = Tokenizer::new(&PostgreSqlDialect {}, prefix).tokenize_with_location().unwrap_or_default();
            assert!(!toks.is_empty());
            assert_eq!(follows_relation(&toks), relation, "{prefix}");
        }
    }
}

mod unnamed_column_definition_alias_tests {
    use super::super::parse_one;

    #[test]
    fn column_definitions_need_no_alias_name() {
        assert!(parse_one("SELECT * FROM public.f(111) AS (f1 int, f2 text)").is_ok());
        assert!(parse_one("WITH a(x) AS (SELECT 1), b(y) AS (VALUES (2)) SELECT * FROM a, b").is_ok());
    }
}

mod at_minus_tests {
    use super::super::*;

    #[test]
    fn at_minus_does_not_swallow_the_next_character() {
        for sql in ["SELECT 2 @- 3", "SELECT @-(-5)", "SELECT @- -5", "SELECT '@- ', 1 <@-2 /* @- */"] {
            let src = SourceMap::new(sql);
            let tokens = tokenize_batch(sql, &src).expect("tokenizes");
            let text: String = tokens
                .iter()
                .filter_map(|t| token_bytes(&src, &t.span).ok())
                .map(|(start, end)| src.slice(start, end))
                .collect();
            assert_eq!(text, sql);
        }
    }
}

mod operator_scan_tests {
    use super::super::*;

    #[test]
    fn comment_opener_ends_an_operator() {
        let sql = "select 1 ~/* x";
        let err = tokenize_batch(sql, &SourceMap::new(sql)).unwrap_err();
        assert_eq!(err.message, "unterminated /* comment at or near \"/* x\"");
        assert_eq!(err.position, Some(11));
    }

    #[test]
    fn every_comment_after_an_operator_is_split() {
        // Quotes in such a comment are not literals, and literals keep their text.
        for (sql, statements) in [
            ("select ~/*'*/ 1", 1),
            ("select 1 +--'\n2", 1),
            ("select 1 +/* /* ' */ */ 2, 3 -/*x*/- 4", 1),
            ("select a$$+/*'*/1 from (select 1 a$$) s", 1),
            ("select '~/*', \"+/*\", $q$ +/* $q$, e'\\' +/*'; select 2", 2),
        ] {
            assert_eq!(parse(sql).unwrap_or_else(|e| panic!("{sql}: {}", e.message)).len(), statements, "{sql}");
        }
        assert_eq!(parse(&"select ~/* x */ 1;".repeat(20_000)).expect("long batch").len(), 20_000);
        let sql = "select 1;\nselect é +/*y*/ 'z";
        let err = tokenize_batch(sql, &SourceMap::new(sql)).unwrap_err();
        assert_eq!(err.position, Some(27));
    }
}

mod language_grant_tests {
    #[test]
    fn language_grant_keeps_its_object_keyword() {
        assert_eq!(super::super::grant_routine_text("GRANT USAGE ON LANGUAGE l TO r"), Some("language"));
        assert_eq!(super::super::grant_routine_text("GRANT USAGE ON SCHEMA s TO r"), None);
    }
}

mod grant_object_kind_tests {
    use super::super::grant_routine_text;

    #[test]
    fn type_domain_and_large_object_grants_are_told_apart_from_tables_of_those_names() {
        assert_eq!(grant_routine_text("GRANT USAGE ON TYPE s.t TO r"), Some("type"));
        assert_eq!(grant_routine_text("REVOKE USAGE ON DOMAIN d FROM PUBLIC"), Some("domain"));
        assert_eq!(grant_routine_text("GRANT SELECT ON LARGE OBJECT 1, 2 TO r"), Some("large object"));
        assert_eq!(grant_routine_text("GRANT SELECT ON type TO r"), None);
        assert_eq!(grant_routine_text("GRANT SELECT ON large TO r"), None);
    }
}

mod continuation_tests {
    #[test]
    fn every_quoted_literal_kind_continues_on_a_new_line() {
        for sql in ["select E'a'\n'\\'b'", "select B'1'\n'0'", "select X'1'\n'f'", "select N'a'\n'b'", "select U&'a'\n'b'"] {
            assert!(super::super::parse(sql).is_ok(), "{sql}");
        }
        assert!(super::super::parse("select E'a' 'b'").is_err());
    }
}

mod grantee_and_index_tests {
    use super::super::*;

    #[test]
    fn public_first_grantee_and_qualified_index_function_parse() {
        for sql in [
            "REVOKE SELECT ON t FROM PUBLIC, r1",
            "GRANT SELECT ON t TO public, r1",
            "CREATE INDEX ON t (s.f(a))",
        ] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
    }
}

mod merge_insert_default_values_tests {
    use super::super::*;

    #[test]
    fn merge_insert_default_values_is_reported_per_action() {
        let text = "MERGE INTO t USING s ON true WHEN NOT MATCHED THEN INSERT DEFAULT VALUES WHEN NOT MATCHED THEN INSERT (a) VALUES (1)";
        let at = sqlparser::tokenizer::Location { line: 1, column: 1 };
        assert_eq!(merge_insert_overriding(text, at), vec![(None, true), (None, false)]);
    }
}

mod wave4_syntax_error_tests {
    use super::super::*;

    #[test]
    fn set_placeholder_matches_pg187_error_and_position() {
        let cases = [
            ("SET search_path = $1", "$1", 19),
            ("SET search_path TO $1", "$1", 20),
            ("SET search_path = 'public', $1", "$1", 29),
            ("SET LOCAL work_mem TO $1", "$1", 23),
            ("SET SESSION work_mem = $1", "$1", 24),
            ("SET TIME ZONE $1", "$1", 15),
            ("SET TIME ZONE +$1", "$1", 16),
            ("SET ROLE $1", "$1", 10),
            ("SET SESSION AUTHORIZATION $1", "$1", 27),
            ("SET foo.bar = $1", "$1", 15),
            ("SET NAMES $1", "$1", 11),
            ("SET SCHEMA $1", "$1", 12),
            ("SET XML OPTION $1", "$1", 16),
            ("RESET $1", "$1", 7),
            ("SHOW $1", "$1", 6),
            ("ALTER DATABASE postgres SET search_path = $1", "$1", 43),
            ("ALTER ROLE postgres SET search_path = $1", "$1", 39),
        ];
        for (sql, near, pos) in cases {
            let err = parse(sql).expect_err(sql);
            assert_eq!(err.sqlstate.code(), "42601", "{sql}");
            assert_eq!(err.message, format!("syntax error at or near \"{near}\""), "{sql}");
            assert_eq!(err.position, Some(pos), "{sql}");
        }
        assert!(parse("UPDATE t SET a = $1").is_ok());
    }

    #[test]
    fn copy_format_json_matches_pg187_error_case_and_position() {
        let cases = [
            ("COPY (SELECT 1) TO STDOUT (FORMAT json)", "FORMAT", 28),
            ("COPY (SELECT 1) TO STDOUT (format json)", "format", 28),
            ("COPY (SELECT 1) TO STDOUT (Format json)", "Format", 28),
            ("COPY (SELECT 1) TO STDOUT (FORMAT JSON)", "FORMAT", 28),
            ("COPY (SELECT 1) TO STDOUT (FORMAT text, FORMAT json)", "FORMAT", 41),
            ("COPY t TO STDOUT (FORMAT json)", "FORMAT", 19),
            ("COPY t FROM STDIN WITH (FORMAT json)", "FORMAT", 25),
        ];
        for (sql, near, pos) in cases {
            let err = parse(sql).expect_err(sql);
            assert_eq!(err.sqlstate.code(), "42601", "{sql}");
            assert_eq!(err.message, format!("syntax error at or near \"{near}\""), "{sql}");
            assert_eq!(err.position, Some(pos), "{sql}");
        }
        // Quoted and non-json forms still parse and reach the COPY binder (22023).
        for sql in [
            "COPY (SELECT 1) TO STDOUT (FORMAT \"json\")",
            "COPY (SELECT 1) TO STDOUT (FORMAT 'json')",
            "COPY (SELECT 1) TO STDOUT (\"format\" json)",
            "COPY (SELECT 1) TO STDOUT (FORMAT (json))",
            "COPY (SELECT 1) TO STDOUT (FORMAT jsonb)",
        ] {
            assert!(parse(sql).is_ok(), "{sql}");
        }
    }

    #[test]
    fn keyword_case_is_preserved_in_index_and_recursive_view_errors() {
        let err = parse("CREATE INDEX IF NOT EXISTS on t (a)").expect_err("index");
        assert_eq!(err.sqlstate.code(), "42601");
        assert_eq!(err.message, "syntax error at or near \"on\"");
        assert_eq!(err.position, Some(28));

        let err = parse("CREATE INDEX IF NOT EXISTS ON t (a)").expect_err("index upper");
        assert_eq!(err.message, "syntax error at or near \"ON\"");

        let err = parse("CREATE RECURSIVE VIEW v as SELECT 1").expect_err("rec view");
        assert_eq!(err.sqlstate.code(), "42601");
        assert_eq!(err.message, "syntax error at or near \"as\"");
        assert_eq!(err.position, Some(25));
    }
}
