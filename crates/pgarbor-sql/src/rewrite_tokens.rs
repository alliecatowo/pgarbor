//! Token-level lexing and common rewrite rules for stored expressions and view queries.

use pgarbor_catalog::ddl::spec::NameChange;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{PgError, Result};
use pgarbor_types::text::format::quote_identifier;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use super::{namespace_name, qualified, qualifier_is, relation_name, schema_name_of_relation};
use crate::source::SourceMap;

// ---------------------------------------------------------------------------------------------
// Lexing: tokens with byte offsets, so unchanged text is copied byte-for-byte
// ---------------------------------------------------------------------------------------------

pub(super) struct Lexed<'t> {
    text: &'t str,
    toks: Vec<TokenWithSpan>,
    /// Byte offset of each token in `text`.
    starts: Vec<usize>,
}

pub(super) fn lex(text: &str) -> Result<Lexed<'_>> {
    let dialect = PostgreSqlDialect {};
    let mut tokenizer = Tokenizer::new(&dialect, text);
    let toks = tokenizer
        .tokenize_with_location()
        .map_err(|e| PgError::internal(format!("could not parse stored expression \"{text}\": {e:?}")))?;
    let map = SourceMap::new(text);
    let mut starts = Vec::with_capacity(toks.len());
    for t in &toks {
        let off = if matches!(t.token, Token::EOF) {
            text.len()
        } else {
            map.byte_offset(t.span.start)
                .ok_or_else(|| PgError::internal(format!("could not locate a token of \"{text}\"")))?
        };
        starts.push(off);
    }
    Ok(Lexed { text, toks, starts })
}

impl<'t> Lexed<'t> {
    /// No replacements.
    pub(super) fn blank(&self) -> Vec<Option<String>> {
        vec![None; self.toks.len()]
    }

    /// Significant tokens (not whitespace or comments, not EOF) as (token index, token).
    pub(super) fn significant(&self) -> Vec<(usize, &Token)> {
        self.toks
            .iter()
            .enumerate()
            .filter(|(_, t)| !matches!(t.token, Token::Whitespace(_) | Token::EOF))
            .map(|(i, t)| (i, &t.token))
            .collect()
    }

    /// Re-emit the text, replacing the tokens with a `Some` replacement.
    pub(super) fn render(&self, repl: &[Option<String>]) -> Result<String> {
        let mut out = String::with_capacity(self.text.len() + 16);
        for (i, r) in repl.iter().enumerate() {
            match r {
                Some(s) => out.push_str(s),
                None => {
                    let start = self.starts.get(i).copied().unwrap_or(self.text.len());
                    let end = self.starts.get(i + 1).copied().unwrap_or(self.text.len());
                    let piece = self
                        .text
                        .get(start..end)
                        .ok_or_else(|| PgError::internal("could not rewrite a stored expression"))?;
                    out.push_str(piece);
                }
            }
        }
        Ok(out)
    }
}

type Sig<'a> = [(usize, &'a Token)];

pub(super) fn at<'a>(sig: &Sig<'a>, k: usize) -> Option<&'a Token> {
    sig.get(k).map(|p| p.1)
}

fn before<'a>(sig: &Sig<'a>, j: usize) -> Option<&'a Token> {
    j.checked_sub(1).and_then(|k| at(sig, k))
}

/// (value, quoted) of a word token.
pub(super) fn word_of(t: Option<&Token>) -> Option<(&str, bool)> {
    match t {
        Some(Token::Word(w)) => Some((w.value.as_str(), w.quote_style.is_some())),
        _ => None,
    }
}

/// An unquoted keyword from `list`.
fn is_kw(t: Option<&Token>, list: &[&str]) -> bool {
    match word_of(t) {
        Some((v, false)) => list.iter().any(|k| v.eq_ignore_ascii_case(k)),
        _ => false,
    }
}

