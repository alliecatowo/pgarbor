//! CTE `SEARCH` and `CYCLE` clause parsing and `AexprConst` allowlist helpers.

use super::{Tok, TokKind};

fn skip_cte_col_list_to_set(tokens: &[Tok], mut i: usize) -> Option<usize> {
    let mut saw_col = false;
    let mut expect_col = true;
    while i < tokens.len() {
        if tokens[i].kind == TokKind::Semi {
            break;
        }
        if expect_col {
            if tokens[i].ident_lower().is_some() {
                saw_col = true;
                expect_col = false;
                i += 1;
                continue;
            }
            break;
        }
        if tokens[i].kind == TokKind::Comma {
            expect_col = true;
            i += 1;
            continue;
        }
        if saw_col && tokens[i].is_kw("SET") {
            return tokens.get(i + 1).and_then(Tok::ident_lower).map(|_| i + 2);
        }
        break;
    }
    None
}

const MAX_CYCLE_CONST_DEPTH: usize = 16;

fn is_digit_tok(t: &Tok) -> bool {
    matches!(t.kind, TokKind::Other(c) if c.is_ascii_digit())
}

fn is_other_char(t: &Tok, ch: char) -> bool {
    matches!(t.kind, TokKind::Other(c) if c == ch)
}

fn is_disallowed_cycle_kw(w: &str) -> bool {
    matches!(
        w,
        "SELECT" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "WITH"
            | "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "COPY" | "LOCK"
            | "GRANT" | "REVOKE" | "EXPLAIN" | "DO" | "CALL" | "PREPARE"
            | "EXECUTE" | "SET" | "RESET" | "DISCARD" | "VACUUM" | "ANALYZE"
            | "ANALYSE" | "REFRESH" | "SECURITY" | "REASSIGN" | "IMPORT"
            | "LOAD" | "CHECKPOINT" | "COMMENT" | "RENAME" | "REINDEX"
            | "CLUSTER" | "FROM" | "WHERE" | "INTO" | "RETURNING" | "VALUES"
            | "SEARCH" | "CYCLE" | "DEFAULT" | "USING" | "UNION" | "INTERSECT"
            | "EXCEPT"
    )
}

fn is_radix_body(s: &str, valid_digit: impl Fn(u8) -> bool) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut k = 0;
    let mut saw_digit = false;
    while k < bytes.len() {
        if bytes[k] == b'_' {
            k += 1;
            if k >= bytes.len() || !valid_digit(bytes[k]) {
                return false;
            }
            saw_digit = true;
            k += 1;
        } else if valid_digit(bytes[k]) {
            saw_digit = true;
            k += 1;
        } else {
            return false;
        }
    }
    saw_digit
}

fn is_dec_body(s: &str, allow_leading_underscore: bool) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut k = usize::from(allow_leading_underscore && bytes[0] == b'_');
    let mut saw_digit = false;
    let mut prev_underscore = false;
    while k < bytes.len() {
        let b = bytes[k];
        if b.is_ascii_digit() {
            saw_digit = true;
            prev_underscore = false;
            k += 1;
        } else if b == b'_' && saw_digit && !prev_underscore {
            prev_underscore = true;
            k += 1;
        } else {
            return false;
        }
    }
    saw_digit && !prev_underscore
}

/// Consume adjacent decimal digits with optional PG16+ underscores (`digit(_?digit)*`).
/// Returns `(next_index, saw_digit, exponent_tail_if_E_word_consumed)`.
fn consume_dec_run(tokens: &[Tok], mut i: usize) -> Option<(usize, bool, Option<String>)> {
    let mut saw_digit = false;
    let mut prev_end: Option<usize> = None;
    while let Some(t) = tokens.get(i) {
        if prev_end.is_some_and(|pe| pe != t.start) {
            break;
        }
        if is_digit_tok(t) {
            saw_digit = true;
            prev_end = Some(t.end);
            i += 1;
        } else {
            break;
        }
    }
    if let Some(t) = tokens.get(i)
        && prev_end.is_some_and(|pe| pe == t.start)
        && let TokKind::Word(w) = &t.kind
    {
        if let Some((before, after)) = w.split_once('E') {
            if !before.is_empty() && (!saw_digit || !is_dec_body(before, true)) {
                return None;
            }
            return Some((i + 1, saw_digit, Some(after.to_string())));
        } else if w.starts_with('_') {
            if !saw_digit || !is_dec_body(w, true) {
                return None;
            }
            return Some((i + 1, true, None));
        }
    }
    Some((i, saw_digit, None))
}

