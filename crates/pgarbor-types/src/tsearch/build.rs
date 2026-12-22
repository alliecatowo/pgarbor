//! Dictionaries, and construction of `tsvector` and `tsquery` values from document text.
use super::config::{ConfigDef, DictDef, SIMPLE_TEMPLATE, SNOWBALL_TEMPLATE};
use super::query::{Fold, Node, Op, Operand, TsQuery, MAX_NODES};
use super::vector::{clamp_position, Lexeme, TsVector, MAX_LEXEME};
use super::{notice, too_long, TsResult, LEASE};
use crate::context::FuncCtx;
use pgarbor_common::PgError;
use rust_stemmers::{Algorithm, Stemmer};

/// The words of a builtin stop word file.
pub fn stopword_list(name: &str) -> Option<&'static str> {
    macro_rules! lists {
        ($($n:literal),*) => {
            match name {
                $($n => Some(include_str!(concat!("stopwords/", $n, ".stop"))),)*
                _ => None,
            }
        };
    }
    lists!(
        "danish", "dutch", "english", "finnish", "french", "german", "hungarian", "italian", "nepali",
        "norwegian", "portuguese", "russian", "spanish", "swedish", "turkish"
    )
}

/// PostgreSQL's lower casing maps one code point to one code point.
pub fn lower(word: &str) -> String {
    word.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect()
}

fn algorithm(language: &str) -> Option<Algorithm> {
    Some(match language {
        "arabic" => Algorithm::Arabic,
        "danish" => Algorithm::Danish,
        "dutch" => Algorithm::Dutch,
        "english" => Algorithm::English,
        "finnish" => Algorithm::Finnish,
        "french" => Algorithm::French,
        "german" => Algorithm::German,
        "greek" => Algorithm::Greek,
        "hungarian" => Algorithm::Hungarian,
        "italian" => Algorithm::Italian,
        "norwegian" => Algorithm::Norwegian,
        "portuguese" => Algorithm::Portuguese,
        "romanian" => Algorithm::Romanian,
        "russian" => Algorithm::Russian,
        "spanish" => Algorithm::Spanish,
        "swedish" => Algorithm::Swedish,
        "tamil" => Algorithm::Tamil,
        "turkish" => Algorithm::Turkish,
        _ => return None,
    })
}

/// Languages `rust-stemmers` lacks whose stemmer in `tslex` agrees with PostgreSQL. Its Hindi and
/// Nepali stemmers do not, so those stay unsupported here.
const TSLEX_LANGUAGES: &[&str] =
    &["armenian", "basque", "catalan", "estonian", "indonesian", "irish", "lithuanian", "serbian", "yiddish"];

fn stem(language: &str, word: &str) -> TsResult<String> {
    let unsupported = || PgError::unimplemented(LEASE, format!("the {language} stemmer"));
    if TSLEX_LANGUAGES.contains(&language) {
        return crate::tslex::snowball_stem(language, word).ok_or_else(unsupported);
    }
    let algorithm = algorithm(language).ok_or_else(unsupported)?;
    let mut stem = Stemmer::create(algorithm).stem(word).into_owned();
    // Snowball 2.2, which PostgreSQL ships, keeps the double consonant of short stems such as
    // "added" and "egging"; the Rust port predates that rule.
    if algorithm == Algorithm::English {
        if let [first @ (b'a' | b'e' | b'o'), second] = stem.as_bytes() {
            let (first, second) = (*first, *second);
            let doubled = [first, second, second];
            if b"bdfgmnprt".contains(&second)
                && word.as_bytes().starts_with(&doubled)
                && ["ed", "ing", "edly", "ingly"].iter().any(|s| word.get(3..) == Some(*s))
            {
                stem.push(char::from(second));
            }
        }
    }
    Ok(stem)
}

