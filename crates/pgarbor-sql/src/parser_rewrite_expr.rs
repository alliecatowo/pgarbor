//! Statement splitting, cast/collate/expression token rewrites, and AST parsing entry points.

use super::*;

/// Significant index just after the `)` that closes the `(` at significant index `open`; `open` itself
/// when the parentheses never balance.
pub(super) fn after_group(toks: &[TokenWithSpan], sig: &[usize], open: usize) -> usize {
    let mut depth = 0usize;
    for k in open..sig.len() {
        match toks[sig[k]].token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return k + 1;
                }
            }
            _ => {}
        }
    }
    open
}

/// Is this the head of `CREATE [OR REPLACE] FUNCTION|PROCEDURE` (the first significant words)?
pub(super) fn is_function_header(head: &[&str]) -> bool {
    matches!(
        head,
        ["CREATE", "FUNCTION" | "PROCEDURE", ..] | ["CREATE", "OR", "REPLACE", "FUNCTION" | "PROCEDURE", ..]
    )
}

/// Split the token stream on top-level `;` (module docs, step 3). Returns the non-empty chunks as
/// half-open token index ranges, each trimmed to its first and last non-whitespace token. Inside a
/// `CREATE FUNCTION|PROCEDURE ... BEGIN ATOMIC ... END` body the semicolons do not split.
pub(super) fn split_statements(tokens: &[TokenWithSpan]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut end = tokens.len();
    // Significant (non-whitespace) leading words of the current chunk, at most four.
    let mut head: Vec<String> = Vec::new();
    let mut prev_begin = false;
    let mut atomic_open = false;
    let mut case_depth = 0usize;
    // Parenthesis depth of the current chunk. A `CREATE [OR REPLACE] RULE` action list
    // `DO ALSO ( stmt; stmt )` keeps its semicolons inside parentheses, so they do not split.
    let mut paren_depth = 0usize;
    for (i, t) in tokens.iter().enumerate() {
        let rule_head: Vec<&str> = head.iter().map(String::as_str).collect();
        let rule_chunk = matches!(rule_head.as_slice(), ["CREATE", "RULE", ..] | ["CREATE", "OR", "REPLACE", "RULE", ..]);
        match &t.token {
            Token::EOF => {
                end = i;
                break;
            }
            Token::Whitespace(_) => continue,
            Token::SemiColon if !atomic_open && !(rule_chunk && paren_depth > 0) => {
                if let Some(r) = trim_range(tokens, start, i) {
                    out.push(r);
                }
                start = i + 1;
                head.clear();
                prev_begin = false;
                case_depth = 0;
                paren_depth = 0;
                continue;
            }
            Token::LParen => paren_depth += 1,
            Token::RParen => paren_depth = paren_depth.saturating_sub(1),
            _ => {}
        }
        let word = bare_word(&t.token);
        let name: &str = word.as_deref().unwrap_or("");
        if head.len() < 4 {
            head.push(name.to_string());
        }
        if atomic_open {
            match name {
                "CASE" => case_depth += 1,
                "END" => {
                    if case_depth == 0 {
                        atomic_open = false;
                    } else {
                        case_depth -= 1;
                    }
                }
                _ => {}
            }
        } else if prev_begin && name == "ATOMIC" {
            let head_refs: Vec<&str> = head.iter().map(String::as_str).collect();
            if is_function_header(&head_refs) {
                atomic_open = true;
                case_depth = 0;
            }
        }
        prev_begin = name == "BEGIN";
    }
    if let Some(r) = trim_range(tokens, start, end) {
        out.push(r);
    }
    out
}

/// Half-open range `[first, last + 1)` of the non-whitespace tokens in `tokens[start..end]`.
pub(super) fn trim_range(tokens: &[TokenWithSpan], start: usize, end: usize) -> Option<(usize, usize)> {
    let mut first = None;
    let mut last = None;
    for (i, t) in tokens.iter().enumerate().take(end).skip(start) {
        if !matches!(t.token, Token::Whitespace(_)) {
            if first.is_none() {
                first = Some(i);
            }
            last = Some(i);
        }
    }
    match (first, last) {
        (Some(f), Some(l)) => Some((f, l + 1)),
        _ => None,
    }
}

