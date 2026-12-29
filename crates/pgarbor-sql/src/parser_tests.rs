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
    let marked = mark_subscript_targets(&toks, &SourceMap::new(sql)).expect("marks");
    let texts: Vec<String> = marked
        .iter()
        .filter_map(|t| match &t.token {
            Token::Word(w) => w.value.strip_prefix(INSERT_TARGET_MARKER).map(str::to_string),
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
        mark_subscript_targets(&toks, &SourceMap::new(sql))
            .expect("marks")
            .iter()
            .any(|t| matches!(&t.token, Token::Word(w) if w.value.starts_with(SUBSCRIPT_TARGET_MARKER)))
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

#[test]
fn parse_two_statements() {
    let v = parse("select 1; select 2").expect("parses");
    assert_eq!(v.len(), 2);
    assert_eq!(v[0].text, "select 1");
    assert_eq!(v[1].text, "select 2");
    assert_eq!(v[0].pos, 1);
    assert_eq!(v[1].pos, 11);
    assert_eq!(v[1].index, 1);
}

#[test]
fn parse_empty_strings_yield_nothing() {
    assert!(parse("").expect("parses").is_empty());
    assert!(parse(";;").expect("parses").is_empty());
    assert!(parse("-- c").expect("parses").is_empty());
}

#[test]
fn parse_literal_semicolons() {
    assert_eq!(parse("select ';'; select 2").expect("parses").len(), 2);
    assert_eq!(parse("select $$a;b$$").expect("parses").len(), 1);
}

#[test]
fn parse_syntax_error_fails_whole_string() {
    let err = parse("select 1; select 2 3").expect_err("syntax error");
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "syntax error at or near \"3\"");
    assert_eq!(err.position, Some(20));
}

#[test]
fn parse_select_1_2_is_42601_at_10() {
    let err = parse("select 1 2").expect_err("syntax error");
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "syntax error at or near \"2\"");
    assert_eq!(err.position, Some(10));
}

#[test]
#[ignore = "missing: BEGIN ATOMIC function bodies (0A000, SQL-01)"]
fn parse_begin_atomic_is_one_statement() {
    let v = parse("create function f() returns int language sql begin atomic select 1; select 2; end")
        .expect("parses");
    assert_eq!(v.len(), 1);
}

#[test]
fn parse_refresh_is_extra() {
    let v = parse("refresh materialized view v").expect("parses");
    assert!(v[0].as_extra().is_some());
}

#[test]
fn view_trailing_clauses_are_side_channel() {
    let mat = parse("CREATE MATERIALIZED VIEW m AS SELECT 1 WITH NO DATA").expect("parses");
    assert!(matches!(mat[0].as_ast(), Some(Statement::CreateView { .. })));
    assert_eq!(mat[0].view_trailer.as_ref().and_then(|t| t.with_data), Some(false));
    let data = parse("create materialized view m as select 1 with data").expect("parses");
    assert_eq!(data[0].view_trailer.as_ref().and_then(|t| t.with_data), Some(true));
    let local = parse("CREATE VIEW v AS SELECT a FROM t WITH LOCAL CHECK OPTION").expect("parses");
    assert_eq!(local[0].view_trailer.as_ref().and_then(|t| t.check_option.as_deref()), Some("local"));
    let bare = parse("CREATE VIEW v AS SELECT a FROM t WHERE a > 0 WITH CHECK OPTION").expect("parses");
    assert_eq!(bare[0].view_trailer.as_ref().and_then(|t| t.check_option.as_deref()), Some("cascaded"));
    // PostgreSQL grammar: WITH [NO] DATA only after a materialized view's query, WITH CHECK OPTION only
    // after a plain view's query; anything else is a syntax error at the WITH.
    assert!(parse("CREATE VIEW v AS SELECT 1 WITH NO DATA").is_err());
    assert!(parse("CREATE MATERIALIZED VIEW m AS SELECT 1 WITH CHECK OPTION").is_err());
}

#[test]
fn parse_virtual_generated_and_expression_alters() {
    assert!(parse_one("CREATE TABLE t (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)").is_ok());
    assert!(parse_one("ALTER TABLE t ALTER COLUMN b SET EXPRESSION AS (a * 3)").is_ok());
    assert!(parse_one("ALTER TABLE t ALTER b DROP EXPRESSION IF EXISTS").is_ok());
}

