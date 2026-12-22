//! Construction of `tsvector` and `tsquery` values from document text, through the dictionary
//! chains of `tslex`.
use std::collections::BTreeMap;
use std::sync::Arc;

use super::config::ConfigDef;
use super::query::{Fold, Node, Op, Operand, TsQuery, MAX_NODES};
use super::vector::{clamp_position, Lexeme, TsVector, MAX_LEXEME};
use super::{notice, too_long, TsResult};
use crate::context::FuncCtx;
use crate::tslex::{self, Analyzer, Dictionary};
use pgarbor_common::PgError;

pub fn config_of(ctx: &FuncCtx, oid: u32) -> TsResult<ConfigDef> {
    ctx.env.ts_config(oid).ok_or_else(|| {
        PgError::internal(format!("cache lookup failed for text search configuration {oid}"))
    })
}

pub fn dictionary_of(ctx: &FuncCtx, oid: u32) -> TsResult<Arc<Dictionary>> {
    ctx.env.ts_dictionary(oid)?.ok_or_else(|| {
        PgError::internal(format!("cache lookup failed for text search dictionary {oid}"))
    })
}

/// The initialized dictionary chains of a configuration. A dictionary used for several token
/// types is shared, which lets a thesaurus phrase run across those types.
pub fn analyzer(ctx: &FuncCtx, config: &ConfigDef) -> TsResult<Analyzer> {
    let mut built: BTreeMap<u32, Arc<Dictionary>> = BTreeMap::new();
    let mut analyzer = Analyzer::default();
    for (&kind, chain) in &config.mappings {
        let mut dictionaries = Vec::with_capacity(chain.len());
        for &oid in chain {
            let dictionary = match built.get(&oid) {
                Some(found) => found.clone(),
                None => {
                    let dictionary = dictionary_of(ctx, oid)?;
                    built.insert(oid, dictionary.clone());
                    dictionary
                }
            };
            dictionaries.push(dictionary);
        }
        analyzer.chains.insert(kind, dictionaries);
    }
    Ok(analyzer)
}

/// What the first dictionary that knows one token makes of it (`ts_debug`).
pub fn lexize_token(
    ctx: &FuncCtx,
    config: &ConfigDef,
    kind: u8,
    word: &str,
) -> TsResult<Option<(u32, Vec<String>)>> {
    for &oid in config.mappings.get(&i32::from(kind)).into_iter().flatten() {
        if let Some(lexemes) = lexize(ctx, &*dictionary_of(ctx, oid)?, word) {
            return Ok(Some((oid, lexemes)));
        }
    }
    Ok(None)
}

/// Offer `word` to a dictionary: `None` if it does not know it, an empty list for a stop word.
pub fn lexize(ctx: &FuncCtx, dictionary: &Dictionary, word: &str) -> Option<Vec<String>> {
    dictionary.lexize(ctx.env.database_text().ctype, word).map(|found| found.into_iter().map(|l| l.text).collect())
}

/// Whether a token is too long to index, with PostgreSQL's notice when it is.
pub(crate) fn oversized(ctx: &FuncCtx, word: &str) -> bool {
    let long = word.len() > MAX_LEXEME;
    if long {
        ctx.session.notice(
            notice("word is too long to be indexed".into())
                .with_detail(format!("Words longer than {MAX_LEXEME} characters are ignored.")),
        );
    }
    long
}

/// The lexemes of `text` with their positions, advancing `position` past them.
pub fn words(
    ctx: &FuncCtx,
    analyzer: &Analyzer,
    text: &str,
    position: &mut u64,
    out: &mut Vec<(tslex::Lexeme, u64)>,
) -> TsResult<()> {
    // Only tokens with a dictionary chain take part, so that a phrase spans the blanks.
    let tokens: Vec<tslex::Token> = super::parser::parse_in(ctx.env.database_text().encoding, text)
        .into_iter()
        .filter(|t| !oversized(ctx, t.text))
        .filter(|t| analyzer.maps(t.kind))
        .map(|t| tslex::Token { kind: t.kind, text: t.text })
        .collect();
    let mut index = 0;
    while index < tokens.len() {
        let (used, found) = analyzer.lexize_at(&tokens[index..]);
        index += used;
        let Some(found) = found else { continue };
        *position += 1;
        for lexeme in found {
            if lexeme.add_position {
                *position += 1;
            }
            out.push((lexeme, *position));
        }
    }
    Ok(())
}

