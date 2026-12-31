//! Statement staging, CREATE SCHEMA splitting, and token byte spans.

use super::*;

/// Stage the statement in `tokens[start..end]`. PostgreSQL's parser sees the `;` that ends a statement, so
/// a statement that stops too early is a syntax error at that `;`.
pub(crate) fn stage_statement(src: &SourceMap, tokens: &[TokenWithSpan], start: usize, end: usize) -> Result<Staged> {
    if let Some(err) = cursor::explain_grammar_error(src, tokens, start, end) {
        return Err(err);
    }
    if let Some(staged) = cursor::stage_explained(src, tokens, start, end)? {
        return Ok(staged);
    }
    stage_tokens(src, tokens, start, end).map_err(|e| match next_significant(tokens, end) {
        Some(i) if matches!(tokens[i].token, Token::SemiColon) && diag::is_syntax_error_eof(&e) => {
            syntax_error::token_problem(&tokens[i], src)
        }
        _ => e,
    })
}

pub(super) fn stage_tokens(
    src: &SourceMap,
    tokens: &[TokenWithSpan],
    start: usize,
    end: usize,
) -> Result<Staged> {
    let elements = schema_elements::split(&tokens[start..end]);
    if let Some((first_element, _)) = elements.first() {
        return stage_create_schema(src, tokens, start, end, start + first_element, &elements);
    }
    let first = &tokens[start];
    let last = &tokens[end - 1];
    let (byte_start, first_end) = token_bytes(src, &first.span)?;
    let (_, byte_end) = token_bytes(src, &last.span)?;
    let pos = src.char_pos(first.span.start).ok_or_else(|| PgError::internal("statement without position"))?;

    // Chunk tokens plus a terminating EOF located at the end of the last token. A chunk closed by
    // `;` keeps that `;`'s span on its EOF (zero-width otherwise): PG reads the `;` as the token that
    // broke the statement, so an error found at the EOF is reported at the `;` (syntax_error::parser_problem).
    let mut toks: Vec<TokenWithSpan> = tokens[start..end].to_vec();
    let eof_loc = last.span.end;
    let eof_span = match tokens[end..].iter().find(|t| !matches!(t.token, Token::Whitespace(_))) {
        Some(t) if matches!(t.token, Token::SemiColon) => t.span,
        _ => Span::new(eof_loc, eof_loc),
    };
    toks.push(TokenWithSpan::new(Token::EOF, eof_span));
    let toks = pg_lexical_tokens(toks);
    let toks = unicode_escapes(toks, src)?;
    lexical_problem(&toks, src)?;
    reject_set_placeholder(&toks, src)?;
    reject_copy_format_json(&toks, src)?;
    if let Some(copy) = copy_stmt::parse(src, &toks, 0, toks.len() - 1)? {
        return Ok(Staged {
            parsed: Parsed::Extra(ExtraStatement::Copy(Box::new(copy))),
            identity_groups: Vec::new(),
            fk_set_groups: Vec::new(),
            view_trailer: None,
            index_opclass_opts: Vec::new(),
            overriding: None,
            cte_overriding: Vec::new(),
            table_layout: None,
            schema_elements: Vec::new(),
            explained_cursor: None,
            text: src.slice(byte_start, byte_end).to_string(),
            byte_start,
            byte_end,
            pos,
            first_text: src.slice(byte_start, first_end).to_string(),
        });
    }

    let toks = deallocate_prepare_name(toks);
    let toks = merge_operator_names(toks, src)?;
    let toks = spell_operator_runs(toks, src)?;
    let toks = prefix_qualified_operators(toks, src);
    let toks = parenthesize_operator_subscripts(toks);
    let mut syntax_markers = Vec::new();
    let toks = mark_tablesample(toks, src, &mut syntax_markers)?;
    let toks = at_local(toks);
    let toks = drop_group_as_role(toks);
    let toks = set_role_as_parameter(toks);
    let toks = legacy_named_arguments(toks);
    let toks = join_composite_compare_ops(toks);
    let toks = values_subqueries(toks);
    let toks = not_before_exists(toks);

    let (toks, foreign) = crate::foreign_table::extract(toks, src)?;
    let toks = crate::foreign_table::without_foreign(&toks, "DROP").unwrap_or(toks);
    let toks = if is_foreign_table_alter(&toks) { crate::foreign_table::without_foreign(&toks, "ALTER").unwrap_or(toks) } else { toks };

    let mut identity_groups = Vec::new();
    let mut fk_set_groups = Vec::new();
    let mut view_trailer = None;
    let mut index_opclass_opts = Vec::new();
    let mut overriding = None;
    let mut cte_overriding = Vec::new();
    let mut table_layout = None;
    let parsed = if parser_extra::routine::is_create_routine(&toks) {
        Parsed::Extra(parser_extra::routine::parse_create_routine(toks, &tokens[start..end], src, &mut syntax_markers)?)
    } else if parser_extra::routine::is_alter_routine(&toks) {
        Parsed::Extra(parser_extra::routine::parse_alter_routine(toks, src)?)
    } else if parser_extra::is_extra_statement(&toks)? {
        Parsed::Extra(parser_extra::parse_extra(toks, src, &mut syntax_markers)?)
    } else {
        let (toks, ov) = extract_insert_overriding(toks, src)?;
        overriding = ov;
        let (toks, cte_ov) = extract_cte_overriding(toks, src)?;
        cte_overriding = cte_ov;
        policy_as_option(&toks, src)?;
        // The OVERRIDING clauses of MERGE INSERT actions are read per action by the binder.
        let (toks, _) = merge_insert_forms(toks);
        let (toks, layout) = table_layout::extract(toks, src)?;
        table_layout = layout;
        if foreign.is_some() {
            table_layout.get_or_insert_with(TableLayout::default).foreign = foreign;
        }
        let (toks, domain_quals) = domain_null_constraints(&toks, src);
        if !domain_quals.is_empty() {
            table_layout.get_or_insert_with(TableLayout::default).domain_qualifiers = domain_quals;
        }
        strict_check::check(&toks, src)?;
        misplaced_key_enforced(&toks, src)?;
        index_if_not_exists_needs_name(&toks, src)?;
        if is_query_statement(&toks) {
            crate::expr_syntax::check(&toks, src)?;
        }
        // Locking clauses also occur inside CREATE VIEW / CREATE TABLE AS queries.
        let toks = crate::locking::rewrite(toks, src, &mut syntax_markers)?;
        let toks = crate::parser_hier::mark_only_relations(toks, &mut syntax_markers);
        let toks = crate::parser_hier::partition_column_types(toks);
        let toks = crate::parser_returning::mark_returning_options(toks, src, &mut syntax_markers)?;
        let toks = strip_drop_index_concurrently(toks)?;
        let toks = utility_dollar_text(toks);
        let toks = pct_type_refs(toks, &mut syntax_markers);
        let toks = strip_legacy_operator_options(toks);
        let toks = interval_precision_literals(toks);
        let toks = function_cost_attrs(toks, &mut syntax_markers);
        let toks = strip_frame_exclusion(prepare_frame_offsets(mark_group_quantifier(rewrite_fetch_expression(toks, &mut syntax_markers), &mut syntax_markers)));
        let toks = create_table_oids(toks, src)?;
        let toks = crate::temporal_keys::mark(toks, src, &mut syntax_markers)?;
        let toks = flatten_nested_grouping_sets(grouping_elements_in_parens(toks));
        let toks = unwrap_left_joins(toks);
        let (toks, opclass_opts) = gist_siglen_params(toks, src)?;
        index_opclass_opts = opclass_opts;
        let toks = storage_parameters(toks);
        let toks = public_before_grantees(toks);
        let toks = only_parenthesized_names(toks);
        let toks = not_valid_last(toks);
        reject_include_expressions(&toks)?;
        let (toks, trailer) = view_trailer_opts::extract(&toks);
        recursive_view_needs_columns(&toks, src)?;
        let recursive = recursive_view(&toks);
        let is_recursive_view = recursive.is_some();
        let toks = recursive.unwrap_or(toks);
        if is_recursive_view
            && let Some(at) = trailer.as_ref().and_then(|t| t.check_option_at) {
                let mut e = PgError::new(
                    pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
                    "WITH CHECK OPTION not supported on recursive views",
                );
                e.position = src.char_pos(at);
                return Err(e);
            }
        view_trailer = trailer;
        let (ast_toks, groups) = identity_opts::extract(&toks, src)?;
        identity_groups = groups;
        if let Some((at, set_default)) = fk_set_opts::update_column_list(&ast_toks) {
            let action = if set_default { "SET DEFAULT" } else { "SET NULL" };
            let mut e = PgError::new(
                pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
                format!("a column list with {action} is only supported for ON DELETE actions"),
            );
            e.position = src.pos_of_span(ast_toks[at].span);
            return Err(e);
        }
        let (ast_toks, set_groups) = fk_set_opts::extract(&ast_toks);
        fk_set_groups = set_groups;
        let (stmt, alter_ops, ast_markers) = parse_ast_chunk(&ast_toks, src)?;
        if !alter_ops.is_empty() {
            table_layout.get_or_insert_with(TableLayout::default).alter_ops = alter_ops;
        }
        syntax_markers.extend(ast_markers);
        Parsed::Ast(Box::new(stmt))
    };
    if !syntax_markers.is_empty() {
        table_layout.get_or_insert_with(TableLayout::default).syntax_markers = syntax_markers;
    }

    Ok(Staged {
        parsed,
        identity_groups,
        fk_set_groups,
        view_trailer,
        index_opclass_opts,
        overriding,
        cte_overriding,
        table_layout,
        schema_elements: Vec::new(),
        explained_cursor: None,
        text: src.slice(byte_start, byte_end).to_string(),
        byte_start,
        byte_end,
        pos,
        first_text: src.slice(byte_start, first_end).to_string(),
    })
}