/// Offer `word` to a dictionary: `None` if it does not know it, an empty list for a stop word.
pub fn lexize(dictionary: &DictDef, word: &str) -> TsResult<Option<Vec<String>>> {
    let option = |name: &str| dictionary.options.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    if dictionary.template != SIMPLE_TEMPLATE && dictionary.template != SNOWBALL_TEMPLATE {
        return Err(PgError::unimplemented(LEASE, "this text search dictionary template"));
    }
    let lowered = lower(word);
    if lowered.is_empty() {
        return Ok(Some(Vec::new()));
    }
    if dictionary.template == SNOWBALL_TEMPLATE && lowered.len() > 1000 {
        return Ok(Some(vec![lowered]));
    }
    if let Some(list) = option("stopwords") {
        let list = stopword_list(list)
            .ok_or_else(|| PgError::unimplemented(LEASE, format!("stop word file \"{list}\"")))?;
        if list.lines().any(|l| l.trim_end() == lowered) {
            return Ok(Some(Vec::new()));
        }
    }
    if dictionary.template == SIMPLE_TEMPLATE {
        let accept = option("accept").is_none_or(|v| !matches!(v, "false" | "off" | "0" | "no"));
        return Ok(accept.then(|| vec![lowered]));
    }
    let language = option("language").ok_or_else(|| PgError::unimplemented(LEASE, "a snowball dictionary without a language"))?;
    Ok(Some(vec![stem(language, &lowered)?]))
}

pub fn config_of(ctx: &FuncCtx, oid: u32) -> TsResult<ConfigDef> {
    ctx.env.ts_config(oid).ok_or_else(|| {
        PgError::internal(format!("cache lookup failed for text search configuration {oid}"))
    })
}

/// Run the dictionaries mapped to a token type.
pub fn lexize_token(
    ctx: &FuncCtx,
    config: &ConfigDef,
    kind: u8,
    word: &str,
) -> TsResult<Option<(u32, Vec<String>)>> {
    for &oid in config.mappings.get(&i32::from(kind)).into_iter().flatten() {
        let dictionary = ctx.env.ts_dictionary(oid).ok_or_else(|| {
            PgError::internal(format!("cache lookup failed for text search dictionary {oid}"))
        })?;
        if let Some(lexemes) = lexize(&dictionary, word)? {
            return Ok(Some((oid, lexemes)));
        }
    }
    Ok(None)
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
    config: &ConfigDef,
    text: &str,
    position: &mut u64,
    out: &mut Vec<(String, u64)>,
) -> TsResult<()> {
    for token in super::parser::parse(text) {
        if oversized(ctx, token.text) {
            continue;
        }
        if let Some((_, lexemes)) = lexize_token(ctx, config, token.kind, token.text)? {
            *position += 1;
            out.extend(lexemes.into_iter().map(|l| (l, *position)));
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
    let mut found = Vec::new();
    let mut position = 0;
    for document in documents {
        let before = found.len();
        words(ctx, config, document, &mut position, &mut found)?;
        if found.len() > before {
            position += 1;
        }
    }
    TsVector::from_lexemes(
        found
            .into_iter()
            .map(|(word, p)| Lexeme { word, positions: vec![clamp_position(p)] })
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
    pub config: &'c ConfigDef,
    /// The words of the whole query, bounded so that its tree stays shallow.
    pub total: usize,
}

impl Morph<'_, '_> {
    /// One operand string: its lexemes joined by `join`, with placeholders for stop words between.
    pub fn operand(&mut self, operand: &Operand, join: Op) -> TsResult<Draft> {
        let mut found = Vec::new();
        words(self.ctx, self.config, &operand.word, &mut 0, &mut found)?;
        self.total += found.len();
        if self.total > MAX_NODES / 2 {
            return Err(too_long("tsquery is too large".into()));
        }
        let mut tree: Option<Draft> = None;
        let mut last = 0;
        let mut group: Option<Draft> = None;
        let mut previous = 0;
        let mut push = |tree: &mut Option<Draft>, next: Draft, position: u64| {
            let op = match join {
                Op::Phrase(_) => Op::Phrase(clamp_position(position) - clamp_position(previous)),
                other => other,
            };
            *tree = Some(match tree.take() {
                Some(t) => Draft::join(op, t, next),
                None => next,
            });
            previous = position;
        };
        for (word, position) in found {
            let value = Draft::Val(Operand { word, weight: operand.weight, prefix: operand.prefix });
            if position == last {
                group = Some(match group.take() {
                    Some(g) => Draft::join(Op::And, g, value),
                    None => value,
                });
                continue;
            }
            if let Some(done) = group.take() {
                push(&mut tree, done, last);
            }
            last = position;
            group = Some(value);
        }
        if let Some(done) = group {
            push(&mut tree, done, last);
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
    if tokens.len() > MAX_NODES / 2 {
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