fn parse_cycle_number(tokens: &[Tok], mut i: usize) -> Option<usize> {
    if tokens.get(i).is_some_and(|t| is_other_char(t, '+') || is_other_char(t, '-')) {
        i += 1;
    }
    // PG16+ hex/octal/binary integer literals: 0x..., 0o..., 0b...
    if tokens.get(i).is_some_and(|t| is_other_char(t, '0'))
        && let Some(next) = tokens.get(i + 1)
        && tokens[i].end == next.start
        && let TokKind::Word(w) = &next.kind
    {
        let base_ok = match w.as_bytes().first().copied() {
            Some(b'X') => Some(is_radix_body(&w[1..], |b| b.is_ascii_hexdigit())),
            Some(b'O') => Some(is_radix_body(&w[1..], |b| matches!(b, b'0'..=b'7'))),
            Some(b'B') => Some(is_radix_body(&w[1..], |b| matches!(b, b'0' | b'1'))),
            _ => None,
        };
        if let Some(ok) = base_ok {
            return ok.then_some(i + 2);
        }
    }
    let (next_i, mut saw_digit, mut exp_tail) = consume_dec_run(tokens, i)?;
    i = next_i;
    if exp_tail.is_none()
        && tokens.get(i).is_some_and(|t| t.kind == TokKind::Dot)
        && (i == 0 || !saw_digit || tokens[i - 1].end == tokens[i].start)
    {
        let dot_end = tokens[i].end;
        let next_adj = tokens.get(i + 1).is_some_and(|t| t.start == dot_end);
        i += 1;
        if next_adj {
            if let Some(TokKind::Word(w)) = tokens.get(i).map(|t| &t.kind)
                && let Some(after) = w.strip_prefix('E')
            {
                if !saw_digit {
                    return None;
                }
                i += 1;
                exp_tail = Some(after.to_string());
            } else {
                let (frac_i, frac_digit, frac_exp) = consume_dec_run(tokens, i)?;
                saw_digit |= frac_digit;
                i = frac_i;
                exp_tail = frac_exp;
            }
        }
    }
    if !saw_digit {
        return None;
    }
    if let Some(after_e) = exp_tail {
        if after_e.is_empty() {
            let e_end = tokens[i - 1].end;
            if !tokens.get(i).is_some_and(|t| t.start == e_end) {
                return None;
            }
            if tokens.get(i).is_some_and(|t| is_other_char(t, '+') || is_other_char(t, '-')) {
                let sign_end = tokens[i].end;
                i += 1;
                if !tokens.get(i).is_some_and(|t| t.start == sign_end) {
                    return None;
                }
            }
            let (exp_i, exp_digit, more_exp) = consume_dec_run(tokens, i)?;
            if !exp_digit || more_exp.is_some() {
                return None;
            }
            i = exp_i;
        } else if !is_dec_body(&after_e, false) {
            return None;
        }
    }
    Some(i)
}

fn skip_cycle_typmod(tokens: &[Tok], i: usize) -> Option<usize> {
    if !tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
        return None;
    }
    let mut j = i + 1;
    let mut saw_digit = false;
    while j < tokens.len() && tokens[j].kind != TokKind::RParen {
        if is_digit_tok(&tokens[j]) {
            saw_digit = true;
            j += 1;
        } else if tokens[j].kind == TokKind::Comma && saw_digit {
            j += 1;
        } else {
            return None;
        }
    }
    if !saw_digit || !tokens.get(j).is_some_and(|t| t.kind == TokKind::RParen) {
        return None;
    }
    Some(j + 1)
}

fn skip_cycle_interval_qualifier(tokens: &[Tok], i: usize) -> Option<usize> {
    let w = match tokens.get(i).map(|t| &t.kind) {
        Some(TokKind::Word(w)) => w.as_str(),
        _ => return None,
    };
    let parse_second = |idx: usize| -> Option<usize> {
        if !tokens.get(idx).is_some_and(|t| t.is_kw("SECOND")) {
            return None;
        }
        if tokens.get(idx + 1).is_some_and(|t| t.kind == TokKind::LParen) {
            skip_cycle_typmod(tokens, idx + 1)
        } else {
            Some(idx + 1)
        }
    };
    match w {
        "YEAR" => {
            if tokens.get(i + 1).is_some_and(|t| t.is_kw("TO")) {
                tokens.get(i + 2).is_some_and(|t| t.is_kw("MONTH")).then_some(i + 3)
            } else {
                Some(i + 1)
            }
        }
        "MONTH" => Some(i + 1),
        "DAY" => {
            if tokens.get(i + 1).is_some_and(|t| t.is_kw("TO")) {
                if tokens.get(i + 2).is_some_and(|t| t.is_kw("HOUR") || t.is_kw("MINUTE")) {
                    Some(i + 3)
                } else {
                    parse_second(i + 2)
                }
            } else {
                Some(i + 1)
            }
        }
        "HOUR" => {
            if tokens.get(i + 1).is_some_and(|t| t.is_kw("TO")) {
                if tokens.get(i + 2).is_some_and(|t| t.is_kw("MINUTE")) {
                    Some(i + 3)
                } else {
                    parse_second(i + 2)
                }
            } else {
                Some(i + 1)
            }
        }
        "MINUTE" => {
            if tokens.get(i + 1).is_some_and(|t| t.is_kw("TO")) {
                parse_second(i + 2)
            } else {
                Some(i + 1)
            }
        }
        "SECOND" => parse_second(i),
        _ => None,
    }
}

