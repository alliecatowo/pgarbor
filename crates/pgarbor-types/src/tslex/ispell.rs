//! The ispell template (`spell.c`): a word list whose entries name the affix rules they accept.
//! Reads the `ispell` affix format and the `hunspell` one (`FLAG long` and `num`, `AF` flag
//! aliases and the compound flags); compound words are split.

use std::collections::{BTreeMap, HashMap, HashSet};

use pgarbor_common::{PgError, Result, SqlState};

use super::dict::{lower, Lexeme};

#[path = "ispell_load.rs"]
mod load;

/// Longest word that is normalized, in bytes.
const MAX_WORD_BYTES: usize = 256;
/// Bound on the alternative compound splits of one word and on the lexemes of one word.
const MAX_SPLITS: usize = 1024;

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

/// A class of the condition of an affix, repeated any number of times after `*`.
#[derive(Debug)]
struct Atom {
    class: Class,
    star: bool,
}

/// What a word or affix may do in a compound word. A word looked up on its own asks for none.
const ONLY_IN_COMPOUND: u8 = 0x01;
const BEGIN: u8 = 0x02;
const MIDDLE: u8 = 0x04;
const LAST: u8 = 0x08;
const COMPOUND: u8 = BEGIN | MIDDLE | LAST;
const PERMIT: u8 = 0x10;
const FORBID: u8 = 0x20;

/// How a set of flags is spelled (`FLAG`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FlagMode {
    #[default]
    Char,
    Long,
    Num,
}

impl FlagMode {
    /// `getNextFlagFromString` over a whole set.
    fn split(self, set: &str) -> Result<Vec<String>> {
        Ok(match self {
            FlagMode::Char => set.chars().map(String::from).collect(),
            FlagMode::Long => {
                let chars: Vec<char> = set.chars().collect();
                if let [odd] = chars.chunks_exact(2).remainder() {
                    return Err(config_error(&format!("invalid affix flag \"{odd}\" with \"long\" flag value")));
                }
                chars.chunks(2).map(|c| c.iter().collect()).collect()
            }
            FlagMode::Num => {
                let number = |n: &str| {
                    let n = n.trim();
                    n.parse::<u32>().map(|n| n.to_string()).map_err(|_| config_error(&format!("invalid affix flag \"{n}\"")))
                };
                if set.is_empty() { Vec::new() } else { set.split(',').map(number).collect::<Result<_>>()? }
            }
        })
    }
}

#[derive(Debug)]
struct Affix {
    flag: String,
    suffix: bool,
    /// May be combined with an affix of the other kind.
    cross: bool,
    /// Compound bits.
    compound: u8,
    /// Replaced by the affix in the surface form.
    strip: String,
    add: String,
    /// What the dictionary form must end with (or start with, for a prefix).
    condition: Vec<Atom>,
}

#[derive(Debug, Default)]
struct Entry {
    flags: HashSet<String>,
    compound: u8,
}

#[derive(Debug, Default)]
pub struct Ispell {
    mode: FlagMode,
    words: BTreeMap<Vec<u8>, Entry>,
    /// Sorted by the length of the added string.
    affixes: Vec<Affix>,
    /// The compound bits each flag gives. Words are split only if there are any.
    compound_flags: HashMap<String, u8>,
    /// The affix strings that may stand inside a compound word, each with whether it is a suffix.
    compound_affixes: Vec<(String, bool)>,
}

/// Whether `atoms` match a run of `chars` from its start, both taken in the order the iterators give.
fn matches_at(atoms: &[Atom], chars: &[char], backwards: bool) -> bool {
    let Some((atom, later)) = (if backwards { atoms.split_last() } else { atoms.split_first() }) else { return true };
    let (first, rest) = match if backwards { chars.split_last() } else { chars.split_first() } {
        Some((&c, rest)) => (Some(c), rest),
        None => (None, chars),
    };
    let takes = first.is_some_and(|c| atom.class.accepts(c));
    if !atom.star {
        return takes && matches_at(later, rest, backwards);
    }
    matches_at(later, chars, backwards) || takes && matches_at(atoms, rest, backwards)
}

impl Ispell {
    pub(super) fn load(dict: &str, affix: &str) -> Result<Ispell> {
        load::load(dict, affix)
    }

