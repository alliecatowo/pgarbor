//! SQL statement analysis, CTE/DML/DDL checks, table/column extraction, and lexer safety.

use std::collections::{BTreeMap, BTreeSet};

use super::guard_cycle::skip_cte_search_and_cycle;
use super::{skip_parens, Tok, TokKind};

pub(super) fn main_verb_index(tokens: &[Tok], base: usize, paren_ends: &[Option<usize>]) -> Option<usize> {
    if !tokens.first()?.is_kw("WITH") { return Some(0); }
    // Skip `WITH [RECURSIVE] name [(cols)] AS [NOT] [MATERIALIZED] ( ... ) [SEARCH ...] [CYCLE ...] [, ...]`
    let mut i = 1 + usize::from(tokens.get(1).is_some_and(|t| t.is_kw("RECURSIVE")));
    while i < tokens.len() {
        if tokens.get(i).and_then(Tok::ident_lower).is_none() { return Some(0); }
        i += 1;
        if tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
            i = paren_ends.get(base + i).copied().flatten()?.checked_sub(base)?;
        }
        if !tokens.get(i).is_some_and(|t| t.is_kw("AS")) { return Some(0); }
        i += 1;
        while tokens.get(i).is_some_and(|t| t.is_kw("NOT") || t.is_kw("MATERIALIZED")) { i += 1; }
        if !tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) { return Some(0); }
        i = paren_ends.get(base + i).copied().flatten()?.checked_sub(base)?;
        i = skip_cte_search_and_cycle(tokens, i);
        if tokens.get(i).is_some_and(|t| t.kind == TokKind::Comma) { i += 1; continue; }
        return Some(i.min(tokens.len().saturating_sub(1)));
    }
    Some(0)
}

pub(super) fn slice_offset(outer: &[Tok], inner: &[Tok]) -> usize {
    (inner.as_ptr() as usize - outer.as_ptr() as usize) / std::mem::size_of::<Tok>()
}

pub(super) fn has_top_level_kw(tokens: &[Tok], start: usize, kw: &str) -> bool {
    let mut depth = 0usize;
    for tok in &tokens[start..] {
        match tok.kind {
            TokKind::LParen => depth += 1,
            TokKind::RParen => depth = depth.saturating_sub(1),
            _ if depth == 0 && tok.is_kw(kw) => return true,
            _ => {}
        }
    }
    false
}

/// Read a possibly schema-qualified identifier starting at `idx`, returning `(normalized, next_idx)`.
fn read_qualified_name(tokens: &[Tok], mut idx: usize) -> Option<(String, usize)> {
    let first = tokens.get(idx)?.ident_lower()?;
    let mut parts = vec![first];
    idx += 1;
    while tokens.get(idx).is_some_and(|t| t.kind == TokKind::Dot) {
        if let Some(next) = tokens.get(idx + 1).and_then(Tok::ident_lower) {
            parts.push(next);
            idx += 2;
        } else {
            break;
        }
    }
    Some((parts.join("."), idx))
}

fn is_table_list_end(tok: &Tok) -> bool {
    matches!(tok.kind, TokKind::RParen | TokKind::Semi)
        || matches!(&tok.kind, TokKind::Word(w) if matches!(w.as_str(),
            "WHERE" | "JOIN" | "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL"
            | "GROUP" | "ORDER" | "HAVING" | "LIMIT" | "OFFSET" | "FETCH" | "UNION"
            | "INTERSECT" | "EXCEPT" | "WINDOW" | "FOR" | "ON" | "USING" | "SET"
            | "RETURNING" | "INTO" | "VALUES" | "SELECT" | "FROM" | "IN" | "ACCESS" | "SHARE"
            | "ROW" | "EXCLUSIVE" | "NOWAIT"))
}

fn is_explain_analyze_kw(tok: &Tok) -> bool { tok.is_kw("ANALYZE") || tok.is_kw("ANALYSE") }

