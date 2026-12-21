//! The ispell template (`spell.c`): a word list whose entries name the affix rules they accept.
//! Reads the `ispell` affix format and the basic `hunspell` one; compound words are split.

use std::collections::{BTreeMap, BTreeSet};

use pgarbor_common::{PgError, Result};

use super::dict::{lower, Lexeme};

/// Longest word that is normalized, in bytes.
const MAX_WORD_BYTES: usize = 256;
/// Bound on the alternative compound splits of one word.
const MAX_SPLITS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Alone,
    Begin,
    Middle,
    Last,
}

/// One position of an affix condition.
#[derive(Debug)]
enum Class {
    Any,
    One(char),
    In(Vec<char>),
    NotIn(Vec<char>),
}

impl Class {
    fn accepts(&self, c: char) -> bool {
        match self {
            Class::Any => true,
            Class::One(want) => *want == c,
            Class::In(set) => set.contains(&c),
            Class::NotIn(set) => !set.contains(&c),
        }
    }
}

#[derive(Debug)]
struct Affix {
    flag: char,
    suffix: bool,
    /// May be combined with an affix of the other kind.
    cross: bool,
    compound_only: bool,
    /// Replaced by the affix in the surface form.
    strip: String,
    add: String,
    condition: Vec<Class>,
}

#[derive(Debug, Default)]
struct Entry {
    flags: BTreeSet<char>,
}

#[derive(Debug, Default)]
pub struct Ispell {
    words: BTreeMap<String, Entry>,
    /// Sorted by the length of the added string.
    affixes: Vec<Affix>,
    compound: Option<char>,
    only_compound: Option<char>,
}

fn condition(text: &str) -> Vec<Class> {
    let mut out = Vec::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '.' => Class::Any,
            '[' => {
                let mut set: Vec<char> = chars.by_ref().take_while(|&c| c != ']').collect();
                if set.first() == Some(&'^') {
                    set.remove(0);
                    Class::NotIn(set)
                } else {
                    Class::In(set)
                }
            }
            c => Class::One(c),
        });
    }
    out
}

impl Ispell {
    pub(super) fn load(dict: &str, affix: &str) -> Result<Ispell> {
        let mut out = Ispell::default();
        if affix.lines().any(|l| l.starts_with("SFX ") || l.starts_with("PFX ")) {
            out.read_hunspell(affix)?;
        } else {
            out.read_ispell(affix)?;
        }
        out.affixes.sort_by(|a, b| a.add.chars().count().cmp(&b.add.chars().count()).then_with(|| a.add.cmp(&b.add)));
        for line in dict.lines() {
            let line = line.split_whitespace().next().unwrap_or("");
            if line.is_empty() {
                continue;
            }
            let (word, flags) = line.split_once('/').unwrap_or((line, ""));
            out.words.entry(lower(word)).or_default().flags.extend(flags.chars());
        }
        Ok(out)
    }