/// A word equal to the identifier `name`.
fn name_is(t: Option<&Token>, name: &str) -> bool {
    matches!(word_of(t), Some((v, _)) if v == name)
}

/// `'text'` with the value's quotes doubled.
fn sql_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

// ---------------------------------------------------------------------------------------------
// Common rules: regclass literals, type names, schema qualifiers, function names
// ---------------------------------------------------------------------------------------------

/// Rules that apply to expressions and view queries alike. `regclass` maps the text of a
/// `'...'::regclass` literal to its new text (`None` = unchanged).
pub(super) fn apply_common_rules(
    sig: &Sig<'_>,
    change: &NameChange,
    regclass: &dyn Fn(&str) -> Result<Option<String>>,
    repl: &mut [Option<String>],
) -> Result<()> {
    for j in 0..sig.len() {
        let (idx, tok) = sig[j];
        match tok {
            Token::SingleQuotedString(s) => {
                let cast_to_regclass = matches!(at(sig, j + 1), Some(Token::DoubleColon))
                    && is_kw(at(sig, j + 2), &["regclass"]);
                if cast_to_regclass
                    && let Some(value) = regclass(s.as_str())? {
                        repl[idx] = Some(sql_literal(&value));
                    }
                if let NameChange::RegObject { regtype, old_schema, old, new_schema, new } = change
                    && matches!(at(sig, j + 1), Some(Token::DoubleColon)) && is_kw(at(sig, j + 2), &[regtype])
                        && let Some(value) = reg_object_value(s, [old_schema, old, new_schema, new])? {
                            repl[idx] = Some(sql_literal(&value));
                        }
            }
            Token::Word(_) => match change {
                NameChange::Schema { old, new, .. } => {
                    let qualifier = matches!(at(sig, j + 1), Some(Token::Period))
                        && !matches!(before(sig, j), Some(Token::Period));
                    if name_is(Some(tok), old) && qualifier {
                        repl[idx] = Some(quote_identifier(new)?);
                    }
                }
                NameChange::Type { old_schema, old, new_schema, new, .. } => {
                    if name_is(Some(tok), old) && type_name_position(sig, j) {
                        let found = |k: usize| type_name_position(sig, k);
                        rename_object(sig, j, [old_schema, old, new_schema, new], &found, repl)?;
                    }
                }
                NameChange::Function { old_schema, old, new_schema, new, .. } => {
                    let call = |k: usize| {
                        matches!(at(sig, k + 1), Some(Token::LParen))
                            && !matches!(before(sig, k), Some(Token::DoubleColon))
                    };
                    if name_is(Some(tok), old) && call(j) {
                        rename_object(sig, j, [old_schema, old, new_schema, new], &call, repl)?;
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    Ok(())
}

/// The schema written before the name at `j`, with its sig index.
fn qualifier_of<'a>(sig: &Sig<'a>, j: usize) -> Option<(usize, &'a str)> {
    if !matches!(before(sig, j), Some(Token::Period)) {
        return None;
    }
    let k = j.checked_sub(2)?;
    word_of(at(sig, k)).map(|(v, _)| (k, v))
}

/// Rewrite the reference at `j` to the object that moved from `old_schema.old` to `new_schema.new`.
/// `position` says whether a name sits where such an object is written. Another schema's object of
/// the same name is left alone: a different qualifier is one, and so is an unqualified name when the
/// text also spells the changed object with its schema (one text prints one object one way).
fn rename_object(
    sig: &Sig<'_>,
    j: usize,
    [old_schema, old, new_schema, new]: [&String; 4],
    position: &dyn Fn(usize) -> bool,
    repl: &mut [Option<String>],
) -> Result<()> {
    let Some(&(idx, _)) = sig.get(j) else { return Ok(()) };
    match qualifier_of(sig, j) {
        Some((k, schema)) => {
            if schema == old_schema.as_str() {
                repl[idx] = Some(quote_identifier(new)?);
                if old_schema != new_schema
                    && let Some(&(schema_idx, _)) = sig.get(k) {
                        repl[schema_idx] = Some(quote_identifier(new_schema)?);
                    }
            }
        }
        None => {
            let spelled_qualified = (0..sig.len()).any(|k| {
                name_is(at(sig, k), old)
                    && position(k)
                    && qualifier_of(sig, k).is_some_and(|(_, q)| q == old_schema.as_str())
            });
            if spelled_qualified {
                return Ok(());
            }
            // A moved object is qualified unless the name may be a built-in one.
            let builtin = pgarbor_types::registry::type_by_name(old).is_some()
                || pgarbor_types::catalog_data::procs_named(old).next().is_some();
            repl[idx] = Some(if old_schema != new_schema && !builtin {
                qualified(new_schema, new)?
            } else {
                quote_identifier(new)?
            });
        }
    }
    Ok(())
}

/// A word that is the type name after `::`, possibly schema-qualified (`::s.mood`).
fn type_name_position(sig: &Sig<'_>, j: usize) -> bool {
    match before(sig, j) {
        Some(Token::DoubleColon) => !matches!(at(sig, j + 1), Some(Token::Period)),
        Some(Token::Period) => j
            .checked_sub(3)
            .is_some_and(|k| matches!(at(sig, k), Some(Token::DoubleColon))),
        _ => false,
    }
}

/// The new text of a `'...'::regclass` literal for a relation or schema change, or `None` when the
/// literal does not name the changed object. Output is always schema-qualified: the deparser prints
/// the unqualified form again when it is visible in the search path.
pub(super) fn regclass_value(s: &str, change: &NameChange, env: &CatalogEnv) -> Result<Option<String>> {
    let Some(parts) = split_qualified(s) else {
        return Ok(None);
    };
    let (qual, last) = match parts.as_slice() {
        [only] => (None, only.as_str()),
        [q, last] => (Some(q.as_str()), last.as_str()),
        _ => return Ok(None),
    };
    match change {
        NameChange::Relation { oid, old, new } => {
            let schema = schema_name_of_relation(env, *oid)?;
            if last == old.as_str() && qualifier_is(qual, &schema) {
                Ok(Some(qualified(&schema, new)?))
            } else {
                Ok(None)
            }
        }
        NameChange::RelationSchema { oid, old_schema, new_schema } => {
            let name = relation_name(env, *oid)?;
            let old_schema_name = namespace_name(env, *old_schema)?;
            if last == name && qualifier_is(qual, &old_schema_name) {
                let new_schema_name = namespace_name(env, *new_schema)?;
                Ok(Some(qualified(&new_schema_name, &name)?))
            } else {
                Ok(None)
            }
        }
        NameChange::Schema { old, new, .. } => match qual {
            Some(q) if q == old.as_str() => Ok(Some(qualified(new, last)?)),
            _ => Ok(None),
        },
        _ => Ok(None),
    }
}

/// The new text of a `'...'::regconfig` or `::regdictionary` literal, or `None` when the literal
/// does not name the object that moved from `old_schema.old`.
fn reg_object_value(s: &str, [old_schema, old, new_schema, new]: [&String; 4]) -> Result<Option<String>> {
    let Some(parts) = split_qualified(s) else {
        return Ok(None);
    };
    Ok(match parts.as_slice() {
        [name] if name == old && old_schema == new_schema => Some(quote_identifier(new)?),
        [name] if name == old => Some(qualified(new_schema, new)?),
        [schema, name] if schema == old_schema && name == old => Some(qualified(new_schema, new)?),
        _ => None,
    })
}

/// Split `public."My Seq"` into unquoted parts (unquoted parts fold to lower case, as regclass input
/// does). `None` for malformed text or empty parts.
pub(super) fn split_qualified(s: &str) -> Option<Vec<String>> {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == '.' {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(c.to_ascii_lowercase());
        }
    }
    if in_quotes {
        return None;
    }
    parts.push(cur);
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    Some(parts)
}
