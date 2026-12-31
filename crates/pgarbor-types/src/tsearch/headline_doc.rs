//! `ts_headline` option parsing and document tokenization, split from `headline.rs`.
use crate::tslex::parser as p;
use super::super::build::{analyzer, oversized};
use super::super::config::ConfigDef;
use super::super::is_space;
use super::super::matching::{Source, Tri};
use super::super::query::Operand;
use super::super::TsResult;
use crate::context::FuncCtx;
use pgarbor_common::{PgError, SqlState};

pub struct Options {
    pub max_words: i32,
    pub min_words: i32,
    pub short_word: i32,
    pub max_fragments: i32,
    pub highlight_all: bool,
    pub start_sel: String,
    pub stop_sel: String,
    pub delimiter: String,
}

/// Split `name = value, ...`, where a value may be double or single quoted.
fn option_list(input: &str) -> TsResult<Vec<(String, String)>> {
    let fail = || {
        PgError::new(SqlState::SYNTAX_ERROR, format!("invalid parameter list format: \"{input}\""))
    };
    let mut out = Vec::new();
    let mut chars = input.chars().peekable();
    loop {
        while chars.next_if(|c| is_space(*c) || *c == ',').is_some() {}
        if chars.peek().is_none() {
            return Ok(out);
        }
        let mut name = String::new();
        while let Some(c) = chars.next_if(|c| !is_space(*c) && *c != '=' && *c != ',') {
            name.push(c);
        }
        while chars.next_if(|c| is_space(*c)).is_some() {}
        if name.is_empty() || chars.next() != Some('=') {
            return Err(fail());
        }
        while chars.next_if(|c| is_space(*c)).is_some() {}
        let mut value = String::new();
        if let Some(quote) = chars.next_if(|c| *c == '"' || *c == '\'') {
            loop {
                match chars.next() {
                    None => return Err(fail()),
                    Some('\\') if quote == '\'' => value.push(chars.next().ok_or_else(fail)?),
                    Some(c) if c == quote => {
                        if chars.next_if_eq(&quote).is_none() {
                            break;
                        }
                        value.push(quote);
                    }
                    Some(c) => value.push(c),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| !is_space(*c) && *c != ',') {
                value.push(c);
            }
            if value.is_empty() {
                return Err(fail());
            }
        }
        out.push((name, value));
    }
}

impl Options {
    pub fn parse(text: &str) -> TsResult<Options> {
        let mut o = Options {
            max_words: 35,
            min_words: 15,
            short_word: 3,
            max_fragments: 0,
            highlight_all: false,
            start_sel: "<b>".into(),
            stop_sel: "</b>".into(),
            delimiter: " ... ".into(),
        };
        let number = |v: &str| {
            v.trim().parse::<i32>().map_err(|_| crate::io::invalid_input_syntax("integer", v))
        };
        for (name, value) in option_list(text)? {
            match name.to_ascii_lowercase().as_str() {
                "maxwords" => o.max_words = number(&value)?,
                "minwords" => o.min_words = number(&value)?,
                "shortword" => o.short_word = number(&value)?,
                "maxfragments" => o.max_fragments = number(&value)?,
                "startsel" => o.start_sel = value,
                "stopsel" => o.stop_sel = value,
                "fragmentdelimiter" => o.delimiter = value,
                "highlightall" => {
                    o.highlight_all = ["1", "on", "true", "t", "y", "yes"]
                        .iter()
                        .any(|t| value.eq_ignore_ascii_case(t));
                }
                _ => {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("unrecognized headline parameter: \"{name}\""),
                    ))
                }
            }
        }
        if !o.highlight_all {
            let fail = |m: &str| Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, m));
            if o.min_words >= o.max_words {
                return fail("MinWords must be less than MaxWords");
            }
            if o.min_words <= 0 {
                return fail("MinWords must be positive");
            }
            if o.short_word < 0 {
                return fail("ShortWord must be >= 0");
            }
            if o.max_fragments < 0 {
                return fail("MaxFragments must be >= 0");
            }
        }
        for (name, value) in [("StartSel", &o.start_sel), ("StopSel", &o.stop_sel), ("FragmentDelimiter", &o.delimiter)] {
            if value.len() > i16::MAX as usize {
                let msg = format!("value for \"{name}\" is too long");
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg));
            }
        }
        Ok(o)
    }
}

