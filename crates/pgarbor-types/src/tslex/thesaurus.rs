//! The thesaurus template (`dict_thesaurus.c`): phrases, compared word by word after the
//! subdictionary has normalized them, are replaced by other phrases.

use crate::text::locale::Ctype;
use pgarbor_common::{PgError, Result, SqlState};

use super::dict::{Dictionary, Lexeme};

/// One word of a sample phrase.
#[derive(Debug, PartialEq, Eq)]
enum Sample {
    /// `?`: any stop word of the subdictionary.
    Stop,
    Lexemes(Vec<String>),
}

impl Sample {
    fn accepts(&self, word: &[Lexeme]) -> bool {
        match self {
            Sample::Stop => word.is_empty(),
            Sample::Lexemes(want) => word.iter().any(|lexeme| want.contains(&lexeme.text)),
        }
    }
}

#[derive(Debug)]
struct Rule {
    sample: Vec<Sample>,
    substitute: Vec<Lexeme>,
}

#[derive(Debug)]
pub struct Thesaurus {
    rules: Vec<Rule>,
    sub: Dictionary,
}

fn config_error(message: String) -> PgError {
    PgError::new(SqlState::CONFIG_FILE_ERROR, message)
}

impl Thesaurus {
    pub(super) fn load(text: &str, sub: Dictionary) -> Result<Thesaurus> {
        let mut rules = Vec::new();
        let lines = text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#'));
        for (number, line) in lines.enumerate() {
            let number = number + 1;
            let Some((sample, substitute)) = line.split_once(':') else {
                return Err(config_error("unexpected end of line".into()));
            };
            let sample = sample
                .split_whitespace()
                .map(|word| {
                    if word == "?" {
                        return Ok(Sample::Stop);
                    }
                    match sub.lexize(Ctype::Unicode, word) {
                        None => Err(config_error(format!(
                            "thesaurus sample word \"{word}\" isn't recognized by subdictionary (rule {number})"
                        ))),
                        Some(found) if found.is_empty() => Err(config_error(format!(
                            "thesaurus sample word \"{word}\" is a stop word (rule {number})"
                        ))
                        .with_hint("Use \"?\" to represent a stop word within a sample phrase.")),
                        Some(found) => Ok(Sample::Lexemes(found.into_iter().map(|l| l.text).collect())),
                    }
                })
                .collect::<Result<Vec<_>>>()?;
            if sample.is_empty() {
                return Err(config_error("unexpected delimiter".into()));
            }
            let mut out = Vec::new();
            for word in substitute.split_whitespace() {
                let found = match word.strip_prefix('*') {
                    Some(literal) => vec![Lexeme::new(literal)],
                    None => match sub.lexize(Ctype::Unicode, word) {
                        None => {
                            return Err(config_error(format!(
                                "thesaurus substitute word \"{word}\" isn't recognized by subdictionary (rule {number})"
                            )))
                        }
                        Some(found) if found.is_empty() => {
                            return Err(config_error(format!(
                                "thesaurus substitute word \"{word}\" is a stop word (rule {number})"
                            )))
                        }
                        Some(found) => found,
                    },
                };
                let next_word = !out.is_empty();
                out.extend(found.into_iter().enumerate().map(|(i, mut lexeme)| {
                    lexeme.add_position = next_word && i == 0;
                    lexeme
                }));
            }
            if out.is_empty() {
                return Err(config_error(format!("thesaurus substitute phrase is empty (rule {number})")));
            }
            rules.push(Rule { sample, substitute: out });
        }
        Ok(Thesaurus { rules, sub })
    }

    /// The longest rule matching the start of `words`: how many words it covers and what
    /// replaces them. `words` is consumed lazily and ends where the dictionary stops applying.
    pub(super) fn longest<'a>(
        &self,
        ctype: Ctype,
        words: impl Iterator<Item = &'a str>,
    ) -> Option<(usize, Vec<Lexeme>)> {
        let mut live: Vec<&Rule> = self.rules.iter().collect();
        let mut best: Option<(usize, Vec<Lexeme>)> = None;
        for (index, word) in words.enumerate() {
            let Some(lexemes) = self.sub.lexize(ctype, word) else {
                break;
            };
            live.retain(|rule| rule.sample.get(index).is_some_and(|s| s.accepts(&lexemes)));
            let complete: Vec<&Rule> = live.iter().copied().filter(|r| r.sample.len() == index + 1).collect();
            if !complete.is_empty() {
                let mut out = Vec::new();
                for (variant, rule) in complete.iter().enumerate() {
                    out.extend(rule.substitute.iter().cloned().map(|mut lexeme| {
                        if complete.len() > 1 {
                            lexeme.variant = variant as u16 + 1;
                        }
                        lexeme
                    }));
                }
                best = Some((index + 1, out));
            }
            if live.iter().all(|r| r.sample.len() <= index + 1) {
                break;
            }
        }
        best
    }

    pub(super) fn lexize(&self, ctype: Ctype, token: &str) -> Option<Vec<Lexeme>> {
        self.longest(ctype, std::iter::once(token)).map(|(_, lexemes)| lexemes)
    }
}