pub(super) fn explain_analyzed_body(tokens: &[Tok]) -> Option<&[Tok]> {
    if !tokens.first().is_some_and(|t| t.is_kw("EXPLAIN")) { return None; }
    let (mut i, mut saw_analyze) = (1usize, false);
    if tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
        let mut depth = 1usize; i += 1;
        while i < tokens.len() && depth > 0 {
            match tokens[i].kind {
                TokKind::LParen => depth += 1, TokKind::RParen => depth -= 1,
                _ if depth == 1 && is_explain_analyze_kw(&tokens[i]) => saw_analyze |= !tokens.get(i + 1).is_some_and(|t| t.is_kw("FALSE") || t.is_kw("OFF") || matches!(&t.kind, TokKind::Word(w) if w == "0")),
                _ => {}
            }
            i += 1;
        }
    } else {
        while tokens.get(i).is_some_and(|t| is_explain_analyze_kw(t) || t.is_kw("VERBOSE")) {
            saw_analyze |= is_explain_analyze_kw(&tokens[i]); i += 1;
        }
    }
    if !saw_analyze { return None; }
    let mut body = &tokens[i..];
    while body.first().is_some_and(|t| t.kind == TokKind::LParen) && body.last().is_some_and(|t| t.kind == TokKind::RParen) {
        let mut d = 0usize;
        if !body.iter().enumerate().all(|(idx, t)| { match t.kind { TokKind::LParen => d += 1, TokKind::RParen => d -= 1, _ => {} } d > 0 || idx + 1 == body.len() }) { break; }
        body = &body[1..body.len() - 1];
    }
    Some(body)
}

const MAX_CTE_DEPTH: usize = 64;

enum CteEvent<'a> {
    Body { base: usize, tokens: &'a [Tok] },
    Opaque(&'a Tok, &'static str),
}

/// Precompute the index immediately after the matching `)` for each `(`, or `None` if unclosed.
pub(super) fn compute_paren_ends(tokens: &[Tok]) -> Vec<Option<usize>> {
    let mut ends = vec![None; tokens.len()];
    let mut stack = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokKind::LParen => stack.push(i),
            TokKind::RParen => {
                if let Some(open) = stack.pop() {
                    ends[open] = Some(i + 1);
                }
            }
            _ => {}
        }
    }
    ends
}

fn scan_with_ctes<'a>(
    tokens: &'a [Tok],
    base: usize,
    paren_ends: &[Option<usize>],
    on_event: &mut impl FnMut(CteEvent<'a>),
) {
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i].is_kw("WITH") {
            let mut j = i + 1 + usize::from(tokens.get(i + 1).is_some_and(|t| t.is_kw("RECURSIVE")));
            while j < tokens.len() {
                if tokens.get(j).and_then(Tok::ident_lower).is_none() { break; }
                j += 1;
                if tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) {
                    let Some(abs_end) = paren_ends[base + j] else {
                        on_event(CteEvent::Opaque(&tokens[j], "UNCLOSED_PAREN"));
                        return;
                    };
                    j = abs_end - base;
                }
                if !tokens.get(j).is_some_and(|t| t.is_kw("AS")) { break; }
                j += 1;
                while tokens.get(j).is_some_and(|t| t.is_kw("NOT") || t.is_kw("MATERIALIZED")) { j += 1; }
                if !tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) { break; }
                let open = j;
                let Some(abs_end) = paren_ends[base + open] else {
                    on_event(CteEvent::Opaque(&tokens[open], "UNCLOSED_PAREN"));
                    return;
                };
                let end = abs_end - base;
                if end > open + 1 {
                    on_event(CteEvent::Body { base: base + open + 1, tokens: &tokens[open + 1..end - 1] });
                }
                j = skip_cte_search_and_cycle(tokens, end);
                if let Some(tok) = tokens.get(j)
                    && (tok.is_kw("SEARCH") || tok.is_kw("CYCLE"))
                {
                    let label = if tok.is_kw("SEARCH") { "SEARCH" } else { "CYCLE" };
                    on_event(CteEvent::Opaque(tok, label));
                    break;
                }
                if tokens.get(j).is_some_and(|t| t.kind == TokKind::Comma) { j += 1; continue; }
                break;
            }
            i = j;
            continue;
        }
        i += 1;
    }
}