/// One token of the document. A token matching several operands is followed by `repeated` copies.
#[derive(Clone)]
pub(super) struct Word<'a> {
    pub(super) text: &'a str,
    pub(super) kind: u8,
    pub(super) position: i32,
    pub(super) item: Option<usize>,
    pub(super) repeated: bool,
    pub(super) selected: bool,
    pub(super) shown: bool,
    pub(super) replace: bool,
    pub(super) skip: bool,
}

pub(super) fn document<'a>(
    ctx: &FuncCtx,
    config: &ConfigDef,
    operands: &[&Operand],
    text: &'a str,
) -> TsResult<Vec<Word<'a>>> {
    let mut out: Vec<Word> = Vec::new();
    let mut position = 0i32;
    let analyzer = analyzer(ctx, config)?;
    if !config.headline {
        let message = "text search parser does not support headline creation";
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, message));
    }
    let (mut mapped, mut places) = (Vec::new(), Vec::new());
    for token in p::parse(text)? {
        if oversized(ctx, token.text) {
            continue;
        }
        let word = Word {
            text: token.text,
            kind: token.kind,
            position: 0,
            item: None,
            repeated: false,
            selected: false,
            shown: false,
            replace: false,
            skip: false,
        };
        if analyzer.maps(token.kind) {
            mapped.push(token);
            places.push(out.len());
        }
        out.push(word);
    }
    // Every token a dictionary consumed, including the unmapped ones in between, is marked with
    // each lexeme. A token matching several operands is repeated once per operand.
    let mut copies: Vec<(usize, Word)> = Vec::new();
    let mut index = 0;
    while index < mapped.len() {
        let (used, found) = analyzer.lexize_at(&mapped[index..]);
        let consumed = places[index]..=places[index + used - 1];
        index += used;
        let Some(lexemes) = found else { continue };
        position = position.saturating_add(1);
        for place in consumed {
            let mut at = position;
            let mut copied: Option<usize> = None;
            for lexeme in &lexemes {
                if lexeme.add_position {
                    at = at.saturating_add(1);
                }
                // As in PostgreSQL's `hlfinditem`, each lexeme moves the token's latest entry to
                // its position, whether it matches an operand or not.
                let word = match copied {
                    Some(k) => &mut copies[k].1,
                    None => &mut out[place],
                };
                word.position = at;
                let word = word.clone();
                let mut taken = word.item.is_some();
                for (i, operand) in operands.iter().enumerate() {
                    let found = if operand.prefix {
                        lexeme.text.starts_with(&operand.word)
                    } else {
                        lexeme.text == operand.word
                    };
                    if !found {
                        continue;
                    }
                    if taken {
                        copied = Some(copies.len());
                        copies.push((place, Word { item: Some(i), repeated: true, ..word.clone() }));
                    } else {
                        taken = true;
                        match copied {
                            Some(k) => copies[k].1.item = Some(i),
                            None => out[place].item = Some(i),
                        }
                    }
                }
            }
        }
        for lexeme in &lexemes {
            if lexeme.add_position {
                position = position.saturating_add(1);
            }
        }
    }
    // Each copy follows its own token.
    let mut marked: Vec<Word> = Vec::with_capacity(out.len() + copies.len());
    let mut copies = copies.into_iter().peekable();
    for (place, word) in out.into_iter().enumerate() {
        marked.push(word);
        while let Some((_, copy)) = copies.next_if(|c| c.0 == place) {
            marked.push(copy);
        }
    }
    Ok(marked)
}

pub(super) struct Span<'w, 'a, 'q> {
    pub(super) words: &'w [Word<'a>],
    pub(super) operands: &'q [&'q Operand],
}

impl Source for Span<'_, '_, '_> {
    fn lookup(&self, operand: &Operand, positions: Option<&mut Vec<i32>>) -> Tri {
        let index = self.operands.iter().position(|o| std::ptr::eq(*o, operand));
        let mut found = self.words.iter().filter(|w| w.item.is_some() && w.item == index).peekable();
        if found.peek().is_none() {
            return Tri::No;
        }
        if let Some(out) = positions {
            out.extend(found.map(|w| w.position));
            out.sort_unstable();
            out.dedup();
        }
        Tri::Yes
    }
}