#[test]
fn alter_identity_items_parse_as_marker_call() {
    let set = parse("ALTER TABLE t ALTER COLUMN id SET GENERATED ALWAYS").expect("parse");
    assert!(matches!(set[0].as_ast(), Some(Statement::AlterTable(_))));
    let items = parse("ALTER TABLE itest6 ALTER COLUMN a SET GENERATED BY DEFAULT SET INCREMENT BY 2 SET START WITH 100 RESTART");
    assert!(items.is_ok());
    assert!(parse("ALTER TABLE t ALTER COLUMN a RESTART WITH 5").is_ok());
    assert!(parse("ALTER TABLE t ALTER COLUMN a SET NO MINVALUE SET CYCLE").is_ok());
    // A bare `SET` of a non-identity item keeps its own parse path.
    assert!(parse("ALTER TABLE t ALTER COLUMN a SET NOT NULL").is_ok());
}

#[test]
fn not_without_null_in_column_list_is_reported_after_not() {
    // errors.sql: PostgreSQL reports the token after NOT (bison ColConstraintElem).
    for (sql, near) in [
        ("CREATE TABLE foo(id INT4 NOT NUL, id4 INT4)", "NUL"),
        ("CREATE TABLE foo(id INT4 NOT)", ")"),
        ("CREATE TEMP TABLE foo (id INT4 UNIQUE NOT NUL)", "NUL"),
    ] {
        let err = parse_one(sql).err();
        assert_eq!(err.map(|e| e.into_inner().message), Some(format!("syntax error at or near \"{near}\"")), "{sql}");
    }
}

#[test]
fn where_current_of_is_the_whole_clause_of_update_and_delete() {
    for sql in [
        "DELETE FROM t WHERE CURRENT OF c",
        "UPDATE t SET a = 1 WHERE CURRENT OF \"C c\" RETURNING a",
        "WITH q AS (DELETE FROM t WHERE CURRENT OF c RETURNING a) SELECT * FROM q",
        // Unreserved keywords as names do not start another statement.
        "UPDATE t SET insert = 1 WHERE CURRENT OF c",
        "UPDATE t SET a = 1, merge = 2 WHERE CURRENT OF c",
        "UPDATE t SET (merge, insert) = (1, 2) WHERE CURRENT OF c",
        "UPDATE insert merge SET a = merge.insert WHERE CURRENT OF c",
        "DELETE FROM insert WHERE CURRENT OF c",
        "WITH insert AS (SELECT 1), merge AS (SELECT 2) DELETE FROM t WHERE CURRENT OF c",
        "EXPLAIN ANALYZE VERBOSE UPDATE t SET a = 1 WHERE CURRENT OF c",
        "EXPLAIN (COSTS OFF) DELETE FROM t WHERE CURRENT OF c",
        "PREPARE p AS UPDATE t SET a = 1 WHERE CURRENT OF c",
    ] {
        assert!(parse_one(sql).is_ok(), "{sql}");
    }
    for (sql, near) in [
        ("SELECT * FROM t WHERE CURRENT OF c", "OF"),
        ("SELECT delete FROM t WHERE CURRENT OF c", "OF"),
        ("DELETE FROM t WHERE CURRENT OF c AND a = 1", "AND"),
        ("DELETE FROM t WHERE a = 1 AND CURRENT OF c", "OF"),
        ("DELETE FROM t WHERE CURRENT OF 'x'", "'x'"),
        ("INSERT INTO t VALUES (1) ON CONFLICT DO UPDATE SET a = 1 WHERE CURRENT OF c", "OF"),
    ] {
        let err = parse_one(sql).err();
        assert_eq!(err.as_ref().map(|e| e.sqlstate), Some(pgarbor_common::SqlState::SYNTAX_ERROR), "{sql}");
        assert_eq!(err.map(|e| e.into_inner().message), Some(format!("syntax error at or near \"{near}\"")), "{sql}");
    }
}


#[test]
fn nested_array_literal_and_subscripted_set_target_parse() {
    assert!(parse_one("SELECT ARRAY[[1,2],[3,4]]").is_ok());
    assert!(parse_one("UPDATE sa SET jf['a'][0] = '1' WHERE id = 1").is_ok());
}