/// `to_tsvector` over one or more document strings; phrases never span two of them.
pub fn to_tsvector<'a>(
    ctx: &FuncCtx,
    config: &ConfigDef,
    documents: impl IntoIterator<Item = &'a str>,
) -> TsResult<TsVector> {
    vector_of(ctx, config, documents, 1)
}

/// The vector of several columns parsed as one document, as `tsvector_update_trigger` does:
/// positions run on from one column into the next.
pub fn columns_to_tsvector<'a>(
    ctx: &FuncCtx,
    config: &ConfigDef,
    columns: impl IntoIterator<Item = &'a str>,
) -> TsResult<TsVector> {
    vector_of(ctx, config, columns, 0)
}

/// `gap` positions are skipped after every document that produced a lexeme.
fn vector_of<'a>(
    ctx: &FuncCtx,
    config: &ConfigDef,
    documents: impl IntoIterator<Item = &'a str>,
    gap: u64,
) -> TsResult<TsVector> {
    let mut found = Vec::new();
    let mut position = 0;
    let analyzer = analyzer(ctx, config)?;
    for document in documents {
        let before = found.len();
        words(ctx, &analyzer, document, &mut position, &mut found)?;
        if found.len() > before {
            position += gap;
        }
    }
    TsVector::from_lexemes(
        found
            .into_iter()
            .map(|(word, p)| Lexeme { word: word.text, positions: vec![clamp_position(p)] })
            .collect(),
    )
}

/// A query tree that may still hold the placeholders left by stop words.
pub enum Draft {
    Val(Operand),
    Stop,
    Not(Box<Draft>),
    Join(Op, Box<Draft>, Box<Draft>),
}

impl Draft {
    pub fn join(op: Op, a: Draft, b: Draft) -> Draft {
        Draft::Join(op, Box::new(a), Box::new(b))
    }

    /// Drop placeholders. Returns the tree and the phrase distance removed at its two edges.
    /// Like [`Node::try_fold`], this does not recurse: a chain of operators is a deep tree.
    fn clean(self) -> (Option<Node>, u32, u32) {
        enum Work {
            Visit(Draft),
            Not,
            Join(Op),
        }
        let mut work = vec![Work::Visit(self)];
        let mut done: Vec<(Option<Node>, u32, u32)> = Vec::new();
        while let Some(next) = work.pop() {
            match next {
                Work::Visit(Draft::Val(v)) => done.push((Some(Node::Val(v)), 0, 0)),
                Work::Visit(Draft::Stop) => done.push((None, 0, 0)),
                Work::Visit(Draft::Not(inner)) => work.extend([Work::Not, Work::Visit(*inner)]),
                Work::Visit(Draft::Join(op, a, b)) => {
                    work.extend([Work::Join(op), Work::Visit(*b), Work::Visit(*a)]);
                }
                Work::Not => {
                    let (inner, l, r) = done.pop().unwrap_or_default();
                    done.push((inner.map(Node::negate), l, r));
                }
                Work::Join(op) => {
                    let b = done.pop().unwrap_or_default();
                    let a = done.pop().unwrap_or_default();
                    done.push(Draft::clean_join(op, a, b));
                }
            }
        }
        done.pop().unwrap_or_default()
    }