pub(super) fn has_opaque_cte_clause_at(tokens: &[Tok], base: usize, depth: usize, paren_ends: &[Option<usize>]) -> Option<&'static str> {
    if depth > MAX_CTE_DEPTH {
        return Some("CTE_DEPTH_LIMIT");
    }
    if tokens.first().is_some_and(|t| t.is_kw("EXPLAIN")) {
        let body = explain_analyzed_body(tokens)?;
        return has_opaque_cte_clause_at(body, base + slice_offset(tokens, body), depth + 1, paren_ends);
    }
    if tokens.first().is_some_and(|t| t.is_kw("COPY")) && tokens.get(1).is_some_and(|t| t.kind == TokKind::LParen) {
        let Some(abs_end) = paren_ends[base + 1] else {
            return Some("UNCLOSED_PAREN");
        };
        let end = abs_end - base;
        return (end > 2).then(|| has_opaque_cte_clause_at(&tokens[2..end - 1], base + 2, depth + 1, paren_ends)).flatten();
    }
    let mut found = None;
    scan_with_ctes(tokens, base, paren_ends, &mut |ev| {
        if found.is_some() { return; }
        match ev {
            CteEvent::Body { base: body_base, tokens: body } => {
                found = has_opaque_cte_clause_at(body, body_base, depth + 1, paren_ends);
            }
            CteEvent::Opaque(_tok, label) => found = Some(label),
        }
    });
    found
}