/// Is this a query or DML statement (possibly under `EXPLAIN` or `PREPARE`), where `=` between operands
/// always is an operator or a `SET` assignment?
pub(super) fn is_query_statement(toks: &[TokenWithSpan]) -> bool {
    let first = toks.iter().find(|t| !matches!(t.token, Token::Whitespace(_) | Token::LParen));
    let head = first.and_then(|t| bare_word(&t.token));
    matches!(
        head.as_deref(),
        Some("SELECT" | "VALUES" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "EXPLAIN" | "PREPARE")
    )
}

/// `CREATE SCHEMA ... schema_element ...`: the header (up to token `at`) and every element are staged
/// as statements of their own; `elements` are token ranges relative to `start`.
pub(super) fn stage_create_schema(
    src: &SourceMap,
    tokens: &[TokenWithSpan],
    start: usize,
    end: usize,
    at: usize,
    elements: &[(usize, usize)],
) -> Result<Staged> {
    let (_, header_end) = trim_range(tokens, start, at).ok_or_else(|| PgError::internal("empty CREATE SCHEMA"))?;
    let header: Vec<String> = tokens[start..header_end].iter().filter_map(|t| bare_word(&t.token)).collect();
    let mut staged = stage_statement(src, tokens, start, header_end)?;
    for &(s, e) in elements {
        let (s, e) = (start + s, start + e);
        schema_elements::check_element(&tokens[s..e], src)?;
        let element = stage_statement(src, tokens, s, e)?;
        schema_elements::check_parsed_element(&element.parsed, &tokens[s..e], src)?;
        staged.schema_elements.push(element);
    }
    if header.windows(3).any(|w| w[0] == "IF" && w[1] == "NOT" && w[2] == "EXISTS") {
        let err = PgError::new(
            pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED,
            "CREATE SCHEMA IF NOT EXISTS cannot include schema elements",
        );
        return Err(match src.char_pos(tokens[at].span.start) {
            Some(pos) => err.with_position(pos),
            None => err,
        });
    }
    let (_, byte_end) = token_bytes(src, &tokens[end - 1].span)?;
    staged.text = src.slice(staged.byte_start, byte_end).to_string();
    staged.byte_end = byte_end;
    Ok(staged)
}

