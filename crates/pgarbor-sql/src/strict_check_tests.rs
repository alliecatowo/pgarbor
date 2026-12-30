use crate::parser::parse;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::Tokenizer;

/// PG 18 `ProcessCopyOptions` and `transformCopyStmt` errors that sqlparser cannot report itself.
/// PG error text and position for input that must be rejected.
fn reject(sql: &str) -> (String, Option<u32>) {
    let e = parse(sql).expect_err(sql);
    assert_eq!(e.sqlstate.code(), "42601", "{sql}");
    (e.message.clone(), e.position)
}

/// `cycle` is a plain name outside a CTE, so a SET without DEFAULT after it is not a CYCLE clause. A CYCLE
/// clause on a CTE body still needs its DEFAULT, and the error is at the token that should have been DEFAULT.
#[test]
fn cycle_is_a_clause_only_after_a_cte_body() {
    for sql in [
        "CREATE FUNCTION cycle2(cycle int) RETURNS int LANGUAGE sql SET work_mem TO '4MB' AS 'select 1'",
        "ALTER ROLE cycle IN DATABASE postgres SET work_mem TO '4MB'",
    ] {
        assert!(parse(sql).is_ok(), "{sql}");
    }
    let (_, pos) = reject("WITH RECURSIVE t(n) AS (SELECT 1) CYCLE n SET c TO '4MB' SELECT 1");
    assert_eq!(pos, Some(58));
}

/// `CREATE TABLE t AS query`: a WITH inside a parenthesis of the query is a scalar subquery, not a column list.
#[test]
fn with_in_a_scalar_subquery_of_create_table_as_is_valid() {
    assert!(parse("CREATE TABLE t AS SELECT (WITH q AS (SELECT 1 AS n) SELECT n FROM q) AS n").is_ok());
}

/// `OWNER TO RoleSpec`: `none` is a grammar error (42939, positioned at the name, no DETAIL) however
/// it is quoted; the unquoted word `user` is a syntax error at its token.
#[test]
fn owner_to_rolespec_names() {
    for sql in ["alter table t owner to none", "alter schema s owner to \"none\"", "alter table t owner to NONE"] {
        let e = parse(sql).expect_err(sql);
        assert_eq!(e.sqlstate.code(), "42939", "{sql}");
        assert_eq!(e.message, "role name \"none\" is reserved", "{sql}");
        assert!(e.position.is_some(), "{sql}");
    }
    let e = parse("alter table t owner to user").expect_err("user");
    assert_eq!(e.sqlstate.code(), "42601");
    assert_eq!(e.message, "syntax error at or near \"user\"");
    assert!(parse("alter table t owner to \"user\"").is_ok());
}

#[test]
fn string_after_a_parenthesis_depends_on_what_opened_it() {
    for sql in ["SELECT ((1)) 'a'", "SELECT f((1) 'a')", "SELECT (f(1)) 'a'"] {
        assert_eq!(reject(sql).0, "syntax error at or near \"'a'\"", "{sql}");
    }
    assert!(parse("SELECT varchar((3)) 'a'").is_ok());
    // Linear in the nesting depth: no rescan of the prefix at every `)`.
    let deep = format!("SELECT {}1{}", "(".repeat(100_000), ")".repeat(100_000));
    let src = crate::source::SourceMap::new(&deep);
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, &deep).tokenize_with_location().expect("tokens");
    assert!(super::string_after_operand(&tokens, &src).is_ok());
}

#[test]
fn unquoted_select_as_target_is_syntax_error() {
    assert_eq!(reject("SELECT select FROM t"), ("syntax error at or near \"select\"".into(), Some(8)));
    assert!(parse("SELECT \"select\" FROM t").is_ok());
}

