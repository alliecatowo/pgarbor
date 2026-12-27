//! The dictionary templates of the extensions (`unaccent.c`, `dict_int.c`, `dict_xsyn.c`).

use std::collections::BTreeMap;

use pgarbor_common::Result;

use super::dict::{invalid, lower, once, DictOption, Lexeme};
use super::files;

/// The rules of an unaccent dictionary: source string to replacement, longest source first.
#[derive(Debug, Default)]
pub struct Unaccent {
    rules: BTreeMap<String, String>,
    longest: usize,
}

impl Unaccent {
    pub(super) fn build(options: &[DictOption]) -> Result<Self> {
        let mut rules = None;
        for option in options {
            match option.name.as_str() {
                "rules" => once(&mut rules, "Rules", || Ok(Self::load(files::read(option.string()?, "rules", "unaccent")?)))?,
                other => return Err(invalid(format!("unrecognized Unaccent parameter: \"{other}\""))),
            }
        }
        rules.ok_or_else(|| invalid("missing Rules parameter"))
    }

    /// `initTrie`: one rule a line, the source and then what it becomes, which may be quoted.
    fn load(text: &str) -> Self {
        let mut out = Self::default();
        for line in text.lines() {
            let mut rest = line.trim_start_matches(is_space);
            let end = rest.find(is_space).unwrap_or(rest.len());
            let (source, after) = rest.split_at(end);
            if source.is_empty() {
                continue;
            }
            rest = after.trim_start_matches(is_space);
            let target = if let Some(quoted) = rest.strip_prefix('"') {
                let Some((target, tail)) = quoted_string(quoted) else { continue };
                rest = tail;
                target
            } else {
                let end = rest.find(is_space).unwrap_or(rest.len());
                let target = rest[..end].to_string();
                rest = &rest[end..];
                target
            };
            if !rest.trim_start_matches(is_space).is_empty() {
                continue;
            }
            out.longest = out.longest.max(source.len());
            out.rules.entry(source.to_string()).or_insert(target);
        }
        out
    }

    /// `None` when no rule applies anywhere in `word`.
    pub(super) fn replace(&self, word: &str) -> Option<String> {
        let mut out = String::new();
        let mut changed = false;
        let mut rest = word;
        while let Some(first) = rest.chars().next() {
            let mut end = rest.len().min(self.longest);
            let mut found = None;
            while end > 0 {
                if let Some(target) = rest.get(..end).and_then(|source| self.rules.get(source)) {
                    found = Some((end, target));
                    break;
                }
                end -= 1;
            }
            match found {
                Some((used, target)) => {
                    out.push_str(target);
                    changed = true;
                    rest = &rest[used..];
                }
                None => {
                    out.push(first);
                    rest = &rest[first.len_utf8()..];
                }
            }
        }
        changed.then_some(out)
    }
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// The rest of a quoted string (`""` is a quote) and what follows it.
fn quoted_string(text: &str) -> Option<(String, &str)> {
    let mut out = String::new();
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        if c != '"' {
            out.push(c);
        } else if text[at + 1..].starts_with('"') {
            out.push('"');
            chars.next();
        } else {
            return Some((out, &text[at + 1..]));
        }
    }
    None
}

#[derive(Debug)]
pub struct IntDict {
    max_len: usize,
    reject_long: bool,
    absolute: bool,
}

impl IntDict {
    pub(super) fn build(options: &[DictOption]) -> Result<Self> {
        let mut dict = IntDict { max_len: 6, reject_long: false, absolute: false };
        for option in options {
            match option.name.as_str() {
                "maxlen" => {
                    let n = atoi(option.string()?);
                    if n < 1 {
                        return Err(invalid("maxlen value has to be >= 1"));
                    }
                    dict.max_len = usize::try_from(n).unwrap_or(usize::MAX);
                }
                "rejectlong" => dict.reject_long = option.boolean()?,
                "absval" => dict.absolute = option.boolean()?,
                other => return Err(invalid(format!("unrecognized intdict parameter: \"{other}\""))),
            }
        }
        Ok(dict)
    }

    pub(super) fn lexize(&self, token: &str) -> Option<Vec<Lexeme>> {
        if token.is_empty() {
            return None;
        }
        let mut text = token;
        if self.absolute {
            text = text.strip_prefix(['+', '-']).unwrap_or(text);
        }
        if text.len() > self.max_len {
            if self.reject_long {
                return Some(Vec::new());
            }
            let mut end = self.max_len;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text = &text[..end];
        }
        Some(vec![Lexeme::new(text)])
    }
}

/// C's `atoi`: the digits the text starts with.
fn atoi(text: &str) -> i64 {
    let text = text.trim_start_matches(is_space);
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, text.strip_prefix('+').unwrap_or(text)),
    };
    let value = digits.bytes().take_while(u8::is_ascii_digit).fold(0i64, |n, d| {
        n.saturating_mul(10).saturating_add(i64::from(d - b'0')).min(i64::from(i32::MAX))
    });
    sign * value
}

#[derive(Debug)]
pub struct Xsyn {
    /// Word to the whole line it came from.
    words: BTreeMap<String, String>,
    keep_original: bool,
    keep_synonyms: bool,
}

impl Xsyn {
    pub(super) fn build(options: &[DictOption]) -> Result<Self> {
        let (mut match_original, mut keep_original) = (true, true);
        let (mut match_synonyms, mut keep_synonyms) = (false, true);
        let mut file = None;
        for option in options {
            match option.name.as_str() {
                "matchorig" => match_original = option.boolean()?,
                "keeporig" => keep_original = option.boolean()?,
                "matchsynonyms" => match_synonyms = option.boolean()?,
                "keepsynonyms" => keep_synonyms = option.boolean()?,
                "rules" => file = Some(option.string()?),
                other => return Err(invalid(format!("unrecognized xsyn parameter: \"{other}\""))),
            }
        }
        let mut words = BTreeMap::new();
        if let Some(file) = file {
            for line in files::read(file, "rules", "synonym")?.lines() {
                let line = lower(line);
                for (i, word) in line_words(&line).enumerate() {
                    if i > 0 || match_original {
                        words.entry(word.to_string()).or_insert_with(|| line.clone());
                    }
                    if !match_synonyms {
                        break;
                    }
                }
            }
        }
        Ok(Xsyn { words, keep_original, keep_synonyms })
    }

    pub(super) fn lexize(&self, token: &str) -> Option<Vec<Lexeme>> {
        let line = self.words.get(&lower(token))?;
        let mut out = Vec::new();
        for (i, word) in line_words(line).enumerate() {
            if i > 0 || self.keep_original {
                out.push(Lexeme::new(word));
            }
            if !self.keep_synonyms {
                break;
            }
        }
        Some(out)
    }
}

/// The words of a rules line, up to a comment.
fn line_words(line: &str) -> impl Iterator<Item = &str> {
    line.split(is_space).filter(|w| !w.is_empty()).take_while(|w| !w.starts_with('#'))
}