pub(super) fn check_unbounded_dml_in_at(
    tokens: &[Tok],
    base: usize,
    depth: usize,
    paren_ends: &[Option<usize>],
    out: &mut Vec<(usize, &'static str)>,
) {
    if depth > MAX_CTE_DEPTH {
        out.push((tokens.first().map_or(1, |t| t.line), "CTE_DEPTH_LIMIT"));
        return;
    }
    if tokens.first().is_some_and(|t| t.is_kw("EXPLAIN")) {
        if let Some(body) = explain_analyzed_body(tokens) {
            check_unbounded_dml_in_at(body, base + slice_offset(tokens, body), depth + 1, paren_ends, out);
        }
        return;
    }
    if tokens.first().is_some_and(|t| t.is_kw("COPY")) && tokens.get(1).is_some_and(|t| t.kind == TokKind::LParen) {
        let Some(abs_end) = paren_ends[base + 1] else {
            out.push((tokens[1].line, "UNCLOSED_PAREN"));
            return;
        };
        let end = abs_end - base;
        if end > 2 {
            check_unbounded_dml_in_at(&tokens[2..end - 1], base + 2, depth + 1, paren_ends, out);
        }
        return;
    }
    let verb_idx = main_verb_index(tokens, base, paren_ends).unwrap_or(0);
    if let Some(TokKind::Word(w)) = tokens.get(verb_idx).map(|t| &t.kind)
        && matches!(w.as_str(), "UPDATE" | "DELETE" | "MERGE")
        && !has_top_level_kw(tokens, verb_idx + 1, "WHERE")
    {
        let label = match w.as_str() { "UPDATE" => "UPDATE", "DELETE" => "DELETE", _ => "MERGE" };
        out.push((tokens.get(verb_idx).map_or(1, |t| t.line), label));
    }
    scan_with_ctes(tokens, base, paren_ends, &mut |ev| match ev {
        CteEvent::Body { base: body_base, tokens: body } => {
            check_unbounded_dml_in_at(body, body_base, depth + 1, paren_ends, out);
        }
        CteEvent::Opaque(tok, label) => out.push((tok.line, label)),
    });
}

pub(super) fn opaque_dml_message(label: &str, policy: &str) -> String {
    match label {
        "SEARCH" | "CYCLE" => format!("{label} clause is blocked by {policy} policy"),
        "CTE_DEPTH_LIMIT" => format!(
            "CTE nesting exceeds maximum depth ({MAX_CTE_DEPTH}) and is blocked by {policy} policy"
        ),
        "UNCLOSED_PAREN" => {
            format!("unclosed parenthesis in CTE or COPY query is blocked by {policy} policy")
        }
        _ if policy == "block_ddl" => format!("DDL/opaque statement ({label}) is blocked by policy"),
        _ => format!("{label} statement is blocked by {policy} policy"),
    }
}

fn is_non_table_on_target(tok: &Tok) -> bool {
    matches!(&tok.kind, TokKind::Word(w) if matches!(w.as_str(),
        "CONFLICT" | "CONSTRAINT" | "DATABASE" | "SCHEMA" | "FUNCTION" | "PROCEDURE"
        | "SEQUENCE" | "TYPE" | "DOMAIN" | "EXTENSION" | "LANGUAGE" | "TABLESPACE" | "ALL" | "DEFAULT" | "ONLY" | "UPDATE"))
}

type TableRefSpan = (String, usize, usize);
type TableRefsAndAliases = (Vec<TableRefSpan>, BTreeMap<String, String>);

pub(super) fn extract_referenced_tables(tokens: &[Tok]) -> TableRefsAndAliases {
    let (mut refs, mut aliases, mut merge_depth) = (Vec::new(), BTreeMap::new(), None::<usize>);
    let (mut paren_stack, mut from_stack, mut after_join, mut i) = (Vec::<bool>::new(), vec![false], false, 0usize);
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.kind == TokKind::LParen {
            paren_stack.push(i > 0 && (tokens[i - 1].is_kw("EXTRACT") || tokens[i - 1].is_kw("SUBSTRING") || tokens[i - 1].is_kw("TRIM")));
            from_stack.push(false); i += 1; continue;
        }
        if tok.kind == TokKind::RParen { paren_stack.pop(); if from_stack.len() > 1 { from_stack.pop(); } after_join = false; i += 1; continue; }
        if matches!(&tok.kind, TokKind::Word(w) if matches!(w.as_str(), "WHERE" | "GROUP" | "ORDER" | "HAVING" | "LIMIT" | "OFFSET" | "FETCH" | "WINDOW" | "UNION" | "INTERSECT" | "EXCEPT" | "RETURNING" | "SET" | "FOR" | "VALUES" | "SELECT" | "INTO")) {
            after_join = false; if let Some(top) = from_stack.last_mut() { *top = false; }
        }
        if tok.is_kw("MERGE") { merge_depth = Some(paren_stack.len()); }
        let in_expr_from = paren_stack.last().copied().unwrap_or(false);
        let is_merge_on = tok.is_kw("ON") && merge_depth == Some(paren_stack.len());
        let is_join_cond = (after_join && (tok.is_kw("ON") || tok.is_kw("USING"))) || is_merge_on;
        if is_join_cond { after_join = false; if is_merge_on { merge_depth = None; } i += 1; continue; }
        if tok.is_kw("JOIN") { after_join = true; }
        if tok.is_kw("FROM") && !in_expr_from && let Some(top) = from_stack.last_mut() { *top = true; }
        let is_from_comma = tok.kind == TokKind::Comma && from_stack.last().copied().unwrap_or(false);
        let is_on_table = tok.is_kw("ON") && !tokens.get(i + 1).is_some_and(is_non_table_on_target);
        let is_list_kw = (tok.is_kw("FROM") && !in_expr_from) || is_from_comma || tok.is_kw("TRUNCATE") || tok.is_kw("LOCK") || tok.is_kw("TABLE") || tok.is_kw("USING") || is_on_table;
        let triggers_table = is_list_kw || tok.is_kw("JOIN") || tok.is_kw("INTO") || tok.is_kw("UPDATE") || tok.is_kw("COPY");
        if triggers_table {
            let mut j = i + 1;
            if (tok.is_kw("TRUNCATE") || tok.is_kw("LOCK") || tok.is_kw("ON")) && tokens.get(j).is_some_and(|t| t.is_kw("TABLE")) { j += 1; }
            while tokens.get(j).is_some_and(|t| t.is_kw("ONLY") || t.is_kw("LATERAL")) { j += 1; }
            if tokens.get(j).is_some_and(|t| t.is_kw("IF")) && tokens.get(j + 1).is_some_and(|t| t.is_kw("EXISTS")) { j += 2; }
            if tokens.get(j).is_some_and(|t| t.is_kw("IF")) && tokens.get(j + 1).is_some_and(|t| t.is_kw("NOT")) && tokens.get(j + 2).is_some_and(|t| t.is_kw("EXISTS")) { j += 3; }
            let is_action_update = tok.is_kw("UPDATE") && i > 0 && (tokens[i - 1].is_kw("ON") || tokens[i - 1].is_kw("DO") || tokens[i - 1].is_kw("FOR"));
            let is_dml_into = tok.is_kw("INTO") && i > 0 && (tokens[i - 1].is_kw("INSERT") || tokens[i - 1].is_kw("MERGE"));
            let track_alias = (tok.is_kw("FROM") && !in_expr_from) || is_from_comma || tok.is_kw("JOIN") || tok.is_kw("UPDATE") || tok.is_kw("USING") || is_dml_into;
            let fn_call_ok = tok.is_kw("FROM") || is_from_comma || tok.is_kw("JOIN") || tok.is_kw("USING");
            if !is_action_update {
                loop {
                    while tokens.get(j).is_some_and(|t| t.is_kw("ONLY") || t.is_kw("LATERAL")) { j += 1; }
                    let Some(next_tok) = tokens.get(j) else { break };
                    let tbl_name = if next_tok.kind == TokKind::LParen {
                        if !(is_list_kw && !tok.is_kw("USING") && !tok.is_kw("ON")) { break; }
                        j = skip_parens(tokens, j); None
                    } else if next_tok.is_kw("SET") || next_tok.is_kw("KEY") || next_tok.is_kw("NO") || next_tok.is_kw("WHERE") || next_tok.is_kw("OF") {
                        break;
                    } else if let Some((name, end_j)) = read_qualified_name(tokens, j) {
                        refs.push((name.clone(), j, end_j)); j = end_j;
                        if fn_call_ok && tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) { j = skip_parens(tokens, j); }
                        Some(name)
                    } else { break };
                    if tokens.get(j).is_some_and(|t| t.is_kw("AS")) {
                        j += 1;
                        if let Some(a) = tokens.get(j).and_then(Tok::ident_lower) {
                            if track_alias && let Some(ref tn) = tbl_name { aliases.insert(a, tn.clone()); }
                            j += 1;
                        }
                    } else if let Some(a) = tokens.get(j).filter(|t| !is_table_list_end(t) && t.kind != TokKind::Comma && t.kind != TokKind::LParen).and_then(Tok::ident_lower) {
                        if track_alias && let Some(ref tn) = tbl_name { aliases.insert(a, tn.clone()); }
                        j += 1;
                    }
                    if !is_list_kw { break; }
                    if tokens.get(j).is_some_and(|t| t.kind == TokKind::LParen) { j = skip_parens(tokens, j); }
                    if tokens.get(j).is_some_and(|t| t.kind == TokKind::Comma) { j += 1; continue; }
                    break;
                }
            }
        }
        i += 1;
    }
    (refs, aliases)
}

