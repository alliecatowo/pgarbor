//! Run a configuration over a document (`ts_parse.c`): parse, send each token down the
//! dictionary chain of its type, and number the positions.

use crate::text::locale::Ctype;
use std::collections::BTreeMap;
use std::sync::Arc;

use pgarbor_common::{PgError, Result};

use super::dict::{Dictionary, Lexeme};
use super::parser::{parse, Token};

/// Tokens of this many bytes or more are not indexed.
const MAX_TOKEN_BYTES: usize = 2047;

/// The dictionary chains of one configuration, by token type.
#[derive(Debug, Default)]
pub struct Analyzer {
    /// Of the default collation of the database.
    pub ctype: Ctype,
    pub chains: BTreeMap<i32, Vec<Arc<Dictionary>>>,
}

/// A lexeme with its 1-based word position (not yet clamped to the `tsvector` limit).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Word {
    pub text: String,
    pub position: u32,
    pub variant: u16,
    pub prefix: bool,
}

#[derive(Debug, Default)]
pub struct Analysis {
    pub words: Vec<Word>,
    pub notices: Vec<PgError>,
}

impl Analyzer {
    /// Whether tokens of this type have any dictionary.
    pub fn maps(&self, kind: u8) -> bool {
        self.chains.get(&i32::from(kind)).is_some_and(|c| !c.is_empty())
    }

    fn chain(&self, token: &Token) -> Option<&[Arc<Dictionary>]> {
        self.chains.get(&i32::from(token.kind)).map(Vec::as_slice).filter(|c| !c.is_empty())
    }

    pub fn analyze(&self, text: &str) -> Result<Analysis> {
        let mut out = Analysis::default();
        let mut tokens = Vec::new();
        for token in parse(text)? {
            if token.text.len() >= MAX_TOKEN_BYTES {
                out.notices.push(
                    PgError::notice("word is too long to be indexed")
                        .with_detail(format!("Words longer than {MAX_TOKEN_BYTES} characters are ignored.")),
                );
            } else if self.chain(&token).is_some() {
                tokens.push(token);
            }
        }
        let mut position = 0;
        let mut index = 0;
        while index < tokens.len() {
            let (used, found) = self.lexize_at(&tokens[index..]);
            index += used;
            let Some(found) = found else { continue };
            position += 1;
            for lexeme in found {
                if lexeme.add_position {
                    position += 1;
                }
                out.words.push(Word { text: lexeme.text, position, variant: lexeme.variant, prefix: lexeme.prefix });
            }
        }
        Ok(out)
    }

    /// Recognize the token (or, for a thesaurus, the phrase) at the start of `tokens`; returns
    /// how many tokens it used.
    pub fn lexize_at(&self, tokens: &[Token]) -> (usize, Option<Vec<Lexeme>>) {
        let Some((first, chain)) = tokens.first().and_then(|t| Some((t, self.chain(t)?))) else {
            return (1, None);
        };
        // What a filtering dictionary made of the word, for the dictionaries after it.
        let mut filtered: Option<String> = None;
        for (at, dictionary) in chain.iter().enumerate() {
            if let Dictionary::Thesaurus(thesaurus) = dictionary.as_ref() {
                let words = tokens
                    .iter()
                    .take_while(|t| self.chain(t).is_some_and(|c| c.iter().any(|d| Arc::ptr_eq(d, dictionary))))
                    .map(|t| self.filtered(&chain[..at], t.text));
                let words: Vec<String> = words.collect();
                if let Some((used, found)) = thesaurus.longest(self.ctype, words.iter().map(String::as_str)) {
                    return (used, Some(found));
                }
            } else if let Some(mut found) = dictionary.lexize(self.ctype, filtered.as_deref().unwrap_or(first.text)) {
                match found.pop() {
                    Some(last) if last.filter => filtered = Some(last.text),
                    last => {
                        found.extend(last);
                        return (1, Some(found));
                    }
                }
            }
        }
        (1, None)
    }

    /// `word` as the filtering dictionaries of `before` leave it.
    fn filtered(&self, before: &[Arc<Dictionary>], word: &str) -> String {
        let mut word = word.to_string();
        for dictionary in before {
            if matches!(dictionary.as_ref(), Dictionary::Unaccent(_)) {
                if let Some(found) = dictionary.lexize(self.ctype, &word).and_then(|mut l| l.pop()) {
                    word = found.text;
                }
            }
        }
        word
    }
}