#[test]
fn subscript_after_array_constructor_is_syntax_error_at_bracket() {
    let err = parse_one("SELECT ARRAY[10,20,30][4]").err();
    assert!(err.is_some_and(|e| e.sqlstate == pgarbor_common::SqlState::SYNTAX_ERROR && e.position == Some(23)));
    assert!(parse_one("SELECT (ARRAY[10,20,30])[2]").is_ok());
}

#[test]
fn insert_overriding_clause_is_extracted() {
    let cte = parse("WITH a AS (INSERT INTO t OVERRIDING SYSTEM VALUE VALUES (1)), \
        b AS MATERIALIZED (INSERT INTO t (x) OVERRIDING USER VALUE VALUES (1)) SELECT 1").unwrap();
    let kinds: Vec<_> = cte[0].cte_overriding.iter().map(|(_, k)| *k).collect();
    assert_eq!(kinds, [Overriding::System, Overriding::User]);
    use crate::ir::stmt::Overriding;
    let sys = parse("INSERT INTO t (a) OVERRIDING SYSTEM VALUE VALUES (1)").unwrap();
    assert_eq!(sys[0].overriding, Some(Overriding::System));
    let user = parse("INSERT INTO t OVERRIDING USER VALUE SELECT 1").unwrap();
    assert_eq!(user[0].overriding, Some(Overriding::User));
    assert!(parse("INSERT INTO t OVERRIDING SYSTEM VALUE DEFAULT VALUES").is_err());
    assert_eq!(parse("INSERT INTO t VALUES (1)").unwrap()[0].overriding, None);
}

#[test]
fn parse_one_requires_exactly_one() {
    assert!(parse_one("select 1; select 2").is_err());
    assert!(parse_one("select 1").is_ok());
}

#[test]
fn explain_refuses_a_body_that_is_not_explainable_at_its_first_word() {
    // PG ExplainableStmt has no PREPARE or COMMIT: the error is at the word after EXPLAIN [options].
    for (sql, word, pos) in [
        ("explain prepare transaction 'x'", "prepare", 9),
        ("explain commit prepared 'x'", "commit", 9),
        ("explain analyze verbose commit", "commit", 25),
    ] {
        let err = parse_one(sql).expect_err(sql);
        assert_eq!(err.message, format!("syntax error at or near \"{word}\""), "{sql}");
        assert_eq!(err.position, Some(pos), "{sql}");
    }
}

#[test]
fn expr_text_round_trips() {
    for s in [
        "nextval('s'::regclass)",
        "'x'::character varying",
        "(a > 0)",
        "ARRAY[1, 2]",
        "(a)::text",
    ] {
        assert!(parse_expr_text(s).is_ok(), "failed: {s}");
    }
    assert!(parse_expr_text("a > 0 extra junk )").is_err());
}

#[test]
fn parenthesized_set_operand_and_quantified_arithmetic_subquery_parse() {
    for sql in [
        "SELECT ((SELECT 2) UNION SELECT 2)",
        "SELECT 1 IN ((SELECT 1) EXCEPT SELECT 2)",
        "SELECT 1 + ANY (SELECT 1)",
    ] {
        assert_eq!(parse(sql).expect(sql).len(), 1);
    }
}

#[test]
fn quantified_values_operand_parses() {
    let stmts = parse("SELECT (1, 2) < ANY (VALUES (1, 3), (0, 9)) AS ra, (1, 2) = ALL (VALUES (1, NULL::int)) AS rd")
        .expect("parse");
    assert_eq!(stmts.len(), 1);
}

#[test]
fn scalar_values_rewrite_is_linear_in_wide_statements() {
    let rows = 40_000;
    let sql = format!("VALUES {}", vec!["(1 + (VALUES (1 + (VALUES (2)))))"; rows].join(", "));
    let toks = Tokenizer::new(&PostgreSqlDialect {}, &sql).tokenize_with_location().expect("tokens");
    let started = std::time::Instant::now();
    let out = values_subqueries(toks);
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
    let added = out.iter().filter(|t| bare_word(&t.token).as_deref() == Some("FROM")).count();
    assert_eq!(added, rows * 2);
}

#[test]
fn values_in_expression_parens_parse_as_subqueries() {
    let stmts = parse("SELECT (VALUES (7)) AS v, 1 + (VALUES (10)) AS w, 2 IN (VALUES (1), (2))").expect("parse");
    assert_eq!(stmts.len(), 1);
}