/// Joins `*` with a directly following `=`, `<>`, `<`, `<=`, `>` or `>=` into one operator token. PostgreSQL's
/// lexer reads `*=`, `*<>`, `*<`, `*<=`, `*>`, `*>=` (the record binary comparisons, `catalog_data::operators`)
/// as one operator each, but sqlparser's `*` never starts an operator name, so the run splits into two tokens.
/// Only these exact spellings are joined: `2 * -1`, `count(*)` and `t.*` keep their tokens.
pub(super) fn join_composite_compare_ops(toks: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len());
    let mut i = 0;
    while i < toks.len() {
        if matches!(toks[i].token, Token::Mul)
            && let Some(next) = toks.get(i + 1) {
                let suffix = match next.token {
                    Token::Eq => Some("="),
                    Token::Neq => Some("<>"),
                    Token::Lt => Some("<"),
                    Token::LtEq => Some("<="),
                    Token::Gt => Some(">"),
                    Token::GtEq => Some(">="),
                    _ => None,
                };
                if let (Some(suffix), true) = (suffix, next.span.start == toks[i].span.end) {
                    let span = Span::new(toks[i].span.start, next.span.end);
                    out.push(TokenWithSpan::new(Token::CustomBinaryOperator(format!("*{suffix}")), span));
                    i += 2;
                    continue;
                }
            }
        out.push(toks[i].clone());
        i += 1;
    }
    out
}

/// `RESET TIME ZONE` is `RESET timezone` (gram.y `generic_reset`), which sqlparser cannot read.
pub(super) fn reset_time_zone(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_))).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    let mut out = toks.to_vec();
    if word(0).as_deref() == Some("RESET") && word(1).as_deref() == Some("TIME") && word(2).as_deref() == Some("ZONE") {
        out[sig[1]].token = Token::make_word("timezone", None);
        out.remove(sig[2]);
    }
    out
}

/// Builtin types sqlparser has no typed-literal syntax for. It reads `inet '...'` as a column with a
/// string alias, which parses, so these are rewritten before parsing ([`typed_literal_as_cast`]).
pub(super) fn is_alias_prone_type(name: &str) -> bool {
    [
        "inet", "cidr", "macaddr", "macaddr8", "money", "pg_lsn", "pg_snapshot", "txid_snapshot", "tid", "oid", "xid", "xid8",
        "cid", "int2vector", "oidvector", "jsonpath", "int4range", "int8range", "numrange", "daterange", "tsrange", "tstzrange",
        "int4multirange", "int8multirange", "nummultirange", "datemultirange", "tsmultirange", "tstzmultirange",
    ]
        .iter()
        .chain(&["int4range", "int8range", "numrange", "daterange", "tsrange", "tstzrange"])
        .chain(&["int4multirange", "int8multirange", "nummultirange", "datemultirange", "tsmultirange", "tstzmultirange"])
        .any(|t| name.eq_ignore_ascii_case(t))
}

/// Parse one chunk (tokens end with EOF) with sqlparser; the whole chunk must be one statement. A chunk that
/// fails as written is retried with its typed literals rewritten ([`typed_literal_as_cast`]); the retry is used
/// only when it parses, otherwise the original error is returned.
pub(super) fn parse_ast_chunk(
    toks: &[TokenWithSpan],
    src: &SourceMap,
) -> Result<(Statement, Vec<crate::table_layout::AlterOpEntry>, Vec<crate::table_layout::SyntaxMarkerEntry>)> {
    let err = match parse_ast_tokens_with_alter(toks, src) {
        Ok(parsed) => return Ok(parsed),
        Err(err) => err,
    };
    let typed = typed_literal_as_cast(toks, |_| true);
    let nested = cast_collate_as_nested(typed.as_deref().unwrap_or(toks));
    let Some(rewritten) = nested.or(typed) else {
        return Err(err);
    };
    parse_ast_tokens_with_alter(&rewritten, src).or(Err(err))
}