#[test]
fn copy_grammar_errors_match_postgres() {
    assert_eq!(reject("COPY (SELECT 1 AS a) FROM STDIN"), ("syntax error at or near \"FROM\"".into(), Some(22)));
    assert_eq!(
        reject("COPY t TO STDOUT WHERE a > 0"),
        ("WHERE clause not allowed with COPY TO".into(), Some(18))
    );
    // Option names and values are the binder's business (`binder::copy`).
    assert!(parse("COPY t FROM STDIN WITH (nosuch true)").is_ok());
    assert!(parse("COPY t FROM STDIN WITH (format csv, header true)").is_ok());
}

#[test]
fn prepare_rejects_non_preparable_statement() {
    assert_eq!(reject("PREPARE p(text) AS NOTIFY $1"), ("syntax error at or near \"NOTIFY\"".into(), Some(20)));
    assert!(parse("PREPARE p AS SELECT 1").is_ok());
}

#[test]
fn reserved_keyword_channel_is_syntax_error() {
    assert_eq!(reject("SELECT 1 AS x INTO UNION SELECT 2"), ("syntax error at or near \"UNION\"".into(), Some(20)));
    assert!(crate::parser::parse("SELECT 1 AS into INTO t").is_ok());
    for sql in ["INSERT INTO temp SELECT 1", "INSERT INTO unlogged SELECT 1", "INSERT INTO temporary DEFAULT VALUES"] {
        assert!(crate::parser::parse(sql).is_ok(), "{sql}");
    }
    assert_eq!(reject("INSERT INTO table t SELECT 1"), ("syntax error at or near \"table\"".into(), Some(13)));
    assert_eq!(reject("CREATE TEMP MATERIALIZED VIEW m AS SELECT 1"), ("syntax error at or near \"MATERIALIZED\"".into(), Some(13)));
    assert_eq!(reject("LISTEN select"), ("syntax error at or near \"select\"".into(), Some(8)));
    assert_eq!(reject("NOTIFY select"), ("syntax error at or near \"select\"".into(), Some(8)));
    assert_eq!(reject("UNLISTEN select"), ("syntax error at or near \"select\"".into(), Some(10)));
    assert!(parse("LISTEN \"select\"").is_ok());
    assert!(parse("UNLISTEN \"select\"").is_ok());
    assert_eq!(reject("SAVEPOINT select"), ("syntax error at or near \"select\"".into(), Some(11)));
    assert_eq!(reject("RELEASE select"), ("syntax error at or near \"select\"".into(), Some(9)));
    assert_eq!(reject("ROLLBACK WORK TO select"), ("syntax error at or near \"select\"".into(), Some(18)));
    assert!(parse("ROLLBACK TO SAVEPOINT \"select\"").is_ok());
    assert_eq!(reject("SAVEPOINT;"), ("syntax error at or near \";\"".into(), Some(10)));
    assert!(parse("LISTEN virtual").is_ok());
}

#[test]
fn literal_and_empty_channels_are_syntax_errors() {
    assert_eq!(reject("LISTEN 'ch'"), ("syntax error at or near \"'ch'\"".into(), Some(8)));
    assert_eq!(reject("UNLISTEN 'keep_me'"), ("syntax error at or near \"'keep_me'\"".into(), Some(10)));
    assert_eq!(reject("NOTIFY \"\""), ("zero-length delimited identifier at or near \"\"\"\"".into(), Some(8)));
    assert!(parse("UNLISTEN *").is_ok());
}

#[test]
fn execute_empty_parens_is_syntax_error_at_close_paren() {
    assert_eq!(reject("EXECUTE p()"), ("syntax error at or near \")\"".into(), Some(11)));
    assert!(parse("EXECUTE p").is_ok());
    assert!(parse("EXECUTE p(1)").is_ok());
}

#[test]
fn reset_names_are_checked_as_var_name() {
    assert_eq!(reject("RESET 'timezone'"), ("syntax error at or near \"'timezone'\"".into(), Some(7)));
    assert_eq!(reject("RESET extra_float_digits, statement_timeout"), ("syntax error at or near \",\"".into(), Some(25)));
    assert!(parse("RESET ALL").is_ok());
    assert!(parse("RESET search_path").is_ok());
}