#[test]
fn parenthesized_column_named_values_is_not_a_subquery() {
    // VALUES is a col_name_keyword: it starts a list only when a row's `(` follows it.
    for sql in [
        "SELECT (values) FROM t",
        "SELECT (values)[1], 1 + (values /* c */) FROM t",
        "SELECT 1 = ANY (values), 1 = ALL (values), 1 = SOME (values) FROM t",
        "SELECT 1 FROM t WHERE (values) IS NULL",
    ] {
        assert_eq!(parse(sql).expect(sql).len(), 1, "{sql}");
    }
}

#[test]
fn ctas_column_names_attach_as_untyped_columns() {
    let stmt = parse_one("CREATE TABLE ctas_ok (ii, jj) AS SELECT 1, 2").expect("parse");
    assert!(matches!(stmt.as_ast(), Some(Statement::CreateTable(ct)) if ct.columns.len() == 2));
}

#[test]
fn explained_ctas_column_names_attach_to_the_explained_table() {
    let stmt = parse_one("EXPLAIN (ANALYZE, COSTS OFF) CREATE TABLE ctas_ok (ii, jj) AS SELECT 1, 2").expect("parse");
    assert!(matches!(
        stmt.as_ast(),
        Some(Statement::Explain { statement, .. }) if matches!(&**statement, Statement::CreateTable(ct) if ct.columns.len() == 2)
    ));
}

#[test]
fn generated_clause_kinds_parse() {
    let sql = "CREATE TABLE t (a int, v int GENERATED ALWAYS AS (a * 10) VIRTUAL, s int GENERATED ALWAYS AS (a) STORED, w int GENERATED ALWAYS AS (a) NOT NULL)";
    let stmts = parse(sql).expect("parse");
    let Some(Statement::CreateTable(ct)) = stmts[0].as_ast() else { panic!("expected CREATE TABLE") };
    let modes: Vec<_> = ct
        .columns
        .iter()
        .filter_map(|c| {
            c.options.iter().find_map(|o| match &o.option {
                ColumnOption::Generated { generation_expr_mode, .. } => Some(*generation_expr_mode),
                _ => None,
            })
        })
        .collect();
    assert_eq!(
        modes,
        vec![
            Some(GeneratedExpressionMode::Virtual),
            Some(GeneratedExpressionMode::Stored),
            Some(GeneratedExpressionMode::Virtual),
        ]
    );
    let alter = parse("ALTER TABLE t ADD COLUMN b int GENERATED ALWAYS AS (a * 10) VIRTUAL NOT NULL").expect("parse");
    assert!(matches!(alter[0].as_ast(), Some(Statement::AlterTable(_))));
}

#[test]
fn table_statement_parses_as_query() {
    let stmts = parse("TABLE gtestc ORDER BY f1").expect("parse");
    assert!(matches!(stmts[0].as_ast(), Some(Statement::Query(_))));
}

#[test]
fn operator_names_with_repeated_symbols_parse() {
    // PostgreSQL reads `===` and `====` as one operator name, so these parse (no 42601).
    assert!(parse_one("ALTER OPERATOR === (boolean, real) SET (MERGES = false)").is_ok());
    assert!(parse_one("CREATE OPERATOR === (LEFTARG = boolean, RIGHTARG = real, PROCEDURE = f, COMMUTATOR = ====)").is_ok());
    let e = parse_one("ALTER OPERATOR === (boolean, real) SET (MERGES = )").err().expect("syntax error");
    assert_eq!(e.sqlstate.code(), "42601");
    // An unknown CREATE OPERATOR attribute is only a WARNING in PostgreSQL, so it parses.
    assert!(parse_one("CREATE OPERATOR #@%# (rightarg = int8, procedure = dbl, invalid_att = int8)").is_ok());
    // `SET SCHEMA 'x'` and `SET XML OPTION` are special SET spellings.
    assert!(parse("SET SCHEMA 'x'").is_ok());
    assert!(parse("SET XML OPTION DOCUMENT").is_ok());
    // `NONE` resets RESTRICT and JOIN; a quoted attribute name is case-sensitive and rejected (42601)
    // by the catalog layer, not the grammar.
    assert!(parse_one("ALTER OPERATOR === (boolean, boolean) SET (RESTRICT = NONE, JOIN = NONE)").is_ok());
    assert!(parse_one("ALTER OPERATOR === (boolean, boolean) SET (\"Restrict\" = contsel)").is_ok());
    // Outside operator DDL the tokens are untouched: `= -1` stays an expression.
    assert!(parse("SELECT 1 WHERE 2 = -1").is_ok());
}