/// Expression-level token rewrites shared by statement parsing ([`parse_ast_tokens`]) and
/// stand-alone stored expression parsing ([`parse_expr_on_stack`]).
///
/// The rewrite order preserves the invariants relied upon by `parse_ast_tokens` and `stage_tokens`:
/// - `typed_literal_as_cast` rewrites alias-prone PG typed literals (`inet '...'`) into `CAST(...)`.
/// - `at_local`, `parenthesize_operator_subscripts`, `legacy_named_arguments`,
///   `join_composite_compare_ops`, `not_before_exists`, and `interval_precision_literals` are also
///   run in `stage_tokens` for `parser_extra` and are idempotent here.
/// - `substring_similar_args` runs before `qualified_function_names` so schema-qualified names are
///   demoted to ordinary calls only after unqualified `SUBSTRING(... SIMILAR ... ESCAPE ...)` is
///   rewritten.
/// - `parser_from_expr::mark` runs before `collation_for_as_function` so it still recognizes
///   `COLLATION FOR (...)` as a special FROM-item expression.
/// - `parser_xml::rewrite` runs before `mark_variadic_args`, `mark_between_symmetric`, and
///   `trim_list_forms`.
/// - `mark_json_unique_keys` runs before `parser_sqljson::rewrite`.
/// - `mark_paren_star` runs before `parenthesize_operand_star`.
/// - `values_quantified_operand` and `mark_parenthesized_set_operand` run before
///   `mark_quantified_operator`.
pub(super) fn rewrite_expr_tokens(
    toks: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<crate::table_layout::SyntaxMarkerEntry>,
) -> Result<Vec<TokenWithSpan>> {
    let toks = typed_literal_as_cast(toks, is_alias_prone_type).unwrap_or_else(|| toks.to_vec());
    let toks = at_local(toks);
    let toks = parenthesize_operator_subscripts(toks);
    let toks = legacy_named_arguments(toks);
    let toks = join_composite_compare_ops(toks);
    let toks = not_before_exists(toks);
    let toks = interval_precision_literals(toks);
    let toks = qualified_function_names(&substring_similar_args(&toks));
    let toks = crate::parser_from_expr::mark(&toks, syntax_markers);
    let toks = crate::parser_xml::rewrite(&toks, src, syntax_markers)?.unwrap_or(toks);
    let toks = mark_variadic_args(&toks, src, syntax_markers)?;
    let toks = mark_between_symmetric(&toks, syntax_markers);
    let toks = trim_list_forms(&toks);
    let toks = collation_for_as_function(&toks);
    let toks = mark_negative_bit_length(&toks);
    let toks = mark_json_unique_keys(&toks, syntax_markers);
    let toks = crate::parser_sqljson::rewrite(&toks, src, syntax_markers)?.unwrap_or(toks);
    let toks = mark_paren_star(&toks, syntax_markers);
    let toks = parenthesize_operand_star(toks);
    let toks = values_quantified_operand(&toks);
    let toks = mark_parenthesized_set_operand(&toks, syntax_markers);
    let toks = mark_quantified_operator(&toks, src, syntax_markers);
    Ok(toks)
}

/// The sqlparser parse of one chunk (see [`parse_ast_chunk`]).
pub(crate) fn parse_ast_tokens(toks: &[TokenWithSpan], src: &SourceMap) -> Result<Statement> {
    parse_ast_tokens_with_alter(toks, src).map(|(stmt, _, _)| stmt)
}

/// Like [`parse_ast_tokens`], also returning any typed syntax markers collected while parsing.
pub(crate) fn parse_ast_tokens_with_markers(
    toks: &[TokenWithSpan],
    src: &SourceMap,
) -> Result<(Statement, Vec<crate::table_layout::SyntaxMarkerEntry>)> {
    parse_ast_tokens_with_alter(toks, src).map(|(stmt, _, markers)| (stmt, markers))
}