fn parse_cycle_type_name(tokens: &[Tok], mut i: usize) -> Option<usize> {
    match &tokens.get(i)?.kind {
        TokKind::Word(w) if !is_disallowed_cycle_kw(w) => {}
        TokKind::Ident(_) => {}
        _ => return None,
    }
    i += 1;
    while tokens.get(i).is_some_and(|t| t.kind == TokKind::Dot) {
        match &tokens.get(i + 1)?.kind {
            TokKind::Word(w) if !is_disallowed_cycle_kw(w) => {}
            TokKind::Ident(_) => {}
            _ => return None,
        }
        i += 2;
    }
    let is_interval = tokens.get(i - 1).is_some_and(|t| t.is_kw("INTERVAL"));
    let mut saw_typmod = false;
    if tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
        i = skip_cycle_typmod(tokens, i)?;
        saw_typmod = true;
    }
    while let Some(TokKind::Word(w)) = tokens.get(i).map(|t| &t.kind) {
        if matches!(w.as_str(), "PRECISION" | "VARYING" | "CHARACTER" | "CHAR" | "INT" | "INTEGER" | "DOUBLE") {
            i += 1;
        } else if matches!(w.as_str(), "WITH" | "WITHOUT")
            && tokens.get(i + 1).is_some_and(|t| t.is_kw("TIME"))
            && tokens.get(i + 2).is_some_and(|t| t.is_kw("ZONE"))
        {
            i += 3;
        } else {
            break;
        }
    }
    if !saw_typmod
        && is_interval
        && let Some(after) = skip_cycle_interval_qualifier(tokens, i)
    {
        i = after;
        saw_typmod = true;
    }
    if !saw_typmod && tokens.get(i).is_some_and(|t| t.kind == TokKind::LParen) {
        i = skip_cycle_typmod(tokens, i)?;
    }
    while tokens.get(i).is_some_and(|t| is_other_char(t, '[')) {
        let mut j = i + 1;
        while tokens.get(j).is_some_and(is_digit_tok) {
            j += 1;
        }
        if !tokens.get(j).is_some_and(|t| is_other_char(t, ']')) {
            return None;
        }
        i = j + 1;
    }
    Some(i)
}

fn parse_cycle_array_body(tokens: &[Tok], i: usize, depth: usize) -> Option<usize> {
    if depth >= MAX_CYCLE_CONST_DEPTH || !tokens.get(i).is_some_and(|t| is_other_char(t, '[')) {
        return None;
    }
    let mut j = i + 1;
    if !tokens.get(j).is_some_and(|t| is_other_char(t, ']')) {
        loop {
            j = if tokens.get(j).is_some_and(|t| is_other_char(t, '[')) {
                parse_cycle_array_body(tokens, j, depth + 1)?
            } else {
                parse_cycle_const_expr(tokens, j, depth + 1)?
            };
            if tokens.get(j).is_some_and(|t| t.kind == TokKind::Comma) {
                j += 1;
                continue;
            }
            break;
        }
    }
    if !tokens.get(j).is_some_and(|t| is_other_char(t, ']')) {
        return None;
    }
    Some(j + 1)
}

fn cycle_const_binop_end(tokens: &[Tok], i: usize) -> Option<usize> {
    match tokens.get(i)?.kind {
        TokKind::Other('+') | TokKind::Other('-') | TokKind::Other('*') | TokKind::Other('/') | TokKind::Other('%') => Some(i + 1),
        TokKind::Other('|') if tokens.get(i + 1).is_some_and(|t| is_other_char(t, '|')) => Some(i + 2),
        _ => None,
    }
}