#[test]
fn typed_literals_of_custom_types_and_composite_compare_ops_parse() {
    // `inet '...'` and `name '...'` are typed literals (gram.y ConstTypename Sconst), not column aliases.
    assert!(parse("SELECT inet '10.0.0.1' = cidr '10.0.0.1/32' AS a, name 'x' = name 'x ' AS b").is_ok());
    // `*=` and `*<>` are single record comparison operators.
    assert!(parse("SELECT ROW(1, 2)::bin_pair *= ROW(1, 2)::bin_pair AS s, ROW(1, 2)::bin_pair *<> ROW(1, 3)::bin_pair AS d").is_ok());
    // A plain alias after an expression is still a syntax error, and `*` stays multiplication.
    assert!(parse("SELECT 1 foo 'bar'").is_err());
    assert!(parse("SELECT 2 * -1, count(*) FROM t").is_ok());
}

#[test]
fn operator_runs_in_expressions_parse() {
    // A split run after an operand is one binary operator; inside OPERATOR( ... ) it is one name part.
    let q = parse_one("SELECT true === NULL::boolean, ('((0,0),(2,2))'::box) !== ('((0,0),(1,1))'::box)").expect("parse");
    assert!(matches!(q.as_ast(), Some(Statement::Query(_))));
    assert!(parse("SELECT 2::int8 OPERATOR(cmd_ao_dst2.===) 2::int8").is_ok());
    assert!(parse("SELECT 1 WHERE 2=-1").is_ok());
}

fn is_create(s: &RawStatement) -> bool {
    matches!(s.parsed, Parsed::Extra(crate::extra_stmt::ExtraStatement::CreateRoutine(_)))
}

fn is_alter(s: &RawStatement) -> bool {
    matches!(s.parsed, Parsed::Extra(crate::extra_stmt::ExtraStatement::AlterRoutine(_)))
}

#[test]
    fn alter_procedure_parses_as_alter_function_and_unnamed_params_parse() {
    let alter = parse("ALTER PROCEDURE p(integer, x double precision) RENAME TO q").expect("parse");
    assert!(is_alter(&alter[0]));
    assert!(is_alter_procedure_text("  alter /* c */ procedure p(integer)"));
    assert!(!is_alter_procedure_text("ALTER FUNCTION p(integer) RENAME TO q"));
}

#[test]
fn alter_column_set_statistics_parses_as_marker_call() {
    let stmt = parse("ALTER TABLE an_st ALTER COLUMN b SET STATISTICS -1").expect("parse");
    assert!(matches!(stmt[0].as_ast(), Some(Statement::AlterTable(_))));
    let zero = parse("ALTER TABLE an_st ALTER b SET STATISTICS 0").expect("parse");
    assert!(matches!(zero[0].as_ast(), Some(Statement::AlterTable(_))));
    assert!(parse("ALTER TABLE an_st ALTER b SET STATISTICS").is_err());
}

#[test]
fn alter_column_set_storage_parses_as_marker_call() {
    let stmt = parse("ALTER TABLE an_st ALTER COLUMN b SET STORAGE external").expect("parse");
    assert!(matches!(stmt[0].as_ast(), Some(Statement::AlterTable(_))));
    // Only the four storage modes are rewritten; another word is still a syntax error.
    assert!(parse("ALTER TABLE an_st ALTER b SET STORAGE bogus").is_err());
}

#[test]
fn parameter_grants_parse() {
    assert!(parse_one("CREATE PROCEDURE wm(INOUT v text) LANGUAGE plpgsql SET work_mem = '1MB' AS $$ BEGIN END $$").is_ok());
    assert!(parse_one("CREATE OR REPLACE PROCEDURE wm(INOUT v text) LANGUAGE plpgsql SET work_mem = '1MB' SET TIME ZONE INTERVAL '2 hours' AS $$ BEGIN END $$").is_ok());
    assert!(parse_one("GRANT SET ON PARAMETER work_mem TO dpd_g").is_ok());
    // A table named parameter is not a parameter privilege.
    assert!(parse_one("GRANT SELECT ON parameter TO dpd_g").is_ok());
}