pub(super) fn parse_ast_tokens_with_alter(
    toks: &[TokenWithSpan],
    src: &SourceMap,
) -> Result<(Statement, Vec<crate::table_layout::AlterOpEntry>, Vec<crate::table_layout::SyntaxMarkerEntry>)> {
    if let Some(at) = ctas_as_after_element_list(toks) {
        // The element form is read first, so its own errors come before the `AS` that cannot follow it.
        let mut head = toks[..at].to_vec();
        head.push(TokenWithSpan::new(Token::EOF, toks[at].span));
        parse_ast_tokens(&head, src)?;
        let near = match &toks[at].token {
            Token::Word(w) => w.value.clone(),
            _ => "AS".to_string(),
        };
        return Err(diag::syntax_error_near(&near, src.char_pos(toks[at].span.start)));
    }
    let (toks, ctas_names) = match ctas_column_name_list(toks) {
        Some((from, to, names)) => {
            let kept: Vec<TokenWithSpan> = toks[..from].iter().chain(&toks[to + 1..]).cloned().collect();
            (kept, Some(names))
        }
        None => (toks.to_vec(), None),
    };
    let mut syntax_markers = Vec::new();
    let toks = reset_time_zone(&toks);
    let toks = signed_connection_limit(&toks);
    let toks = mark_subscript_targets(&toks, src, &mut syntax_markers)?;
    let toks = mark_conflict_expressions(&toks, src, &mut syntax_markers)?;
    let toks = mark_conflict_target_positions(&toks, &mut syntax_markers);
    let toks = mark_conflict_without_target(&toks, &mut syntax_markers);
    let toks = mark_conflict_where(&toks, src, &mut syntax_markers)?;
    let toks = end_select_list_before_on_conflict(toks);
    // Run before `rewrite_expr_tokens` so `mark_variadic_args` does not rewrite `VARIADIC` inside
    // a GRANT/REVOKE function signature.
    let toks = grant_signature_types(&toks, src)?;
    let toks = rewrite_expr_tokens(&toks, src, &mut syntax_markers)?;
    let toks = param_name_before_mode(&toks);
    let toks = unnamed_procedure_params(&toks, &mut syntax_markers);
    let toks = bare_view_options(&toks);
    let (toks, no_targets_span) = select_into_targets(toks);
    alter_function_parallel_value(&toks)?;
    let toks = alter_procedure_as_function(&toks);
    let toks = drop_routine_as_function(&toks);
    let toks = routine_grant_as_function(&toks);
    let toks = all_column_privileges(&toks);
    let toks = qualified_domain_collation(&toks);
    let toks = maintain_privilege_marker(&toks, &mut syntax_markers);
    let toks = set_scoped_session_authorization(&toks);
    let toks = set_schema_and_xml_option(&toks);
    let toks = notify_dollar_payload(&toks);
    let toks = index_tablespace_clause(
        table_storage_clauses(&toks, src, &mut syntax_markers)?,
        src,
        &mut syntax_markers,
    )?;
    let toks = alter_column_type_collation(toks, &mut syntax_markers);
    let toks = drop_domain_list_as_type(&toks);
    let toks = domain_optional_as(&toks);
    if let Some(at) = begin_atomic_body(&toks) {
        let err = PgError::unimplemented("SQL-01", "BEGIN ATOMIC function and procedure bodies");
        return Err(match src.char_pos(toks[at].span.start) {
            Some(pos) => err.with_position(pos),
            None => err,
        });
    }
    let toks = create_procedure_as_function(&toks);
    let toks = quoted_language_as_identifier(&toks);
    let toks = unnamed_column_definition_alias(toks);
    if let Some(name) = non_column_privilege_with_columns(&toks) {
        return Err(pgarbor_common::PgError::new(
            pgarbor_common::SqlState(*b"0LP01"),
            format!("invalid privilege type {name} for column"),
        ));
    }
    let toks = match language_privilege_statement(&toks) {
        Some(Err(e)) => return Err(e),
        Some(Ok(())) => language_grant_as_schema(toks),
        None => toks,
    };
    let mut toks = toks;
    let further = further_routines(&toks).map_err(|at| {
        let err = PgError::new(pgarbor_common::SqlState::SYNTAX_ERROR, format!("syntax error at or near \"{}\"", toks[at].token));
        match src.char_pos(toks[at].span.start) {
            Some(pos) => err.with_position(pos),
            None => err,
        }
    })?;
    for range in further.into_iter().rev() {
        toks.drain(range);
    }
    let toks = large_object_privilege_statement(&toks).unwrap_or(toks);
    let toks = schema_like_privilege_statement(&toks).map_or(toks, |(rewritten, _)| rewritten);
    // sqlparser has no TYPE / DOMAIN object kinds: parse them as schema names; the binder reads the
    // kind back from the statement text ([`grant_routine_text`]).
    let toks = match type_privilege_statement(&toks) {
        Some((at, _)) => keyword_as_schema(toks, at),
        None => toks,
    };
    let toks = mark_rows_from(&toks, &mut syntax_markers);
    let toks = drop_external_security(&toks);
    let toks = strip_order_by_whole_row_star(&toks);
    let toks = strip_merge_target_star(toks);
    let toks = parenthesize_merge_join(toks);
    reject_truncate_identity_tail(&toks, src)?;
    let (toks, mut alter_ops) = mark_expression_alters(&toks, src, &mut syntax_markers)?;
    let toks = mark_where_current_of(&toks, src, &mut syntax_markers)?;
    let toks = mark_using_alias(toks, src)?;
    let toks = mark_cte_search_cycle(toks, src, &mut syntax_markers);
    let toks = mark_alter_constraint(toks, src, &mut alter_ops)?;
    let toks = crate::parser_hier::strip_alter_table_descendants(toks);
    let toks = column_not_null_no_inherit(toks);
    let toks = mark_table_not_null(toks, &mut syntax_markers);
    let toks = mark_set_access_method(toks, src, &mut alter_ops)?;
    reject_array_constructor_subscript(&toks, src)?;
    let toks = mark_empty_select_list(toks, &mut syntax_markers);
    let (toks, unique_nulls) = mark_column_unique_nulls(&toks);
    reject_generated_by_default(&toks, src)?;
    let (toks, virtual_flags) = mark_virtual_generated(&toks);
    reject_table_command_clauses(&toks, src)?;
    let table_select = table_statement_as_select(&toks);
    let toks = table_select.as_deref().unwrap_or(toks.as_slice());
    let dialect = PostgreSqlDialect {};
    let head: Vec<_> = toks.iter().filter_map(|t| bare_word(&t.token)).take(3).collect();
    let is_sequence = matches!(head.as_slice(), [a,b,..] if a == "CREATE" && b == "SEQUENCE")
        || matches!(head.as_slice(), [a,b,c] if a == "CREATE" && matches!(b.as_str(), "TEMP" | "TEMPORARY") && c == "SEQUENCE");
    // `xid8 '7616'` is a typed literal (PostgreSQL's `func_name Sconst`), which sqlparser reads as an
    // alias or stops before. The spelling is used when it parses whole; other statements are unchanged.
    let typed = nesting::spell_typed_literals(toks).filter(|spelled| parses_whole(&dialect, spelled.clone(), is_sequence));
    let toks = typed.as_deref().unwrap_or(toks);
    let mut parser = nesting::parser(&dialect, toks.to_vec())?;
    let parsed = if is_sequence { parse_sequence_flexible(&mut parser) } else { parser.parse_statement() };
    let mut stmt = match parsed {
        Ok(s) => s,
        Err(e) => {
            let err = syntax_error::translate_parser_error(&e, src, toks)?;
            return Err(err);
        }
    };
    let next = parser.peek_token();
    if !matches!(next.token, Token::EOF) {
        let (s, e) = token_bytes(src, &next.span)?;
        let near = src.slice(s, e).to_string();
        return Err(diag::syntax_error_near(&near, src.char_pos(next.span.start)));
    }
    nesting::limit(&mut stmt)?;
    strip_no_from_markers(&mut stmt, &syntax_markers);
    if let Some(names) = ctas_names {
        attach_ctas_column_names(&mut stmt, names);
    }
    if let Some(span) = no_targets_span {
        drop_no_targets_marker(&mut stmt, span);
    }
    restore_virtual_generated(&mut stmt, &virtual_flags)?;
    restore_column_unique_nulls(&mut stmt, &unique_nulls)?;
    Ok((stmt, alter_ops, syntax_markers))
}