    /// `FindWord`: whether `word` is a dictionary entry that takes `flag` and may stand as `part` (compound bits,
    /// 0 for a word on its own).
    fn find(&self, word: &str, flag: Option<&str>, part: u8) -> bool {
        self.words.get(word.as_bytes()).is_some_and(|entry| {
            let placed = if part == 0 { entry.compound & ONLY_IN_COMPOUND == 0 } else { entry.compound & part != 0 };
            placed && flag.is_none_or(|flag| entry.flags.contains(flag))
        })
    }

    /// `CheckAffix`: undo `affix` on `word`, if it applies there. `base` is the part of the word that
    /// a suffix undone before has not changed.
    fn strip_affix(&self, word: &str, affix: &Affix, part: u8, base: Option<usize>) -> Option<String> {
        let allowed = match part {
            0 => affix.compound & ONLY_IN_COMPOUND == 0,
            BEGIN => affix.compound & FORBID == 0 && (affix.compound & BEGIN != 0 || !affix.suffix),
            MIDDLE => affix.compound & FORBID == 0 && affix.compound & MIDDLE != 0,
            _ => affix.compound & FORBID == 0 && (affix.compound & LAST != 0 || affix.suffix),
        };
        if !allowed {
            return None;
        }
        let stem = if affix.suffix {
            word.strip_suffix(affix.add.as_str()).map(|rest| format!("{rest}{}", affix.strip))
        } else if base.is_some_and(|base| base + affix.strip.len() <= affix.add.len()) {
            None
        } else {
            word.strip_prefix(affix.add.as_str()).map(|rest| format!("{}{rest}", affix.strip))
        };
        let stem = stem?;
        let chars: Vec<char> = stem.chars().collect();
        matches_at(&affix.condition, &chars, affix.suffix).then_some(stem)
    }

    /// `NormalizeSubWord`: the dictionary forms `word` can come from.
    fn forms(&self, word: &str, part: u8) -> Vec<String> {
        let mut out = Vec::new();
        if word.len() > MAX_WORD_BYTES {
            return out;
        }
        let mut push = |form: &str| {
            if out.len() < MAX_SPLITS && out.last().is_none_or(|last| last != form) {
                out.push(form.to_owned());
            }
        };
        if self.find(word, None, part) {
            push(word);
        }
        for prefix in self.affixes.iter().filter(|a| !a.suffix) {
            if let Some(stem) = self.strip_affix(word, prefix, part, None)
                && self.find(&stem, Some(&prefix.flag), part) {
                    push(&stem);
                }
        }
        for suffix in self.affixes.iter().filter(|a| a.suffix) {
            let Some(stem) = self.strip_affix(word, suffix, part, None) else { continue };
            if self.find(&stem, Some(&suffix.flag), part) {
                push(&stem);
            }
            let base = word.len() - suffix.add.len();
            for prefix in self.affixes.iter().filter(|a| !a.suffix) {
                let Some(both) = self.strip_affix(&stem, prefix, part, Some(base)) else { continue };
                // A cross-product pair needs no separate prefix flag on the entry.
                let flag = (!(prefix.cross && suffix.cross)).then_some(prefix.flag.as_str());
                if self.find(&both, flag, part) {
                    push(&both);
                }
            }
        }
        out
    }

    /// `CheckCompoundAffixes`: the next of the compound affixes from `next` on that `rest` starts with
    /// (`in_place`) or contains, as the number of bytes of `rest` it adds to the part before it.
    fn compound_affix(&self, next: &mut usize, rest: &[u8], in_place: bool) -> Option<usize> {
        while let Some((affix, suffix)) = self.compound_affixes.get(*next) {
            *next += 1;
            let affix = affix.as_bytes();
            if rest.len() <= affix.len() {
                continue;
            }
            let at = if in_place {
                rest.starts_with(affix).then_some(0)
            } else {
                rest.windows(affix.len()).position(|w| w == affix)
            };
            if let Some(at) = at {
                return Some(if *suffix { at + affix.len() } else { 0 });
            }
        }
        None
    }

    fn is_word_prefix(&self, prefix: &[u8]) -> bool {
        self.words.range(prefix.to_vec()..).next().is_some_and(|(word, _)| word.starts_with(prefix))
    }