#[test]
fn alter_routine_parses_as_alter_function_for_any_routine_kind() {
    let alter = parse("ALTER ROUTINE foo(integer) STABLE PARALLEL SAFE SECURITY DEFINER").expect("parse");
    assert!(is_alter(&alter[0]));
    assert!(is_alter_routine_text("  alter /* c */ routine foo"));
    assert!(!is_alter_routine_text("ALTER PROCEDURE foo RENAME TO bar"));
    assert!(!is_alter_procedure_text("ALTER ROUTINE foo RENAME TO bar"));
}

#[test]
fn unnamed_int_procedure_param_parses() {
    let create = parse("CREATE PROCEDURE pdup(int) LANGUAGE sql AS 'SELECT 1'").expect("parse");
    assert!(is_create(&create[0]));
    assert!(is_create_procedure_text("  create /* c */ or replace procedure pdup(int)"));
    assert!(!is_create_procedure_text("CREATE FUNCTION pdup(int) LANGUAGE sql AS 'SELECT 1'"));
    let drop = parse("DROP PROCEDURE pdup(int), pdup(int)").expect("parse");
    assert!(matches!(drop[0].as_ast(), Some(Statement::DropProcedure { .. })));
}

#[test]
fn external_security_force_quote_star_and_order_by_star_parse() {
    let f = parse("CREATE FUNCTION sdf(int) RETURNS int LANGUAGE sql EXTERNAL SECURITY DEFINER AS 'select 1'").expect("parse");
    assert!(is_create(&f[0]));
    let c = parse("COPY (SELECT 1) TO STDOUT (FORMAT csv, FORCE_QUOTE *)").expect("parse");
    assert!(matches!(&c[0].parsed, Parsed::Extra(ExtraStatement::Copy(c)) if c.options[1].arg == Some(crate::extra_stmt::CopyArg::Star)));
    let o = parse("SELECT * FROM t c ORDER BY c.*, c.a").expect("parse");
    assert!(matches!(o[0].as_ast(), Some(Statement::Query(_))));
}

#[test]
fn function_param_mode_after_name_parses() {
    let create = parse("CREATE FUNCTION dup (f1 anyelement, f2 out anyelement, f3 out anyarray) AS 'select $1, array[$1,$1]' LANGUAGE sql").expect("parse");
    assert!(is_create(&create[0]));
}

#[test]
fn drop_function_mode_after_name_parses() {
    parse("DROP FUNCTION dfunc(a variadic int[])").expect("parse");
}

#[test]
fn drop_routine_parses_as_drop_function() {
    let drop = parse("DROP ROUTINE am(IN text, IN text) CASCADE").expect("parse");
    assert!(matches!(drop[0].as_ast(), Some(Statement::DropFunction(_))));
    assert!(is_drop_routine_text("  drop /* c */ routine am"));
    assert!(!is_drop_routine_text("DROP FUNCTION am"));
    assert!(!is_drop_routine_text("ALTER ROUTINE am RENAME TO bm"));
}

#[test]
fn create_procedure_string_body_and_quoted_language_parse() {
    let create = parse("CREATE PROCEDURE lq() LANGUAGE 'SQL' AS 'SELECT 1'").expect("parse");
    assert!(is_create(&create[0]));
    let dollar = parse("CREATE PROCEDURE lp() LANGUAGE plpgsql AS $$ BEGIN NULL; END $$").expect("parse");
    assert!(is_create(&dollar[0]));
    assert!(parse_one("CREATE PROCEDURE ab() LANGUAGE sql BEGIN ATOMIC SELECT 1; END").is_ok_and(|s| is_create(&s)));
}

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
    let out = unnamed_procedure_params(&toks);
    let marked: Vec<String> = out
        .iter()
        .enumerate()
        .filter(|(_, t)| matches!(&t.token, Token::Word(w) if w.value == UNNAMED_PARAM_MARKER))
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
    let marked = |sql: &str| maintain_privilege_marker(&toks(sql)).len() != toks(sql).len();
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
            let marked = mark_tablesample(toks.clone(), &SourceMap::new(sql));
            assert!(marked.is_ok_and(|out| out == toks), "{sql}");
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