pub(super) fn table_matches_deny(referenced: &str, denied: &str) -> bool {
    if referenced == denied { return true; }
    let ref_short = referenced.rsplit('.').next().unwrap_or(referenced);
    if !denied.contains('.') && ref_short == denied { return true; }
    !referenced.contains('.') && denied.rsplit('.').next() == Some(referenced)
}

pub(super) fn dotted_ident_chain(tokens: &[Tok], pos: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let Some(cur) = tokens.get(pos).and_then(Tok::ident_lower) else { return parts };
    parts.push(cur);
    let mut p = pos;
    while p >= 2 && tokens[p - 1].kind == TokKind::Dot {
        if let Some(prev) = tokens[p - 2].ident_lower() { parts.push(prev); p -= 2; } else { break; }
    }
    parts.reverse();
    parts
}

pub(super) fn match_mask_rule<'a>(chain: &[String], rules: &'a BTreeSet<String>) -> Option<&'a str> {
    for start in 0..chain.len() {
        let suffix = chain[start..].join(".");
        if let Some(r) = rules.get(&suffix) { return Some(r.as_str()); }
    }
    if chain.len() == 2 {
        let tail = format!(".{}.{}", chain[0], chain[1]);
        return rules.iter().find(|r| r.split('.').count() == 3 && r.ends_with(&tail)).map(String::as_str);
    }
    None
}