    fn clean_join(
        op: Op,
        (a, a_left, a_right): (Option<Node>, u32, u32),
        (b, b_left, b_right): (Option<Node>, u32, u32),
    ) -> (Option<Node>, u32, u32) {
        let (distance, phrase) = match op {
            Op::Phrase(d) => (u32::from(d), true),
            _ => (0, false),
        };
        match (a, b) {
            (None, None) => {
                let d = if phrase { a_left + distance + b_left } else { a_left.max(b_left) };
                (None, d, d)
            }
            (None, b) => {
                if phrase {
                    (b, a_left + distance + b_left, b_right)
                } else {
                    (b, b_left, b_right)
                }
            }
            (a, None) => {
                if phrase {
                    (a, a_left, a_right + distance + b_right)
                } else {
                    (a, a_left, a_right)
                }
            }
            (Some(a), Some(b)) => match op {
                Op::Phrase(d) => {
                    let total = u32::from(d) + a_right + b_left;
                    let total = total.min(super::query::MAX_DISTANCE as u32) as u16;
                    (Some(Node::phrase(a, b, total)), a_left, b_right)
                }
                Op::Or => (Some(Node::or(a, b)), 0, 0),
                _ => (Some(Node::and(a, b)), 0, 0),
            },
        }
    }
}

/// Turns the operand strings of a query into operands of normalized lexemes.
pub struct Morph<'c, 'a> {
    pub ctx: &'c FuncCtx<'a>,
    pub analyzer: &'c Analyzer,
    /// The words of the whole query, bounded so that its tree stays shallow.
    pub total: usize,
}

impl Morph<'_, '_> {
    /// One operand string: the positions its words produce, joined by `join`, with placeholders
    /// for stop words between. The lexemes of one reading of a position are all required; the
    /// readings are alternatives.
    pub fn operand(&mut self, operand: &Operand, join: Op) -> TsResult<Draft> {
        let mut found = Vec::new();
        words(self.ctx, self.analyzer, &operand.word, &mut 0, &mut found)?;
        // Words past the largest position all share it (PG `LIMITPOS`), like the lexemes of one word.
        let found: Vec<(tslex::Lexeme, u16)> = found.into_iter().map(|(l, p)| (l, clamp_position(p))).collect();
        self.total += found.len();
        if self.total > MAX_NODES / 2 {
            return Err(too_long("tsquery is too large".into()));
        }
        let mut tree: Option<Draft> = None;
        let append = |tree: &mut Option<Draft>, op: Op, next: Draft| {
            *tree = Some(match tree.take() {
                Some(t) => Draft::join(op, t, next),
                None => next,
            });
        };
        let mut last = 0;
        for group in found.chunk_by(|a, b| a.1 == b.1) {
            let position = group[0].1;
            if tree.is_some() {
                for _ in last + 1..position {
                    append(&mut tree, join, Draft::Stop);
                }
            }
            last = position;
            let mut readings = None;
            for reading in group.chunk_by(|a, b| a.0.variant == b.0.variant) {
                let mut all = None;
                for (lexeme, _) in reading {
                    let value = Draft::Val(Operand {
                        word: lexeme.text.clone(),
                        weight: operand.weight,
                        prefix: operand.prefix || lexeme.prefix,
                    });
                    append(&mut all, Op::And, value);
                }
                if let Some(all) = all {
                    append(&mut readings, Op::Or, all);
                }
            }
            if let Some(readings) = readings {
                append(&mut tree, join, readings);
            }
        }
        Ok(tree.unwrap_or(Draft::Stop))
    }

    /// Normalize every operand of a parsed query (`to_tsquery`).
    pub fn tree(&mut self, node: &Node) -> TsResult<Draft> {
        node.try_fold(|step| {
            Ok(match step {
                Fold::Val(v) => self.operand(v, Op::Phrase(1))?,
                Fold::Not(a) => Draft::Not(Box::new(a)),
                Fold::Join(op, a, b) => Draft::join(op, a, b),
            })
        })
    }
}