fn parse_cycle_const_expr(tokens: &[Tok], i: usize, depth: usize) -> Option<usize> {
    if depth > MAX_CYCLE_CONST_DEPTH {
        return None;
    }
    let tok = tokens.get(i)?;
    let mut cur = match &tok.kind {
        TokKind::StringLit(_) | TokKind::EscStringLit => i + 1,
        TokKind::Word(w) if matches!(w.as_str(), "NULL" | "TRUE" | "FALSE") => i + 1,
        TokKind::Word(w) if w == "ARRAY" && tokens.get(i + 1).is_some_and(|t| is_other_char(t, '[')) => {
            parse_cycle_array_body(tokens, i + 1, depth)?
        }
        TokKind::Word(w) if !is_disallowed_cycle_kw(w) => {
            let after_type = parse_cycle_type_name(tokens, i)?;
            if !tokens.get(after_type).is_some_and(|t| matches!(t.kind, TokKind::StringLit(_) | TokKind::EscStringLit)) {
                return None;
            }
            let mut end = after_type + 1;
            if w == "INTERVAL"
                && after_type == i + 1
                && let Some(after_qual) = skip_cycle_interval_qualifier(tokens, end)
            {
                end = after_qual;
            }
            end
        }
        TokKind::Ident(_) => {
            let after_type = parse_cycle_type_name(tokens, i)?;
            if !tokens.get(after_type).is_some_and(|t| matches!(t.kind, TokKind::StringLit(_) | TokKind::EscStringLit)) {
                return None;
            }
            after_type + 1
        }
        TokKind::LParen => {
            if depth == MAX_CYCLE_CONST_DEPTH {
                return None;
            }
            let mut j = parse_cycle_const_expr(tokens, i + 1, depth + 1)?;
            while let Some(after_op) = cycle_const_binop_end(tokens, j) {
                j = parse_cycle_const_expr(tokens, after_op, depth + 1)?;
            }
            if !tokens.get(j).is_some_and(|t| t.kind == TokKind::RParen) {
                return None;
            }
            j + 1
        }
        TokKind::Other('+') | TokKind::Other('-') if tokens.get(i + 1).is_some_and(|t| t.kind == TokKind::LParen) => {
            if depth == MAX_CYCLE_CONST_DEPTH {
                return None;
            }
            let mut j = parse_cycle_const_expr(tokens, i + 2, depth + 1)?;
            while let Some(after_op) = cycle_const_binop_end(tokens, j) {
                j = parse_cycle_const_expr(tokens, after_op, depth + 1)?;
            }
            if !tokens.get(j).is_some_and(|t| t.kind == TokKind::RParen) {
                return None;
            }
            j + 1
        }
        TokKind::Other('+') | TokKind::Other('-') | TokKind::Dot => parse_cycle_number(tokens, i)?,
        TokKind::Other(c) if c.is_ascii_digit() => parse_cycle_number(tokens, i)?,
        _ => return None,
    };
    while tokens.get(cur).is_some_and(|t| is_other_char(t, ':'))
        && tokens.get(cur + 1).is_some_and(|t| is_other_char(t, ':'))
    {
        cur = parse_cycle_type_name(tokens, cur + 2)?;
    }
    Some(cur)
}

/// Skip one PostgreSQL `AexprConst` expression inside `CYCLE ... TO <expr> DEFAULT <expr>`.
/// Uses an allowlist and fails closed (returns `None`) on unsupported or DML/DDL/opaque forms.
fn skip_cycle_const_expr(tokens: &[Tok], i: usize) -> Option<usize> {
    parse_cycle_const_expr(tokens, i, 0)
}

pub(super) fn skip_cte_search_and_cycle(tokens: &[Tok], mut i: usize) -> usize {
    // PG 18.7 gram.y:
    //   SEARCH {BREADTH|DEPTH} FIRST BY col [, ...] SET col
    //   CYCLE col [, ...] SET col [TO const DEFAULT const] USING col
    if tokens.get(i).is_some_and(|t| t.is_kw("SEARCH")) {
        let saved = i;
        if !tokens.get(i + 1).is_some_and(|t| t.is_kw("BREADTH") || t.is_kw("DEPTH"))
            || !tokens.get(i + 2).is_some_and(|t| t.is_kw("FIRST"))
            || !tokens.get(i + 3).is_some_and(|t| t.is_kw("BY"))
        {
            return saved;
        }
        match skip_cte_col_list_to_set(tokens, i + 4) {
            Some(next) => i = next,
            None => return saved,
        }
    }
    if tokens.get(i).is_some_and(|t| t.is_kw("CYCLE")) {
        let saved = i;
        match skip_cte_col_list_to_set(tokens, i + 1) {
            Some(next) => i = next,
            None => return saved,
        }
        if tokens.get(i).is_some_and(|t| t.is_kw("TO")) {
            let Some(after_to) = skip_cycle_const_expr(tokens, i + 1) else {
                return saved;
            };
            if !tokens.get(after_to).is_some_and(|t| t.is_kw("DEFAULT")) {
                return saved;
            }
            let Some(after_default) = skip_cycle_const_expr(tokens, after_to + 1) else {
                return saved;
            };
            i = after_default;
        }
        if tokens.get(i).is_some_and(|t| t.is_kw("USING"))
            && tokens.get(i + 1).and_then(Tok::ident_lower).is_some()
        {
            i += 2;
        } else {
            return saved;
        }
    }
    i
}