    /// `SplitToVariants`: every way to read `word[start..]` as dictionary words after `head`. `probe` is the
    /// end of a word that is being extended.
    fn split(&self, word: &str, start: usize, probe: Option<usize>, head: &[String], out: &mut Vec<Vec<String>>) {
        if out.len() >= MAX_SPLITS {
            return;
        }
        let slot = out.len();
        out.push(Vec::new());
        let bytes = word.as_bytes();
        let piece = |from: usize, to: usize| String::from_utf8_lossy(bytes.get(from..to).unwrap_or_default()).into_owned();
        let mut stems = head.to_vec();
        let mut start = start;
        let min = probe.unwrap_or(start);
        let mut level = min;
        let mut in_trie = true;
        let mut probed = vec![false; bytes.len()];
        while level < bytes.len() {
            let mut next = 0;
            loop {
                if level <= start {
                    break;
                }
                let Some(more) = self.compound_affix(&mut next, &bytes[level..], in_trie) else { break };
                let end = level + more;
                if end == start || probed[end - 1] || end - 1 <= min || end - start >= MAX_WORD_BYTES {
                    continue;
                }
                let part = if level == 0 {
                    BEGIN
                } else if level == bytes.len() - 1 {
                    LAST
                } else {
                    MIDDLE
                };
                let Some(text) = word.get(start..end) else { continue };
                let forms = self.forms(text, part);
                if !forms.is_empty() {
                    probed[end - 1] = true;
                    let mut longer = stems.clone();
                    longer.extend(forms);
                    self.split(word, end, None, &longer, out);
                }
            }
            if !in_trie {
                break;
            }
            let prefix = &bytes[start..=level];
            in_trie = self.is_word_prefix(prefix);
            if in_trie {
                let part = if start == 0 {
                    BEGIN
                } else if level == bytes.len() - 1 {
                    LAST
                } else {
                    MIDDLE
                };
                let is_word = self.words.get(prefix).is_some_and(|entry| entry.compound & part != 0);
                if is_word && !probed[level] && level > min {
                    if bytes.len() == level + 1 {
                        break;
                    }
                    // Either the word goes on past this point (explored separately) or it ends here.
                    self.split(word, start, Some(level), &stems, out);
                    level += 1;
                    stems.push(piece(start, level));
                    start = level;
                    continue;
                }
            }
            level += 1;
        }
        stems.push(piece(start, bytes.len()));
        out[slot] = stems;
    }

    pub(super) fn normalize(&self, word: &str) -> Vec<Lexeme> {
        let mut out = Vec::new();
        let mut variant = 1;
        for form in self.forms(word, 0) {
            out.push(Lexeme { variant, ..Lexeme::new(form) });
            variant += 1;
        }
        if self.compound_flags.is_empty() || word.len() > MAX_WORD_BYTES {
            return out;
        }
        let mut splits = Vec::new();
        self.split(word, 0, None, &[], &mut splits);
        for stems in splits {
            let Some((last, head)) = stems.split_last().filter(|(_, head)| !head.is_empty()) else {
                continue;
            };
            for form in self.forms(last, LAST) {
                if out.len() >= MAX_SPLITS {
                    break;
                }
                out.extend(head.iter().chain([&form]).map(|stem| Lexeme { variant, ..Lexeme::new(stem.clone()) }));
                variant = variant.saturating_add(1);
            }
        }
        out
    }
}

fn config_error(message: &str) -> PgError {
    PgError::new(SqlState::from_code("F0000").unwrap_or(SqlState::INTERNAL_ERROR), message)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What PostgreSQL 18.6 gives for its sample files with numbered flags.
    #[test]
    fn hunspell_numbered_flags_and_compounds() -> Result<()> {
        let dict = include_str!("data/hunspell_sample_num.dict");
        let ispell = Ispell::load(dict, include_str!("data/hunspell_sample_num.affix"))?;
        let words = |word: &str| ispell.normalize(word).into_iter().map(|l| l.text).collect::<Vec<_>>();
        assert_eq!(words("rebooked"), ["book"]);
        assert_eq!(words("footballklubber"), ["footballklubber", "foot", "ball", "klubber", "football", "klubber"]);
        Ok(())
    }
}