/// A parsed chunk before the support check (kept separate so every grammar error of the string
/// is reported before any "unsupported" error, as PostgreSQL's grammar phase does).
pub(crate) struct Staged {
    pub(crate) parsed: Parsed,
    identity_groups: Vec<IdentityGroup>,
    fk_set_groups: Vec<FkSetGroup>,
    view_trailer: Option<ViewTrailer>,
    index_opclass_opts: Vec<IndexOpclassOpts>,
    pub(crate) overriding: Option<crate::ir::stmt::Overriding>,
    pub(crate) cte_overriding: CteOverriding,
    pub(crate) table_layout: Option<TableLayout>,
    schema_elements: Vec<Staged>,
    pub(super) explained_cursor: Option<crate::ir::stmt::CursorPlan>,
    pub(crate) text: String,
    pub(crate) byte_start: usize,
    byte_end: usize,
    pos: u32,
    first_text: String,
}

impl Staged {
    pub(super) fn finish(self, src: &Arc<SourceMap>, index: usize) -> Result<RawStatement> {
        // A DECLARE is a cursor command: the session and PL/pgSQL run it (`cursor.rs`, `cursor_commands`), and a
        // SQL-language body runs it the same way. Only the binder refuses one, so a stray DECLARE stays 0A000 there.
        let is_declare = matches!(&self.parsed, Parsed::Ast(ast) if matches!(**ast, Statement::Declare { .. }));
        if !is_declare {
            classify::check_supported(&self.parsed, &self.first_text, Some(self.pos))?;
        }
        Ok(RawStatement {
            parsed: self.parsed,
            identity_groups: self.identity_groups,
            fk_set_groups: self.fk_set_groups,
            view_trailer: self.view_trailer,
            index_opclass_opts: self.index_opclass_opts,
            overriding: self.overriding,
            cte_overriding: self.cte_overriding,
            table_layout: self.table_layout,
            schema_elements: self
                .schema_elements
                .into_iter()
                .map(|e| e.finish(src, index))
                .collect::<Result<Vec<_>>>()?,
            explained_cursor: self.explained_cursor,
            text: self.text,
            byte_start: self.byte_start,
            byte_end: self.byte_end,
            pos: self.pos,
            index,
            source: Arc::clone(src),
        })
    }
}

/// Byte range of a token span inside the query text (`SourceMap::byte_offset` of start and end).
pub(super) fn token_bytes(src: &SourceMap, span: &Span) -> Result<(usize, usize)> {
    match (src.byte_offset(span.start), src.byte_offset(span.end)) {
        (Some(s), Some(e)) => Ok((s, e)),
        _ => Err(PgError::internal("token location outside the query text")),
    }
}