/// Remove synthetic placeholder `FROM` clauses added by `mark_empty_select_list`, matching strictly
/// by exact token `Span` against `syntax_markers`.
fn strip_no_from_markers(stmt: &mut Statement, syntax_markers: &[crate::table_layout::SyntaxMarkerEntry]) {
    if !syntax_markers.iter().any(|e| e.marker == crate::table_layout::SyntaxMarker::NoFrom) {
        return;
    }
    struct Strip<'a>(&'a [crate::table_layout::SyntaxMarkerEntry]);
    impl sqlparser::ast::VisitorMut for Strip<'_> {
        type Break = ();
        fn pre_visit_select(&mut self, s: &mut sqlparser::ast::Select) -> std::ops::ControlFlow<()> {
            let is_placeholder = |t: &sqlparser::ast::TableWithJoins| match &t.relation {
                sqlparser::ast::TableFactor::Table { name, .. } => matches!(
                    name.0.as_slice(),
                    [sqlparser::ast::ObjectNamePart::Identifier(id)]
                        if self.0.iter().any(|e| e.span == id.span && e.marker == crate::table_layout::SyntaxMarker::NoFrom)
                ),
                _ => false,
            };
            if s.from.first().is_some_and(is_placeholder) {
                s.from.clear();
            }
            std::ops::ControlFlow::Continue(())
        }
    }
    let _ = sqlparser::ast::VisitMut::visit(stmt, &mut Strip(syntax_markers));
}

