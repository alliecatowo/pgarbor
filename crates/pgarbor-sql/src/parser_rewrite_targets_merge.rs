//! Data-modifying targets, subscript assignments, POLICY options, and MERGE/CTE OVERRIDING.

use super::*;
use crate::table_layout::{
    SyntaxMarker, SyntaxMarkerEntry, INSERT_TARGET_PLACEHOLDER, SUBSCRIPT_ASSIGN_PLACEHOLDER,
    SUBSCRIPT_TARGET_PLACEHOLDER,
};

/// The data-modifying statements a command holds, as (keyword, end): the command itself, also below
/// `PREPARE .. AS` and `EXPLAIN`, and those of a `WITH` list, main statement and bodies alike.
pub(super) fn data_modifying_statements(toks: &[TokenWithSpan]) -> Vec<(usize, usize)> {
    let head = statement_head(toks).and_then(|head| match bare_word(&toks[head].token).as_deref() {
        Some("PREPARE") => next_significant(toks, find_depth0_word(toks, head + 1, "AS")? + 1),
        _ => Some(head),
    });
    let mut out = Vec::new();
    let mut pending: Vec<(usize, usize)> = head.map(|head| (head, toks.len())).into_iter().collect();
    while let Some((head, end)) = pending.pop() {
        match bare_word(&toks[head].token).as_deref() {
            Some("UPDATE" | "INSERT" | "MERGE") => out.push((head, end)),
            Some("WITH") => {
                // The bodies are parenthesized; the main statement is the first of these words outside them.
                let mut depth = 0usize;
                let mut open = 0usize;
                for i in head + 1..end {
                    match toks[i].token {
                        Token::LParen => {
                            if depth == 0 {
                                open = i;
                            }
                            depth += 1;
                        }
                        Token::RParen => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                pending.extend(next_significant(toks, open + 1).filter(|&k| k < i).map(|k| (k, i)));
                            }
                        }
                        _ if depth == 0 => {
                            if matches!(bare_word(&toks[i].token).as_deref(), Some("SELECT" | "UPDATE" | "INSERT" | "DELETE" | "MERGE")) {
                                // `SEARCH .. SET column` is a word of the list itself, never one of these.
                                pending.push((i, end));
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Rewrite the indirected column targets of UPDATE `SET` lists, of INSERT column lists and of the
/// `ON CONFLICT .. DO UPDATE SET` list of an INSERT into exact-`Span` [`SyntaxMarker`] placeholders.
/// Every other token is unchanged, so a statement without such a target is returned as it is.
pub(super) fn mark_subscript_targets(
    toks: &[TokenWithSpan],
    src: &SourceMap,
    syntax_markers: &mut Vec<SyntaxMarkerEntry>,
) -> Result<Vec<TokenWithSpan>> {
    let mut found: Vec<IndirectedTarget> = Vec::new();
    for (head, end) in data_modifying_statements(toks) {
        scan_statement_targets(&toks[..end], head, &mut found);
    }
    if found.is_empty() {
        return Ok(toks.to_vec());
    }
    found.sort_unstable();
    // A MERGE list runs on into the clauses after it, which are scanned again.
    found.dedup();
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 2 * found.len());
    let mut at = 0usize;
    for (name, first, last, whole_entry) in found {
        if whole_entry {
            let (start, _) = token_bytes(src, &toks[name].span)?;
            let (_, end) = token_bytes(src, &toks[last].span)?;
            let span = toks[name].span;
            syntax_markers.push(SyntaxMarkerEntry {
                span,
                marker: SyntaxMarker::InsertTarget(src.slice(start, end).to_string()),
            });
            out.extend_from_slice(&toks[at..name]);
            out.push(TokenWithSpan::new(Token::make_word(INSERT_TARGET_PLACEHOLDER, Some('"')), span));
        } else {
            let target_span = toks[first].span;
            syntax_markers.push(SyntaxMarkerEntry { span: target_span, marker: SyntaxMarker::SubscriptTarget });
            out.extend_from_slice(&toks[at..first]);
            out.push(TokenWithSpan::new(Token::Period, target_span));
            out.push(TokenWithSpan::new(Token::make_word(SUBSCRIPT_TARGET_PLACEHOLDER, Some('"')), target_span));
            if let Some((eq, end)) = assigned_value_extent(toks, last) {
                let span = toks[eq].span;
                syntax_markers.push(SyntaxMarkerEntry { span, marker: SyntaxMarker::SubscriptAssign });
                out.extend_from_slice(&toks[last + 1..=eq]);
                out.push(TokenWithSpan::new(Token::make_word(SUBSCRIPT_ASSIGN_PLACEHOLDER, Some('"')), span));
                out.push(TokenWithSpan::new(Token::LParen, span));
                out.extend_from_slice(&toks[name..=last]);
                out.push(TokenWithSpan::new(Token::Comma, span));
                out.extend_from_slice(&toks[eq + 1..end]);
                out.push(TokenWithSpan::new(Token::RParen, span));
                at = end;
                continue;
            }
        }
        at = last + 1;
    }
    out.extend_from_slice(&toks[at..]);
    Ok(out)
}

/// The `=` that follows the SET target ending at token `last`, and the index just past its value: the
/// next depth-0 comma, semicolon, unmatched `)` or clause keyword. `None` when no value follows.
pub(super) fn assigned_value_extent(toks: &[TokenWithSpan], last: usize) -> Option<(usize, usize)> {
    let eq = next_significant(toks, last + 1).filter(|&k| matches!(toks[k].token, Token::Eq))?;
    let mut depth = 0usize;
    let mut previous: Option<String> = None;
    let mut end = eq + 1;
    let mut cases = 0usize;
    while let Some(t) = toks.get(end) {
        match &t.token {
            Token::EOF => break,
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket if depth == 0 => break,
            Token::RParen | Token::RBracket => depth -= 1,
            Token::Comma | Token::SemiColon if depth == 0 => break,
            _ => {}
        }
        if !matches!(t.token, Token::Whitespace(_)) {
            let word = bare_word(&t.token);
            // `IS [NOT] DISTINCT FROM` is an operator, not the FROM clause.
            match word.as_deref() {
                Some("CASE") => cases += 1,
                Some("END") => cases = cases.saturating_sub(1),
                _ => {}
            }
            let clause = match word.as_deref() {
                Some("WHERE" | "RETURNING") => true,
                // The next clause of a MERGE, as opposed to a branch of CASE.
                Some("WHEN") => cases == 0,
                Some("FROM") => previous.as_deref() != Some("DISTINCT"),
                _ => false,
            };
            if depth == 0 && clause {
                break;
            }
            previous = word;
        }
        end += 1;
    }
    next_significant(toks, eq + 1).filter(|&first| first < end).map(|_| (eq, end))
}

/// Scan one comma-separated target list starting at token `start`. The list ends at the first depth-0
/// word in `stops`, at a depth-0 `)` (the enclosing list), or at the end of the tokens. An entry that
/// begins with an indirected column name is recorded in `found`; `insert_list` selects the INSERT
/// column-list form (dotted field names too, whole-entry replacement).
pub(super) fn scan_target_list(
    toks: &[TokenWithSpan],
    start: usize,
    stops: &[&str],
    insert_list: bool,
    found: &mut Vec<IndirectedTarget>,
) {
    let mut depth = 0usize;
    let mut entry_start = true;
    let mut i = start;
    while i < toks.len() {
        let t = &toks[i].token;
        if matches!(t, Token::Whitespace(_)) {
            i += 1;
            continue;
        }
        if depth == 0 {
            if matches!(t, Token::RParen) {
                return;
            }
            if bare_word(t).is_some_and(|w| stops.contains(&w.as_str())) {
                return;
            }
            if entry_start {
                // A SET target that only selects fields parses as a qualified name; one with a
                // subscript anywhere in its path (`c.tags[2]`, `l[1].z`) needs the rewrite.
                let subscripted =
                    |&(first, last): &(usize, usize)| toks[first..=last].iter().any(|t| t.token == Token::LBracket);
                // `(a[1], b) = ..`: a subscripted entry of a multiple-column item travels as its text.
                if !insert_list && matches!(t, Token::LParen) {
                    let mut inner = Vec::new();
                    scan_target_list(toks, i + 1, &[], true, &mut inner);
                    inner.retain(|&(_, first, last, _)| subscripted(&(first, last)));
                    found.append(&mut inner);
                }
                if let Some((first, last)) = indirection_extent(toks, i).filter(|e| insert_list || subscripted(e)) {
                    found.push((i, first, last, insert_list));
                    i = last + 1;
                    entry_start = false;
                    continue;
                }
            }
        }
        entry_start = false;
        match t {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => entry_start = true,
            _ => {}
        }
        i += 1;
    }
}

/// Extent of the indirection that follows the column name at token `i`: `[..]` groups and `.name`
/// parts. Returns (first suffix token, last suffix token), or `None` when there is none.
pub(super) fn indirection_extent(toks: &[TokenWithSpan], i: usize) -> Option<(usize, usize)> {
    if !matches!(toks[i].token, Token::Word(_)) {
        return None;
    }
    let mut last = i;
    let mut first: Option<usize> = None;
    while let Some(k) = next_significant(toks, last + 1) {
        let end = match toks[k].token {
            Token::LBracket => match bracket_close(toks, k) {
                Some(close) => close,
                None => break,
            },
            Token::Period => match next_significant(toks, k + 1) {
                Some(w) if matches!(toks[w].token, Token::Word(_)) => w,
                _ => break,
            },
            _ => break,
        };
        first.get_or_insert(k);
        last = end;
    }
    first.map(|f| (f, last))
}

/// Index of the `]` that closes the `[` at token `open`.
pub(super) fn bracket_close(toks: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (j, t) in toks.iter().enumerate().skip(open) {
        match t.token {
            Token::LBracket => depth += 1,
            Token::RBracket => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
}

/// Index of the first token at or after `from` that is the unquoted word `word` (uppercase) at parenthesis
/// and bracket depth zero.
pub(super) fn find_depth0_word(toks: &[TokenWithSpan], from: usize, word: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate().skip(from) {
        match t.token {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 && bare_word(&t.token).as_deref() == Some(word) {
            return Some(i);
        }
    }
    None
}

/// For an INSERT whose table name is followed directly by a column list, the token index just after that
/// list's `(`. A `VALUES`, `SELECT`, `WITH`, `TABLE` or `DEFAULT` keyword before the `(`, or a query inside
/// the parentheses, means there is no column list.
pub(super) fn insert_column_list_open(toks: &[TokenWithSpan], head: usize) -> Option<usize> {
    let into = find_depth0_word(toks, head + 1, "INTO")?;
    let mut k = next_significant(toks, into + 1)?;
    loop {
        match &toks[k].token {
            Token::LParen => {
                let first = next_significant(toks, k + 1)?;
                let query_start = matches!(
                    bare_word(&toks[first].token).as_deref(),
                    Some("SELECT" | "WITH" | "VALUES" | "TABLE")
                );
                return if query_start { None } else { Some(k + 1) };
            }
            Token::Period => {}
            Token::Word(w) => {
                let keyword = w.quote_style.is_none()
                    && matches!(w.value.to_ascii_uppercase().as_str(), "VALUES" | "SELECT" | "DEFAULT" | "WITH" | "TABLE" | "OVERRIDING");
                if keyword {
                    return None;
                }
            }
            _ => return None,
        }
        k = next_significant(toks, k + 1)?;
    }
}

/// gram.y `RowSecurityDefaultPermissive`: `CREATE POLICY name ON table AS <ident>` accepts any identifier
/// and rejects everything but PERMISSIVE / RESTRICTIVE with 42601 `unrecognized row security option`.
pub(super) fn policy_as_option(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let sig: Vec<usize> = (0..toks.len()).filter(|&i| !matches!(toks[i].token, Token::Whitespace(_) | Token::EOF)).collect();
    let word = |k: usize| sig.get(k).and_then(|&i| bare_word(&toks[i].token));
    if word(0).as_deref() != Some("CREATE") || word(1).as_deref() != Some("POLICY") {
        return Ok(());
    }
    // CREATE POLICY name ON qualified.name AS opt
    let mut k = 3;
    if word(k).as_deref() != Some("ON") {
        return Ok(());
    }
    k += 2;
    while sig.get(k).is_some_and(|&i| matches!(toks[i].token, Token::Period)) {
        k += 2;
    }
    if word(k).as_deref() != Some("AS") {
        return Ok(());
    }
    let Some(&opt_at) = sig.get(k + 1) else { return Ok(()) };
    let Token::Word(w) = &toks[opt_at].token else { return Ok(()) };
    let folded = if w.quote_style.is_none() { w.value.to_ascii_lowercase() } else { w.value.clone() };
    if folded == "permissive" || folded == "restrictive" {
        return Ok(());
    }
    let mut e = PgError::new(
        pgarbor_common::SqlState::SYNTAX_ERROR,
        format!("unrecognized row security option \"{folded}\""),
    )
    .with_hint("Only PERMISSIVE or RESTRICTIVE policies are supported currently.");
    if let Some(pos) = src.char_pos(toks[opt_at].span.start) {
        e = e.with_position(pos);
    }
    Err(e)
}

/// Per MERGE `INSERT` action: its `OVERRIDING` clause, and whether it is `INSERT DEFAULT VALUES`.
pub(crate) type MergeInsertForms = Vec<(Option<crate::ir::stmt::Overriding>, bool)>;

/// MERGE INSERT actions (gram.y `merge_insert`) that sqlparser 0.63 cannot parse: `THEN INSERT DEFAULT VALUES`
/// becomes `THEN INSERT VALUES (DEFAULT)` (same effect with the implicit column list: the first column gets its
/// default, every other column too), and `THEN INSERT [(cols)] OVERRIDING {SYSTEM|USER} VALUE` loses the clause,
/// which is returned for the binder (one clause per statement; the last one wins).
pub(super) fn merge_insert_forms(toks: Vec<TokenWithSpan>) -> (Vec<TokenWithSpan>, MergeInsertForms) {
    let has_merge = toks.iter().any(|t| bare_word(&t.token).as_deref() == Some("MERGE"));
    if !has_merge {
        return (toks, Vec::new());
    }
    let mut out: Vec<TokenWithSpan> = Vec::with_capacity(toks.len() + 2);
    let mut overriding_of_insert = Vec::new();
    let mut default_values_of_insert = Vec::new();
    let mut i = 0usize;
    while i < toks.len() {
        let is_insert = bare_word(&toks[i].token).as_deref() == Some("INSERT")
            && out
                .iter()
                .rev()
                .find(|t| !matches!(t.token, Token::Whitespace(_)))
                .is_some_and(|t| bare_word(&t.token).as_deref() == Some("THEN"))
            && next_significant(&toks, i + 1).is_some_and(|n| {
                matches!(toks[n].token, Token::LParen) || matches!(bare_word(&toks[n].token).as_deref(), Some("DEFAULT" | "OVERRIDING" | "VALUES"))
            });
        if !is_insert {
            out.push(toks[i].clone());
            i += 1;
            continue;
        }
        out.push(toks[i].clone());
        overriding_of_insert.push(None);
        default_values_of_insert.push(false);
        let mut k = next_significant(&toks, i + 1);
        // `DEFAULT VALUES`
        if let Some(d) = k
            && bare_word(&toks[d].token).as_deref() == Some("DEFAULT")
                && let Some(v) = next_significant(&toks, d + 1)
                    && bare_word(&toks[v].token).as_deref() == Some("VALUES") {
                        let span = toks[d].span;
                        out.push(TokenWithSpan::new(Token::Whitespace(sqlparser::tokenizer::Whitespace::Space), span));
                        out.push(TokenWithSpan::new(Token::make_keyword("VALUES"), toks[v].span));
                        out.push(TokenWithSpan::new(Token::LParen, span));
                        out.push(TokenWithSpan::new(Token::make_keyword("DEFAULT"), span));
                        out.push(TokenWithSpan::new(Token::RParen, toks[v].span));
                        if let Some(last) = default_values_of_insert.last_mut() {
                            *last = true;
                        }
                        i = v + 1;
                        continue;
                    }
        // Optional column list, copied through.
        let mut j = i + 1;
        if let Some(lp) = k
            && matches!(toks[lp].token, Token::LParen) {
                let mut depth = 0usize;
                let mut close = None;
                let mut q = lp;
                while q < toks.len() {
                    match toks[q].token {
                        Token::LParen => depth += 1,
                        Token::RParen => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                close = Some(q);
                                break;
                            }
                        }
                        _ => {}
                    }
                    q += 1;
                }
                if let Some(c) = close {
                    out.extend(toks[j..=c].iter().cloned());
                    j = c + 1;
                    k = next_significant(&toks, j);
                }
            }
        if let Some(ov) = k
            && bare_word(&toks[ov].token).as_deref() == Some("OVERRIDING") {
                let kind_at = next_significant(&toks, ov + 1);
                let kind = match kind_at.and_then(|x| bare_word(&toks[x].token)).as_deref() {
                    Some("SYSTEM") => Some(crate::ir::stmt::Overriding::System),
                    Some("USER") => Some(crate::ir::stmt::Overriding::User),
                    _ => None,
                };
                let value_at = kind_at.and_then(|x| next_significant(&toks, x + 1));
                if let (Some(kind), Some(v)) = (kind, value_at)
                    && bare_word(&toks[v].token).as_deref() == Some("VALUE") {
                        if let Some(last) = overriding_of_insert.last_mut() {
                            *last = Some(kind);
                        }
                        j = v + 1;
                    }
            }
        i = j;
    }
    (out, overriding_of_insert.into_iter().zip(default_values_of_insert).collect())
}

/// The `OVERRIDING` of each `INSERT` action of the MERGE that starts at `merge_at` in `text`, in order: the
/// actions up to the end of that statement, a `;` or the parenthesis that closes around it. Empty if `text`
/// does not tokenize.
pub(crate) fn merge_insert_overriding(text: &str, merge_at: sqlparser::tokenizer::Location) -> MergeInsertForms {
    let Ok(toks) = Tokenizer::new(&PostgreSqlDialect {}, text).tokenize_with_location() else { return Vec::new() };
    let at = |t: &TokenWithSpan| (t.span.start.line, t.span.start.column);
    let start = (merge_at.line, merge_at.column);
    let mut depth = 0usize;
    let own: Vec<TokenWithSpan> = toks
        .into_iter()
        .skip_while(|t| at(t) < start)
        .take_while(|t| match t.token {
            Token::LParen => {
                depth += 1;
                true
            }
            Token::RParen => depth.checked_sub(1).map(|d| depth = d).is_some(),
            Token::SemiColon => depth > 0,
            _ => true,
        })
        .collect();
    merge_insert_forms(own).1
}

/// `OVERRIDING` clauses of data-modifying CTEs, keyed by where their `INSERT` keyword starts.
pub(crate) type CteOverriding = Vec<(sqlparser::tokenizer::Location, crate::ir::stmt::Overriding)>;

/// [`extract_insert_overriding`] for every `AS [[NOT] MATERIALIZED] (INSERT ...)`.
pub(super) fn extract_cte_overriding(toks: Vec<TokenWithSpan>, src: &SourceMap) -> Result<(Vec<TokenWithSpan>, CteOverriding)> {
    let mut found = Vec::new();
    let mut clauses: Vec<Range<usize>> = Vec::new();
    let mut at = next_significant(&toks, 0);
    let mut previous = None;
    while let Some(i) = at {
        if matches!(toks[i].token, Token::LParen) && matches!(previous.as_deref(), Some("AS" | "MATERIALIZED"))
            && let Some(body) = next_significant(&toks, i + 1)
                && let Some((clause, overriding)) = find_insert_overriding(&toks[body..], src)? {
                    found.push((toks[body].span.start, overriding));
                    clauses.push(body + clause.start..body + clause.end);
                }
        previous = bare_word(&toks[i].token);
        at = next_significant(&toks, i + 1);
    }
    Ok((remove_ranges(toks, &clauses), found))
}

/// `toks` without the tokens in `ranges`, which are ascending and disjoint.
pub(super) fn remove_ranges(mut toks: Vec<TokenWithSpan>, ranges: &[Range<usize>]) -> Vec<TokenWithSpan> {
    if !ranges.is_empty() {
        let mut ranges = ranges.iter().peekable();
        let mut i = 0;
        toks.retain(|_| {
            while ranges.next_if(|r| r.end <= i).is_some() {}
            let keep = !ranges.peek().is_some_and(|r| r.contains(&i));
            i += 1;
            keep
        });
    }
    toks
}

/// gram.y `insert_rest`: `INSERT INTO t [AS a] [(cols)] OVERRIDING {SYSTEM|USER} VALUE <select>`. sqlparser 0.63
/// has no such clause, so the three tokens are removed here and returned as an [`Overriding`](crate::ir::stmt::Overriding)
/// for the binder. `DEFAULT VALUES` takes no OVERRIDING clause (syntax error at `DEFAULT`). A chunk that is not an
/// INSERT, or has no clause directly after the target, comes back unchanged.
pub(super) fn extract_insert_overriding(
    toks: Vec<TokenWithSpan>,
    src: &SourceMap,
) -> Result<(Vec<TokenWithSpan>, Option<crate::ir::stmt::Overriding>)> {
    Ok(match find_insert_overriding(&toks, src)? {
        Some((clause, kind)) => (remove_ranges(toks, &[clause]), Some(kind)),
        None => (toks, None),
    })
}

/// Where the clause of the `INSERT` that starts `toks` is, and what it says.
pub(super) fn find_insert_overriding(
    toks: &[TokenWithSpan],
    src: &SourceMap,
) -> Result<Option<(Range<usize>, crate::ir::stmt::Overriding)>> {
    let Some(head) = next_significant(toks, 0) else { return Ok(None) };
    if bare_word(&toks[head].token).as_deref() != Some("INSERT") {
        return Ok(None);
    }
    let Some(into) = next_significant(toks, head + 1) else { return Ok(None) };
    if bare_word(&toks[into].token).as_deref() != Some("INTO") {
        return Ok(None);
    }
    // Target name: word (. word)*
    let mut k = next_significant(toks, into + 1);
    while let Some(i) = k {
        if !matches!(toks[i].token, Token::Word(_)) {
            return Ok(None);
        }
        k = next_significant(toks, i + 1);
        match k {
            Some(d) if matches!(toks[d].token, Token::Period) => k = next_significant(toks, d + 1),
            _ => break,
        }
    }
    // Optional `AS alias`.
    if let Some(i) = k
        && bare_word(&toks[i].token).as_deref() == Some("AS") {
            k = next_significant(toks, i + 1).and_then(|a| next_significant(toks, a + 1));
        }
    // Optional column list.
    if let Some(i) = k
        && matches!(toks[i].token, Token::LParen) {
            let first = next_significant(toks, i + 1);
            let query_start = first.is_some_and(|f| {
                matches!(bare_word(&toks[f].token).as_deref(), Some("SELECT" | "WITH" | "VALUES" | "TABLE"))
            });
            if query_start {
                return Ok(None);
            }
            let mut depth = 0usize;
            let mut j = i;
            let mut close = None;
            while j < toks.len() {
                match toks[j].token {
                    Token::LParen => depth += 1,
                    Token::RParen => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            close = Some(j);
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            k = close.and_then(|c| next_significant(toks, c + 1));
        }
    let Some(ov) = k else { return Ok(None) };
    if bare_word(&toks[ov].token).as_deref() != Some("OVERRIDING") {
        return Ok(None);
    }
    let kind_at = next_significant(toks, ov + 1);
    let kind = match kind_at.and_then(|i| bare_word(&toks[i].token)).as_deref() {
        Some("SYSTEM") => crate::ir::stmt::Overriding::System,
        Some("USER") => crate::ir::stmt::Overriding::User,
        _ => return Ok(None),
    };
    let Some(value_at) = kind_at.and_then(|i| next_significant(toks, i + 1)) else { return Ok(None) };
    if bare_word(&toks[value_at].token).as_deref() != Some("VALUE") {
        return Ok(None);
    }
    if let Some(after) = next_significant(toks, value_at + 1)
        && bare_word(&toks[after].token).as_deref() == Some("DEFAULT") {
            return Err(syntax_error::token_problem(&toks[after], src));
        }
    Ok(Some((ov..value_at + 1, kind)))
}

/// A leading `TABLE name` accepts no FROM-clause continuation (gram.y `TABLE relation_expr`): `WHERE`, `GROUP BY`,
/// `HAVING`, `WINDOW`, an alias, a join or a sample after the name is a syntax error at that token. The rewrite to
/// `SELECT * FROM name` would otherwise accept them.
pub(super) fn reject_table_command_clauses(toks: &[TokenWithSpan], src: &SourceMap) -> Result<()> {
    let Some(j) = next_significant(toks, 0) else { return Ok(()) };
    if bare_word(&toks[j].token).as_deref() != Some("TABLE") {
        return Ok(());
    }
    let mut k = next_significant(toks, j + 1);
    if let Some(i) = k
        && bare_word(&toks[i].token).as_deref() == Some("ONLY") {
            k = next_significant(toks, i + 1);
        }
    // Qualified name: word (. word)*
    while let Some(i) = k {
        if !matches!(toks[i].token, Token::Word(_)) {
            return Ok(());
        }
        k = next_significant(toks, i + 1);
        match k {
            Some(d) if matches!(toks[d].token, Token::Period) => k = next_significant(toks, d + 1),
            _ => break,
        }
    }
    if let Some(i) = k
        && matches!(toks[i].token, Token::Mul) {
            k = next_significant(toks, i + 1);
        }
    if let Some(i) = k {
        let bad = matches!(
            bare_word(&toks[i].token).as_deref(),
            Some(
                "WHERE" | "GROUP" | "HAVING" | "WINDOW" | "AS" | "JOIN" | "CROSS" | "NATURAL" | "INNER" | "LEFT" | "RIGHT"
                    | "FULL" | "TABLESAMPLE" | "USING" | "ON"
            )
        );
        if bad || matches!(toks[i].token, Token::Comma) {
            return Err(syntax_error::token_problem(&toks[i], src));
        }
    }
    Ok(())
}