#[test]
fn postgres_expression_grammar_boundaries() {
    reject("SELECT lag(x) IGNORE NULLS OVER () FROM t");
    reject("SELECT lag(x) RESPECT NULLS OVER () FROM t");
    reject("SELECT CAST('1' AS interval DAY TO MINUTE(2))");
    reject("SELECT int4[] '{1}'");
    reject("CREATE INDEX ON t (a || b)");
    reject("CREATE INDEX ON t (a::text)");
    reject("CREATE TABLE t(b bool DEFAULT 1 IN (1,2))");
    for sql in ["SELECT lag(x) OVER () FROM t", "SELECT CAST('1' AS interval DAY TO SECOND(2))", "CREATE INDEX ON t ((a || b))", "CREATE INDEX ON t (lower(a))", "CREATE TABLE t(b bool DEFAULT (1 IN (1,2)))"] {
        assert!(parse(sql).is_ok(), "{sql}");
    }
}

#[test]
fn alter_schema_if_exists_is_syntax_error() {
    assert_eq!(reject("ALTER SCHEMA IF EXISTS s RENAME TO t"), ("syntax error at or near \"EXISTS\"".into(), Some(17)));
    assert!(parse("ALTER SCHEMA s RENAME TO t").is_ok());
}

#[test]
fn create_schema_name_must_be_colid() {
    assert_eq!(reject("CREATE SCHEMA CURRENT_ROLE"), ("syntax error at or near \"CURRENT_ROLE\"".into(), Some(15)));
    assert!(parse("CREATE SCHEMA s").is_ok());
    assert!(parse("CREATE SCHEMA IF NOT EXISTS s").is_ok());
    assert!(parse("CREATE SCHEMA AUTHORIZATION CURRENT_ROLE").is_ok());
}

#[test]
fn parameter_junk_and_string_after_operand_are_syntax_errors() {
    assert_eq!(reject("PREPARE p1 AS SELECT $1a"), ("trailing junk after parameter at or near \"$1a\"".into(), Some(22)));
    // The whole identifier run is the bad token, and a parameter number above INT_MAX is rejected by the scanner.
    assert_eq!(reject("SELECT $0_1"), ("trailing junk after parameter at or near \"$0_1\"".into(), Some(8)));
    assert_eq!(reject("SELECT $2147483648"), ("parameter number too large at or near \"$2147483648\"".into(), Some(8)));
    assert_eq!(reject("SELECT 0.0e+a"), ("trailing junk after numeric literal at or near \"0.0e+\"".into(), Some(8)));
    assert_eq!(reject("SELECT 'a' 'b'"), ("syntax error at or near \"'b'\"".into(), Some(12)));
    assert_eq!(reject("SELECT 1 'x'"), ("syntax error at or near \"'x'\"".into(), Some(10)));
    assert_eq!(reject("SELECT ('a') 'b'"), ("syntax error at or near \"'b'\"".into(), Some(14)));
    assert_eq!(reject("SELECT int4[] '{1}'"), ("syntax error at or near \"]\"".into(), Some(13)));
    // A typmod before a string is a typed literal, not a second operand.
    let message = parse("SELECT varchar(3) 'abc'").err().map(|e| e.into_inner().message);
    assert!(!message.is_some_and(|m| m.contains("'abc'")));
    // `DO LANGUAGE 'plpgsql' 'body'` is valid (dostmt_opt_list), so the check must not fire there.
    assert!(parse("DO LANGUAGE 'plpgsql' 'BEGIN END'").is_ok());
}