/// Whether `toks` parse as one statement with nothing after it (the statement path's own rule).
pub(super) fn parses_whole(dialect: &PostgreSqlDialect, toks: Vec<TokenWithSpan>, is_sequence: bool) -> bool {
    let Ok(mut p) = nesting::parser(dialect, toks) else { return false };
    let parsed = if is_sequence { parse_sequence_flexible(&mut p) } else { p.parse_statement() };
    parsed.is_ok() && matches!(p.peek_token().token, Token::EOF)
}

// sqlparser 0.63 fixes SeqOptList order; PG gram.y permits any order and repetitions
// (repetitions are rejected by binding, before any catalog changes).
pub(super) fn parse_sequence_flexible(p: &mut Parser<'_>) -> std::result::Result<Statement, sqlparser::parser::ParserError> {
    use sqlparser::keywords::Keyword as K;
    use sqlparser::ast::SequenceOptions as O;
    p.expect_keyword_is(K::CREATE)?;
    let temporary = p.parse_keyword(K::TEMP) || p.parse_keyword(K::TEMPORARY);
    p.expect_keyword_is(K::SEQUENCE)?;
    let if_not_exists = p.parse_keywords(&[K::IF,K::NOT,K::EXISTS]);
    let name=p.parse_object_name(false)?;
    let mut data_type=None;let mut owned_by=None;let mut sequence_options=Vec::new();
    loop {
        if p.parse_keyword(K::AS) {
            if data_type.is_some() { return Err(sqlparser::parser::ParserError::ParserError("conflicting or redundant options".into())); }
            data_type=Some(p.parse_data_type()?);
        } else if p.parse_keyword(K::INCREMENT) {
            let by=p.parse_keyword(K::BY);sequence_options.push(O::IncrementBy(p.parse_number()?,by));
        } else if p.parse_keyword(K::MINVALUE) {sequence_options.push(O::MinValue(Some(p.parse_number()?)));}
        else if p.parse_keyword(K::MAXVALUE) {sequence_options.push(O::MaxValue(Some(p.parse_number()?)));}
        else if p.parse_keyword(K::START) {let with=p.parse_keyword(K::WITH);sequence_options.push(O::StartWith(p.parse_number()?,with));}
        else if p.parse_keyword(K::CACHE) {sequence_options.push(O::Cache(p.parse_number()?));}
        else if p.parse_keyword(K::CYCLE) {sequence_options.push(O::Cycle(false));}
        else if p.parse_keyword(K::NO) {
            if p.parse_keyword(K::MINVALUE) {sequence_options.push(O::MinValue(None));}
            else if p.parse_keyword(K::MAXVALUE) {sequence_options.push(O::MaxValue(None));}
            else {p.expect_keyword_is(K::CYCLE)?;sequence_options.push(O::Cycle(true));}
        } else if p.parse_keyword(K::OWNED) {
            p.expect_keyword_is(K::BY)?;
            if owned_by.is_some() {return Err(sqlparser::parser::ParserError::ParserError("conflicting or redundant options".into()));}
            owned_by=Some(p.parse_object_name(false)?);
        } else {break;}
    }
    Ok(Statement::CreateSequence {temporary,if_not_exists,name,data_type,sequence_options,owned_by})
}
// The role parser's numeric-value path omits unary signs. Fold only the signed
// CONNECTION LIMIT literal; retain its original source span and every other token.
pub(super) fn signed_connection_limit(toks: &[TokenWithSpan]) -> Vec<TokenWithSpan> {
    let mut out=Vec::with_capacity(toks.len());let mut i=0;
    let significant: Vec<_>=toks.iter().enumerate().filter(|(_,t)|!matches!(t.token,Token::Whitespace(_))).collect();
    while i<significant.len() {
        let (_,t)=significant[i];
        if i>=2 && bare_word(&significant[i-2].1.token).as_deref()==Some("CONNECTION")
            && bare_word(&significant[i-1].1.token).as_deref()==Some("LIMIT")
            && matches!(t.token,Token::Minus | Token::Plus)
            && let Some((_,next))=significant.get(i+1)
                && let Token::Number(n,long)=&next.token {
                    let sign=if matches!(t.token,Token::Minus) {"-"} else {""};
                    out.push(TokenWithSpan::new(Token::Number(format!("{sign}{n}"),*long),Span::new(t.span.start,next.span.end)));
                    i+=2;continue;
                }
        out.push(t.clone());i+=1;
    }
    out
}
