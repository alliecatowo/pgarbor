//! Unicode functions: `normalize`, `is_normalized`, `unicode_assigned` and `casefold`.

use pgarbor_common::{PgError, Result, SqlState};
use unicode_normalization::UnicodeNormalization;

use super::collate::TextOrder;
use super::locale::Ctype;
use pgarbor_pgdata::unicode_data::{ASSIGNED, CASEFOLD_EXCEPTIONS};
use crate::context::FuncCtx;
use crate::datum::Datum;

#[derive(Clone, Copy)]
enum Form {
    Nfc,
    Nfd,
    Nfkc,
    Nfkd,
}

fn text(args: &[Datum], i: usize) -> Result<&str> {
    match args.get(i) {
        Some(Datum::Text(s)) => Ok(s),
        _ => Err(PgError::internal("unicode function expects a text argument")),
    }
}

fn form(name: &str) -> Result<Form> {
    [("NFC", Form::Nfc), ("NFD", Form::Nfd), ("NFKC", Form::Nfkc), ("NFKD", Form::Nfkd)]
        .into_iter()
        .find(|(n, _)| name.eq_ignore_ascii_case(n))
        .map(|(_, f)| f)
        .ok_or_else(|| {
            PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid normalization form: {name}"))
        })
}

fn is_assigned(c: char) -> bool {
    let u = u32::from(c);
    let i = ASSIGNED.partition_point(|&(_, last)| last < u);
    ASSIGNED.get(i).is_some_and(|&(first, _)| first <= u)
}

/// Normalize the runs of assigned characters; an unassigned code point has no decomposition,
/// combining class 0 and composes with nothing, so it passes through and ends a run.
fn normalize_str(s: &str, form: Form) -> String {
    if s.is_ascii() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    for piece in s.split_inclusive(|c: char| !is_assigned(c)) {
        let (run, tail) = match piece.chars().next_back() {
            Some(c) if !is_assigned(c) => piece.split_at(piece.len() - c.len_utf8()),
            _ => (piece, ""),
        };
        match form {
            Form::Nfc => out.extend(run.nfc()),
            Form::Nfd => out.extend(run.nfd()),
            Form::Nfkc => out.extend(run.nfkc()),
            Form::Nfkd => out.extend(run.nfkd()),
        }
        out.push_str(tail);
    }
    out
}

/// Error for `what` in a database whose encoding is not UTF8.
fn require_utf8(ctx: &FuncCtx, what: &str, state: SqlState) -> Result<()> {
    if ctx.env.database_text().encoding == super::encoding::UTF8 {
        return Ok(());
    }
    Err(PgError::new(state, format!("Unicode {what} can only be performed if server encoding is UTF8")))
}

pub(super) fn normalize(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    require_utf8(ctx, "normalization", SqlState::SYNTAX_ERROR)?;
    Ok(Datum::Text(normalize_str(text(args, 0)?, form(text(args, 1)?)?)))
}

pub(super) fn is_normalized(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    require_utf8(ctx, "normalization", SqlState::SYNTAX_ERROR)?;
    let s = text(args, 0)?;
    Ok(Datum::Bool(normalize_str(s, form(text(args, 1)?)?) == s))
}

pub(super) fn assigned(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    require_utf8(ctx, "categorization", SqlState::INTERNAL_ERROR)?;
    Ok(Datum::Bool(text(args, 0)?.chars().all(is_assigned)))
}

/// Simple case folding, as the builtin C.UTF-8 provider does it.
fn fold(c: char) -> char {
    match CASEFOLD_EXCEPTIONS.binary_search_by_key(&u32::from(c), |&(from, _)| from) {
        Ok(i) => CASEFOLD_EXCEPTIONS.get(i).and_then(|&(_, to)| char::from_u32(to)).unwrap_or(c),
        Err(_) => super::funcs::simple_lower(c),
    }
}

pub(super) fn casefold(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    require_utf8(ctx, "case folding", SqlState::SYNTAX_ERROR)?;
    super::funcs::check_case_collation(ctx.collation, "lower")?;
    let s = text(args, 0)?;
    Ok(Datum::Text(match (ctx.env.text_order(), ctx.ctype()) {
        (TextOrder::Icu(c), _) => c.fold(s, fold),
        (_, Ctype::Ascii) => s.to_ascii_lowercase(),
        (_, Ctype::Unicode) => s.chars().map(fold).collect(),
        (_, Ctype::UnicodeFull) => super::collate::full_fold(s, fold),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_around_unassigned_code_points() {
        assert_eq!(normalize_str("a\u{308}\u{378}a\u{308}", Form::Nfc), "\u{e4}\u{378}\u{e4}");
        assert_eq!(normalize_str("\u{378}\u{308}", Form::Nfc), "\u{378}\u{308}");
        assert_eq!(normalize_str("\u{FB01}", Form::Nfkd), "fi");
    }

    #[test]
    fn folds_beyond_lowercase() {
        assert_eq!("\u{3a3}\u{3c2}\u{1e9e}".chars().map(fold).collect::<String>(), "\u{3c3}\u{3c3}\u{df}");
    }
}
