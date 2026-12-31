//! Source position lookup and frame `EXCLUDE` recovery for window specifications
//! (split from `window.rs`).
use crate::source::SourceMap;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Span, Token, Tokenizer};

use super::*;

/// Where a window specification sits in the query text. PG reports specification errors at the
/// specification's `(` (`WindowDef.location`, gram.y `window_specification`).
#[derive(Clone, Copy)]
pub(super) enum SpecSite {
    /// Inline `OVER (...)` of the window call whose name starts at this position.
    Over(Span),
    /// `WINDOW name AS (...)`, with the span of `name`.
    Def(Span),
}

/// Source positions of one specification's parts.
#[derive(Default)]
struct SpecPos {
    /// The opening `(`.
    spec: Option<u32>,
    /// First token of the start bound (the frame keyword's operand: keyword or offset expression).
    frame_start: Option<u32>,
    /// First token of the end bound of a `BETWEEN` frame.
    frame_end: Option<u32>,
}

fn is_word(tok: Option<&Token>, kw: &str) -> bool {
    matches!(tok, Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(kw))
}

/// Index of the `(` that opens the specification of `site`.
fn spec_open_index(toks: &[(&Token, Option<u32>)], src: &SourceMap, site: SpecSite) -> Option<usize> {
    match site {
        SpecSite::Over(call) => {
            let call = src.pos_of_span(call)?;
            let from = toks.iter().position(|(_, p)| *p == Some(call))?;
            // The call's own parentheses and FILTER come first; the first OVER outside them owns the spec.
            let mut depth = 0i32;
            for i in from..toks.len() {
                match toks[i].0 {
                    Token::LParen => depth += 1,
                    Token::RParen => depth -= 1,
                    Token::Word(_) if depth == 0 && is_word(Some(toks[i].0), "OVER") => {
                        return if matches!(toks.get(i + 1).map(|t| t.0), Some(Token::LParen)) { Some(i + 1) } else { None };
                    }
                    _ => {}
                }
            }
            None
        }
        SpecSite::Def(name) => {
            let name = src.pos_of_span(name)?;
            let name_idx = toks.iter().position(|(_, p)| *p == Some(name))?;
            (name_idx + 1..toks.len()).find(|&i| matches!(toks[i].0, Token::LParen))
        }
    }
}

/// Source positions of a specification's `(` and frame bounds. The AST keeps no spans for
/// `WindowSpec` or frame bounds, so the query text is tokenized again. Runs only to format errors.
fn spec_pos(b: &Binder, site: SpecSite) -> SpecPos {
    let dialect = PostgreSqlDialect {};
    let Ok(tokens) = Tokenizer::new(&dialect, b.src.text()).tokenize_with_location() else {
        return SpecPos::default();
    };
    let toks: Vec<(&Token, Option<u32>)> = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .map(|t| (&t.token, b.src.pos_of_span(t.span)))
        .collect();
    let Some(open) = spec_open_index(&toks, b.src, site) else {
        return SpecPos::default();
    };
    let mut out = SpecPos { spec: toks[open].1, ..SpecPos::default() };
    // Frame keyword at depth 1 of the specification: the start bound follows it (after BETWEEN when
    // present); the end bound follows the AND at depth 1.
    let mut depth = 0i32;
    for i in open..toks.len() {
        match toks[i].0 {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Word(w) if depth == 1 && w.quote_style.is_none() && matches!(w.value.to_ascii_uppercase().as_str(), "ROWS" | "RANGE" | "GROUPS") => {
                let mut start = i + 1;
                if is_word(toks.get(start).map(|t| t.0), "BETWEEN") {
                    start += 1;
                    let mut d = 1i32;
                    for j in start..toks.len() {
                        match toks[j].0 {
                            Token::LParen => d += 1,
                            Token::RParen => d -= 1,
                            Token::Word(_) if d == 1 && is_word(Some(toks[j].0), "AND") => {
                                out.frame_end = toks.get(j + 1).and_then(|t| t.1);
                                break;
                            }
                            _ => {}
                        }
                        if d == 0 {
                            break;
                        }
                    }
                }
                out.frame_start = toks.get(start).and_then(|t| t.1);
                return out;
            }
            _ => {}
        }
        if depth == 0 && i > open {
            break;
        }
    }
    out
}

/// The `EXCLUDE` clause of the specification at `site` (removed from the token stream before
/// sqlparser runs, see `parser::strip_frame_exclusion`; read back from the query text here).
pub(super) fn frame_exclusion(b: &Binder, site: SpecSite) -> FrameExclusion {
    // A view's definition is parsed from its stored text, which is what its spans point into.
    let src = b.stored_src.as_deref().unwrap_or(b.src);
    if !src.text().to_ascii_lowercase().contains("exclude") {
        return FrameExclusion::NoOthers;
    }
    let dialect = PostgreSqlDialect {};
    let Ok(tokens) = Tokenizer::new(&dialect, src.text()).tokenize_with_location() else {
        return FrameExclusion::NoOthers;
    };
    let toks: Vec<(&Token, Option<u32>)> = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .map(|t| (&t.token, src.pos_of_span(t.span)))
        .collect();
    let Some(open) = spec_open_index(&toks, src, site) else {
        return FrameExclusion::NoOthers;
    };
    let sig: Vec<&Token> = toks[open..].iter().map(|(t, _)| *t).filter(|t| !matches!(t, Token::Whitespace(_))).collect();
    let mut depth = 0i32;
    for k in 0..sig.len() {
        match sig[k] {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Token::Word(_) if depth == 1 && is_word(Some(sig[k]), "EXCLUDE") => {
                let w = |n: usize| sig.get(k + n).copied();
                return if is_word(w(1), "CURRENT") {
                    FrameExclusion::CurrentRow
                } else if is_word(w(1), "GROUP") {
                    FrameExclusion::Group
                } else if is_word(w(1), "TIES") {
                    FrameExclusion::Ties
                } else {
                    FrameExclusion::NoOthers
                };
            }
            _ => {}
        }
    }
    FrameExclusion::NoOthers
}

/// Specification-level error (42P20 unless given), placed at the specification's `(`.
pub(super) fn spec_err(b: &Binder, site: SpecSite, state: SqlState, msg: impl Into<String>) -> PgError {
    werr(state, msg, spec_pos(b, site).spec)
}

/// Frame-shape error placed at the frame bound it concerns (gram.y reports at `@1`, `@2` or `@4`).
pub(super) fn frame_err(b: &Binder, site: SpecSite, e: PgError) -> PgError {
    let at_start = e.message.starts_with("frame start cannot") || e.message.ends_with("cannot end with current row");
    let p = spec_pos(b, site);
    diag::with_position(e, if at_start { p.frame_start } else { p.frame_end })
}