/// Remove stop word placeholders, with the notice for a query left without lexemes.
pub fn finish_query(ctx: &FuncCtx, input: &str, draft: Option<Draft>) -> TsResult<TsQuery> {
    let Some(draft) = draft else {
        ctx.session.notice(notice(format!("text-search query doesn't contain lexemes: \"{input}\"")));
        return Ok(TsQuery::default());
    };
    let root = draft.clean().0;
    if root.is_none() {
        ctx.session.notice(notice(
            "text-search query contains only stop words or doesn't contain lexemes, ignored".into(),
        ));
    }
    TsQuery::checked(root)
}

enum WebToken {
    Word(String),
    Stop,
    Not,
    And,
    Or,
}

/// The lenient syntax of `websearch_to_tsquery`: quotes, `or` and `-`.
fn web_tokens(input: &str) -> Vec<WebToken> {
    let operator = |c: char| matches!(c, '!' | '&' | '|' | '(' | ')' | '<');
    let mut out = Vec::new();
    let mut rest = input;
    let mut want_operand = true;
    let mut first = true;
    loop {
        let Some(c) = rest.chars().next() else {
            if want_operand && !first {
                out.push(WebToken::Stop);
            }
            return out;
        };
        let after = &rest[c.len_utf8()..];
        if super::is_space(c) {
            rest = after;
        } else if want_operand {
            if c == '-' {
                out.push(WebToken::Not);
                first = false;
                rest = after;
            } else if c == '"' {
                let end = after.find('"').unwrap_or(after.len());
                out.push(WebToken::Word(after[..end].to_string()));
                rest = after.get(end + 1..).unwrap_or("");
                want_operand = false;
                first = false;
            } else if operator(c) {
                rest = after;
            } else {
                let end = rest
                    .char_indices()
                    .skip(1)
                    .find(|(_, c)| super::is_space(*c) || operator(*c) || matches!(c, ':' | '"'))
                    .map_or(rest.len(), |(i, _)| i);
                out.push(WebToken::Word(rest[..end].to_string()));
                rest = &rest[end..];
                want_operand = false;
                first = false;
            }
        } else if operator(c) {
            // Punctuation after an operand separates nothing: an `or` may still follow.
            rest = after;
        } else {
            want_operand = true;
            if c == '"' {
                out.push(WebToken::And);
                continue;
            }
            let or = rest.get(..2).is_some_and(|s| s.eq_ignore_ascii_case("or"))
                && !rest[2..].starts_with(|c: char| c.is_alphanumeric() || c == '-' || c == '_')
                && !rest[2..].chars().all(super::is_space);
            if or {
                out.push(WebToken::Or);
                rest = &rest[2..];
            } else {
                out.push(WebToken::And);
            }
        }
    }
}

/// `websearch_to_tsquery`.
pub fn web_query(morph: &mut Morph, input: &str) -> TsResult<Option<Draft>> {
    let tokens = web_tokens(input);
    // Operators are tokens too; the finished query's node count is checked again.
    if tokens.len() > MAX_NODES * 2 {
        return Err(too_long("tsquery is too large".into()));
    }
    let mut ors: Option<Draft> = None;
    let mut ands: Option<Draft> = None;
    let mut negations = 0;
    let join = |op: Op, tree: &mut Option<Draft>, next: Draft| {
        *tree = Some(match tree.take() {
            Some(t) => Draft::join(op, t, next),
            None => next,
        });
    };
    for token in tokens {
        let mut value = match token {
            WebToken::Word(word) => {
                morph.operand(&Operand { word, weight: 0, prefix: false }, Op::Phrase(1))?
            }
            WebToken::Stop => Draft::Stop,
            WebToken::Not => {
                negations += 1;
                continue;
            }
            WebToken::And => continue,
            WebToken::Or => {
                if let Some(done) = ands.take() {
                    join(Op::Or, &mut ors, done);
                }
                continue;
            }
        };
        for _ in 0..std::mem::take(&mut negations) {
            value = Draft::Not(Box::new(value));
        }
        join(Op::And, &mut ands, value);
    }
    if let Some(done) = ands {
        join(Op::Or, &mut ors, done);
    }
    Ok(ors)
}