pub(super) fn is_explainable_verb(verb: &str) -> bool {
    matches!(verb, "SELECT" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "VALUES" | "TABLE" | "MERGE")
}

pub(super) fn snippet_of(sql: &str, tokens: &[Tok]) -> String {
    let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else { return String::new() };
    let compact = sql.get(first.start..last.end).unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() > 96 {
        let mut end = 93;
        while !compact.is_char_boundary(end) { end -= 1; }
        format!("{}...", &compact[..end])
    } else { compact }
}

fn is_lexer_desync_guc(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "standard_conforming_strings" | "backslash_quote"
    )
}

pub(super) fn check_lexer_desync_stmt(tokens: &[Tok]) -> Option<&'static str> {
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.is_kw("SET") {
            let mut j = i + 1;
            if tokens.get(j).is_some_and(|t| t.is_kw("LOCAL") || t.is_kw("SESSION")) {
                j += 1;
            }
            if let Some(guc) = tokens.get(j).and_then(Tok::ident_lower)
                && is_lexer_desync_guc(&guc)
            {
                return Some("changing standard_conforming_strings or backslash_quote is rejected for lexer safety");
            }
        } else if tok.is_kw("RESET") {
            if let Some(target) = tokens.get(i + 1).and_then(Tok::ident_lower)
                && (target == "all" || is_lexer_desync_guc(&target))
            {
                return Some("RESET standard_conforming_strings/backslash_quote/ALL is rejected for lexer safety");
            }
        } else if tok.ident_lower().as_deref() == Some("set_config")
            && tokens.get(i + 1).is_some_and(|t| t.kind == TokKind::LParen)
        {
            let mut depth = 0usize;
            let mut first_arg_plain = true;
            let mut saw_str = false;
            let mut arg_val = String::new();
            for atok in &tokens[i + 1..] {
                match &atok.kind {
                    TokKind::LParen => {
                        depth += 1;
                        if depth > 1 {
                            first_arg_plain = false;
                        }
                    }
                    TokKind::RParen => {
                        if depth == 1 {
                            break;
                        }
                        depth = depth.saturating_sub(1);
                    }
                    TokKind::StringLit(s) if depth == 1 => {
                        if saw_str {
                            first_arg_plain = false;
                        }
                        saw_str = true;
                        arg_val.push_str(&s.to_ascii_lowercase());
                    }
                    TokKind::EscStringLit | TokKind::UnicodeEscape => {
                        return Some("set_config with escaped string argument is rejected for lexer safety");
                    }
                    TokKind::Comma if depth == 1 => break,
                    _ if depth >= 1 => {
                        first_arg_plain = false;
                        if let Some(w) = atok.ident_lower()
                            && is_lexer_desync_guc(&w)
                        {
                            return Some("set_config modifying standard_conforming_strings or backslash_quote is rejected");
                        }
                    }
                    _ => {}
                }
            }
            if is_lexer_desync_guc(&arg_val) || !saw_str || !first_arg_plain {
                return Some("set_config targeting string-escaping settings or dynamic names is rejected for lexer safety");
            }
        }
        i += 1;
    }
    None
}