    fn read_ispell(&mut self, text: &str) -> Result<()> {
        let mut section = None;
        let mut current: Option<(char, bool, bool)> = None;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let lowered = lower(line);
            let mut words = lowered.split_whitespace();
            match words.next() {
                Some("compoundwords") => {
                    if words.next() == Some("controlled") {
                        self.compound = line.split_whitespace().nth(2).and_then(|w| w.chars().next());
                    }
                }
                Some("suffixes") => section = Some(true),
                Some("prefixes") => section = Some(false),
                Some("flag") => {
                    let spec = line["flag".len()..].trim().trim_end_matches(':').trim_start();
                    let mut chars = spec.chars().peekable();
                    let (mut cross, mut only) = (false, false);
                    while let Some(&c) = chars.peek() {
                        match c {
                            '*' => cross = true,
                            '~' => only = true,
                            '\\' => {
                                chars.next();
                                break;
                            }
                            _ => break,
                        }
                        chars.next();
                    }
                    current = chars.next().map(|flag| (flag, cross, only));
                }
                _ => {
                    let (Some(suffix), Some((flag, cross, compound_only)), Some((mask, rule))) =
                        (section, current, line.split_once('>'))
                    else {
                        continue;
                    };
                    let rule: String = lower(rule).split_whitespace().collect();
                    let (strip, add) = match rule.strip_prefix('-').and_then(|r| r.split_once(',')) {
                        Some((strip, add)) => (strip.to_owned(), add.to_owned()),
                        None => (String::new(), rule),
                    };
                    let add = if add == "-" { String::new() } else { add };
                    let mask: String = lower(mask).split_whitespace().collect();
                    self.affixes.push(Affix {
                        flag,
                        suffix,
                        cross,
                        compound_only,
                        strip,
                        add,
                        condition: condition(&mask),
                    });
                }
            }
        }
        Ok(())
    }

    fn read_hunspell(&mut self, text: &str) -> Result<()> {
        let unread = |what: &str| PgError::unimplemented("CAT-EXT-TS", format!("hunspell affix directive {what}"));
        let mut cross_of = BTreeMap::new();
        for line in text.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            match fields.as_slice() {
                [] => {}
                [first, ..] if first.starts_with('#') => {}
                ["COMPOUNDFLAG", flag] => self.compound = flag.chars().next(),
                ["ONLYINCOMPOUND", flag] => self.only_compound = flag.chars().next(),
                [kind @ ("PFX" | "SFX"), flag, cross @ ("Y" | "N"), _count] => {
                    cross_of.insert((*kind, flag.chars().next()), *cross == "Y");
                }
                [kind @ ("PFX" | "SFX"), flag, strip, add, rest @ ..] => {
                    let (add, extra) = add.split_once('/').unwrap_or((add, ""));
                    let Some(flag) = flag.chars().next() else { continue };
                    let blank = |s: &str| if s == "0" { String::new() } else { lower(s) };
                    self.affixes.push(Affix {
                        flag,
                        suffix: *kind == "SFX",
                        cross: cross_of.get(&(*kind, Some(flag))).copied().unwrap_or(false),
                        compound_only: self.only_compound.is_some_and(|only| extra.contains(only)),
                        strip: blank(strip),
                        add: blank(add),
                        condition: condition(&lower(rest.first().copied().unwrap_or("."))),
                    });
                }
                [other, ..] => return Err(unread(other)),
            }
        }
        Ok(())
    }

    /// Whether `word` is a dictionary entry that takes `flag` and may stand as `part`.
    fn find(&self, word: &str, flags: &[char], part: Part) -> bool {
        self.words.get(word).is_some_and(|entry| {
            let compound = self.compound.is_some_and(|c| entry.flags.contains(&c));
            let only = self.only_compound.is_some_and(|c| entry.flags.contains(&c));
            let placed = if part == Part::Alone { !only } else { compound || only };
            placed && flags.iter().all(|flag| entry.flags.contains(flag))
        })
    }

    /// Undo `affix` on `word`, if it applies there.
    fn strip_affix(&self, word: &str, affix: &Affix, part: Part) -> Option<String> {
        let allowed = match part {
            Part::Alone => !affix.compound_only,
            Part::Begin => !affix.suffix,
            Part::Middle => false,
            Part::Last => affix.suffix,
        };
        if !allowed {
            return None;
        }
        let stem = if affix.suffix {
            format!("{}{}", word.strip_suffix(affix.add.as_str())?, affix.strip)
        } else {
            format!("{}{}", affix.strip, word.strip_prefix(affix.add.as_str())?)
        };
        let chars: Vec<char> = stem.chars().collect();
        let len = affix.condition.len();
        if chars.len() < len {
            return None;
        }
        let tail = if affix.suffix { &chars[chars.len() - len..] } else { &chars[..len] };
        affix.condition.iter().zip(tail).all(|(class, &c)| class.accepts(c)).then_some(stem)
    }

    /// The dictionary forms `word` can come from.
    fn forms(&self, word: &str, part: Part) -> Vec<String> {
        let mut out = Vec::new();
        if word.len() > MAX_WORD_BYTES {
            return out;
        }
        let mut push = |form: &str| {
            if out.last().is_none_or(|last| last != form) {
                out.push(form.to_owned());
            }
        };
        if self.find(word, &[], part) {
            push(word);
        }
        for prefix in self.affixes.iter().filter(|a| !a.suffix) {
            if let Some(stem) = self.strip_affix(word, prefix, part) {
                if self.find(&stem, &[prefix.flag], part) {
                    push(&stem);
                }
            }
        }
        for suffix in self.affixes.iter().filter(|a| a.suffix) {
            let Some(stem) = self.strip_affix(word, suffix, part) else { continue };
            if self.find(&stem, &[suffix.flag], part) {
                push(&stem);
            }
            for prefix in self.affixes.iter().filter(|a| !a.suffix) {
                let Some(both) = self.strip_affix(&stem, prefix, part) else { continue };
                // A cross-product pair needs no separate prefix flag on the entry.
                let cross = prefix.cross && suffix.cross;
                let flags: &[char] = if cross { &[] } else { std::slice::from_ref(&prefix.flag) };
                if self.find(&both, flags, part) {
                    push(&both);
                }
            }
        }
        out
    }

    /// Every way to read `word[start..]` as dictionary words (`SplitToVariants`). The first
    /// result follows the longest path; `probe` is the end of a word being extended.
    fn split(&self, word: &str, start: usize, probe: Option<usize>, head: &[String], out: &mut Vec<Vec<String>>) {
        if out.len() >= MAX_SPLITS {
            return;
        }
        let slot = out.len();
        out.push(Vec::new());
        let mut stems = head.to_vec();
        let mut begin = start;
        let ends: Vec<usize> = word.char_indices().map(|(i, c)| i + c.len_utf8()).collect();
        for &end in ends.iter().filter(|&&end| end > probe.unwrap_or(start)) {
            let Some(piece) = word.get(begin..end) else { break };
            let part = if begin == 0 {
                Part::Begin
            } else if end == word.len() {
                Part::Last
            } else {
                Part::Middle
            };
            let is_word = self.words.get(piece).is_some_and(|entry| {
                self.compound.is_some_and(|c| entry.flags.contains(&c))
                    || self.only_compound.is_some_and(|c| entry.flags.contains(&c))
            });
            if !is_word || part == Part::Begin && end == word.len() {
                continue;
            }
            if end == word.len() {
                break;
            }
            // Either the word goes on past this point (explored separately) or it ends here.
            self.split(word, begin, Some(end), &stems, out);
            stems.push(piece.to_owned());
            begin = end;
        }
        if let Some(rest) = word.get(begin..) {
            stems.push(rest.to_owned());
        }
        out[slot] = stems;
    }

    pub(super) fn normalize(&self, word: &str) -> Vec<Lexeme> {
        let mut out = Vec::new();
        let mut variant = 1;
        let forms = self.forms(word, Part::Alone);
        if !forms.is_empty() {
            out.extend(forms.into_iter().map(|form| Lexeme { variant, ..Lexeme::new(form) }));
            variant += 1;
        }
        if self.compound.is_none() || word.len() > MAX_WORD_BYTES {
            return out;
        }
        let mut splits = Vec::new();
        self.split(word, 0, None, &[], &mut splits);
        for stems in splits {
            let Some((last, head)) = stems.split_last().filter(|(_, head)| !head.is_empty()) else {
                continue;
            };
            for form in self.forms(last, Part::Last) {
                out.extend(head.iter().chain([&form]).map(|stem| Lexeme { variant, ..Lexeme::new(stem.clone()) }));
                variant = variant.saturating_add(1);
            }
        }
        out
    }
}