#[test]
fn numeric_literal_trailing_junk_is_syntax_error() {
    assert_eq!(reject("SELECT 123abc"), ("trailing junk after numeric literal at or near \"123abc\"".into(), Some(8)));
    // PostgreSQL numerology.sql: `realfail2` takes the sign of a bare exponent.
    assert_eq!(reject("SELECT 0.0e+a"), ("trailing junk after numeric literal at or near \"0.0e+\"".into(), Some(8)));
    assert_eq!(reject("SELECT 1b"), ("trailing junk after numeric literal at or near \"1b\"".into(), Some(8)));
    assert_eq!(reject("SELECT 0b0x"), ("trailing junk after numeric literal at or near \"0b0x\"".into(), Some(8)));
    assert_eq!(reject("SELECT 0x0y"), ("trailing junk after numeric literal at or near \"0x0y\"".into(), Some(8)));
    assert_eq!(reject("SELECT 0b"), ("invalid binary integer at or near \"0b\"".into(), Some(8)));
    assert_eq!(reject("SELECT 0o"), ("invalid octal integer at or near \"0o\"".into(), Some(8)));
    assert_eq!(reject("SELECT 0x"), ("invalid hexadecimal integer at or near \"0x\"".into(), Some(8)));
    assert!(parse("SELECT 1 AS abc, 1.5e3, 0 AS b, 1 abc").is_ok());
    assert!(parse("SELECT X'1F', 0x1F").is_ok());
}

/// PostgreSQL 18.7: invalid trailing tokens after ALTER CONSTRAINT report 42601 at the offending token.
#[test]
fn alter_constraint_trailing_tokens_match_postgres() {
    for (sql, msg, pos) in [
        ("ALTER TABLE fk ALTER CONSTRAINT fk_ne NO DEFERRABLE", "syntax error at or near \"DEFERRABLE\"", Some(42)),
        ("ALTER TABLE fk ALTER CONSTRAINT fk_ne NO", "syntax error at end of input", None),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c FOO", "syntax error at or near \"FOO\"", Some(37)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c NOT FOO", "syntax error at or near \"FOO\"", Some(41)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c NOT", "syntax error at end of input", None),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c NOT;", "syntax error at or near \";\"", Some(40)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c NOT NOT DEFERRABLE", "syntax error at or near \"NOT\"", Some(41)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c INITIALLY BOGUS", "syntax error at or near \"BOGUS\"", Some(47)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c INITIALLY", "syntax error at end of input", None),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c INITIALLY ,", "syntax error at or near \",\"", Some(47)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c INITIALLY NOT DEFERRED", "syntax error at or near \"NOT\"", Some(47)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c NO FOO", "syntax error at or near \"FOO\"", Some(40)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c INHERIT FOO", "syntax error at or near \"FOO\"", Some(45)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c DEFERRABLE FOO", "syntax error at or near \"FOO\"", Some(48)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c DEFERRABLE NOT FOO", "syntax error at or near \"FOO\"", Some(52)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c DEFERRABLE INITIALLY BOGUS", "syntax error at or near \"BOGUS\"", Some(58)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c VALID", "syntax error at or near \"VALID\"", Some(37)),
        ("ALTER TABLE ac_t ALTER CONSTRAINT c DEFERRABLE, ALTER CONSTRAINT d FOO", "syntax error at or near \"FOO\"", Some(68)),
    ] {
        assert_eq!(reject(sql), (msg.into(), pos), "{sql}");
    }
    for sql in [
        "ALTER TABLE ac_t ALTER CONSTRAINT c INHERIT",
        "ALTER TABLE ac_t ALTER CONSTRAINT c DEFERRABLE",
        "ALTER TABLE ac_t ALTER CONSTRAINT c NOT DEFERRABLE",
        "ALTER TABLE ac_t ALTER CONSTRAINT c ENFORCED",
        "ALTER TABLE ac_t ALTER CONSTRAINT c NOT ENFORCED",
        "ALTER TABLE ac_t ALTER CONSTRAINT c INITIALLY DEFERRED",
        "ALTER TABLE ac_t ALTER CONSTRAINT c INITIALLY IMMEDIATE",
    ] {
        assert!(parse(sql).is_ok(), "{sql}");
    }
}
