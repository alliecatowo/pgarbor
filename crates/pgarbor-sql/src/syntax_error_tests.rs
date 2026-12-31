use super::*;

#[test]
fn suffix_parse() {
    let l = location_from_message("Expected: an SQL statement, found: foo at Line: 1, Column: 8").unwrap();
    assert_eq!((l.line, l.column), (1, 8));
    assert!(location_from_message("no location").is_none());
}

use sqlparser::parser::Parser;

fn unwrap_translated(r: Result<PgError>) -> PgError {
    match r {
        Ok(e) => e,
        Err(_) => panic!("translation must not fail"),
    }
}

/// Runs the real sqlparser on `sql` (the same way `parse` does) and translates its first failure.
fn failure(sql: &str) -> PgError {
    let src = SourceMap::new(sql);
    let dialect = PostgreSqlDialect {};
    let tokens = match Tokenizer::new(&dialect, sql).tokenize_with_location() {
        Ok(t) => t,
        Err(e) => return unwrap_translated(translate_tokenizer_error(&e.message, e.location, &src)),
    };
    let err = match Parser::new(&dialect).with_tokens_with_locations(tokens.clone()).parse_statements() {
        Ok(_) => panic!("expected a syntax error for {sql:?}"),
        Err(e) => e,
    };
    unwrap_translated(translate_parser_error(&err, &src, &tokens))
}

fn assert_pg(e: &PgError, message: &str, position: Option<u32>) {
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR, "sqlstate for {message:?}");
    assert_eq!(e.message, message);
    assert_eq!(e.position, position);
}

#[test]
fn oracle_unexpected_token() {
    assert_pg(&failure("select 1 2"), "syntax error at or near \"2\"", Some(10));
}

#[test]
fn oracle_unknown_keyword_at_start() {
    assert_pg(&failure("selec 1"), "syntax error at or near \"selec\"", Some(1));
}

#[test]
fn oracle_end_of_input() {
    assert_pg(&failure("select ("), "syntax error at end of input", Some(9));
    assert_pg(&failure("select 1 from"), "syntax error at end of input", Some(14));
}

#[test]
fn oracle_unterminated_string() {
    assert_pg(&failure("select 'abc"), "unterminated quoted string at or near \"'abc\"", Some(8));
}

#[test]
fn unterminated_string_position_counts_characters() {
    assert_pg(&failure("select 'é"), "unterminated quoted string at or near \"'é\"", Some(8));
}

#[test]
fn multi_line_position_counts_characters_across_newlines() {
    assert_pg(&failure("select\n1 2"), "syntax error at or near \"2\"", Some(10));
}

#[test]
fn unterminated_dollar_quote_points_at_opener() {
    assert_pg(&failure("select $$abc"), "unterminated dollar-quoted string at or near \"$$abc\"", Some(8));
}

#[test]
fn unterminated_comment_points_at_opener() {
    assert_pg(&failure("select 1 /* abc"), "unterminated /* comment at or near \"/* abc\"", Some(10));
}

#[test]
fn unterminated_quoted_identifier() {
    assert_pg(&failure("select \"abc"), "unterminated quoted identifier at or near \"\"abc\"", Some(8));
}

#[test]
fn zero_length_identifier_token() {
    let sql = "select \"\"";
    let src = SourceMap::new(sql);
    let dialect = PostgreSqlDialect {};
    let tokens = Tokenizer::new(&dialect, sql).tokenize_with_location().expect("tokenizes");
    let err = ParserError::ParserError("Expected: an expression, found: \"\" at Line: 1, Column: 8".to_string());
    let e = unwrap_translated(translate_parser_error(&err, &src, &tokens));
    assert_pg(&e, "zero-length delimited identifier at or near \"\"\"\"", Some(8));
}

#[test]
fn recursion_limit_is_stack_depth_error() {
    let src = SourceMap::new("select 1");
    let e = unwrap_translated(translate_parser_error(&ParserError::RecursionLimitExceeded, &src, &[]));
    assert_eq!(e.sqlstate, SqlState::STATEMENT_TOO_COMPLEX);
    assert_eq!(e.message, "stack depth limit exceeded");
    assert_eq!(
        e.hint.as_deref(),
        Some(
            "Increase the configuration parameter \"max_stack_depth\" (currently 2048kB), after ensuring the platform's stack depth limit is adequate."
        )
    );
}

#[test]
fn unknown_message_without_location_is_plain_syntax_error() {
    let src = SourceMap::new("select 1");
    let err = ParserError::ParserError("Unsupported thing".to_string());
    let e = unwrap_translated(translate_parser_error(&err, &src, &[]));
    assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(e.message, "syntax error");
    assert_eq!(e.position, None);
}

#[test]
fn token_text_is_source_slice() {
    let src = SourceMap::new("select 'a''b' x");
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, "select 'a''b' x").tokenize_with_location().expect("tokenizes");
    let lit = tokens.iter().find(|t| t.span.start.column == 8).expect("literal token");
    assert_eq!(token_source(&src, lit), "'a''b'");
}

#[test]
fn zero_octet_in_string_is_encoding_error_but_ignored_elsewhere() {
    let e = failure("select E'a\\000b'::text");
    let parsed = crate::parser::parse("SELECT E'a\\000b'::text\n").expect_err("zero byte rejected during tokenization");
    assert_eq!(parsed.sqlstate, e.sqlstate);
    assert_eq!(parsed.message, e.message);
    assert_eq!(parsed.position, None);
    assert_eq!(e.sqlstate, SqlState::CHARACTER_NOT_IN_REPERTOIRE);
    assert_eq!(e.message, "invalid byte sequence for encoding \"UTF8\": 0x00");
    assert_eq!(e.position, None);
    for sql in [
        r"select E'\0'",
        r"select e'\00'",
        r"select E'\x00'",
        r"select E'\400'",
        r"select E'\0\x00'",
    ] {
        assert_eq!(failure(sql).sqlstate, SqlState::CHARACTER_NOT_IN_REPERTOIRE, "{sql}");
    }
    assert!(crate::parser::parse("SELECT '\\x610062'::bytea AS b, length('\\x610062'::bytea) AS n").is_ok());
}

#[test]
fn zero_spellings_preserve_other_tokenizer_errors() {
    for sql in [
        r"select 'a\0b' /*",
        r"select N'\000' /*",
        r"select xE'\000' /*",
        r"select U&'\0001' /*",
        r#"select "E'\000'" /*"#,
        r"select $$E'\000'$$ /*",
        r"select E'\\000' /*",
        r"select /* E'\000'",
    ] {
        let err = failure(sql);
        assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR, "{sql}");
        assert!(err.message.starts_with("unterminated /* comment"), "{err:?}");
    }
    let err = failure(r"select E'\000");
    assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
    assert_eq!(err.position, Some(8));
    let err = failure(r"select E'\uZZZZ\000'");
    assert_eq!(err.sqlstate, SqlState::SYNTAX_ERROR);
    let err = failure(r"select /* unterminated E'\000'");
    assert_eq!(err.position, Some(8));
}
