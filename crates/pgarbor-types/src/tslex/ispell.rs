//! The ispell template (`spell.c`): a word list whose entries name the affix rules they accept.
//! Reads the `ispell` affix format and the basic `hunspell` one; compound words are split.

use std::cmp::Ordering;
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
    /// Every listing of the word restricts it to compounds.
    only_compound: bool,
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

/// PostgreSQL's `qsort` (`sort_template.h`), which is not stable.
fn pg_qsort<T>(mut a: &mut [T], cmp: &impl Fn(&T, &T) -> Ordering) {
    let med3 = |a: &[T], x: usize, y: usize, z: usize| {
        if cmp(&a[x], &a[y]).is_lt() {
            if cmp(&a[y], &a[z]).is_lt() {
                y
            } else if cmp(&a[x], &a[z]).is_lt() {
                z
            } else {
                x
            }
        } else if cmp(&a[y], &a[z]).is_gt() {
            y
        } else if cmp(&a[x], &a[z]).is_lt() {
            x
        } else {
            z
        }
    };
    loop {
        let n = a.len();
        if n < 7 {
            for m in 1..n {
                let mut l = m;
                while l > 0 && cmp(&a[l - 1], &a[l]).is_gt() {
                    a.swap(l, l - 1);
                    l -= 1;
                }
            }
            return;
        }
        if a.windows(2).all(|pair| !cmp(&pair[0], &pair[1]).is_gt()) {
            return;
        }
        let mut m = n / 2;
        if n > 7 {
            let (mut l, mut r) = (0, n - 1);
            if n > 40 {
                let d = n / 8;
                l = med3(a, l, l + d, l + 2 * d);
                m = med3(a, m - d, m, m + d);
                r = med3(a, r - 2 * d, r - d, r);
            }
            m = med3(a, l, m, r);
        }
        a.swap(0, m);
        // The pivot is at 0; `c` and `d` stay at or above 0 because `b` starts at 1.
        let (mut pa, mut b, mut c, mut d) = (1, 1, n - 1, n - 1);
        loop {
            while b <= c {
                let r = cmp(&a[b], &a[0]);
                if r.is_gt() {
                    break;
                }
                if r.is_eq() {
                    a.swap(pa, b);
                    pa += 1;
                }
                b += 1;
            }
            while b <= c {
                let r = cmp(&a[c], &a[0]);
                if r.is_lt() {
                    break;
                }
                if r.is_eq() {
                    a.swap(c, d);
                    d -= 1;
                }
                c -= 1;
            }
            if b > c {
                break;
            }
            a.swap(b, c);
            b += 1;
            c -= 1;
        }
        // Bring the elements equal to the pivot from both ends to the middle.
        let head = pa.min(b - pa);
        for i in 0..head {
            a.swap(i, b - head + i);
        }
        let tail = (d - c).min(n - d - 1);
        for i in 0..tail {
            a.swap(b + i, n - tail + i);
        }
        let (less, greater) = (b - pa, d - c);
        let (left, rest) = a.split_at_mut(less);
        let start = rest.len() - greater;
        let right = &mut rest[start..];
        if less <= greater {
            pg_qsort(left, cmp);
            a = right;
        } else {
            pg_qsort(right, cmp);
            a = left;
        }
    }
}

impl Ispell {
    pub(super) fn load(dict: &str, affix: &str) -> Result<Ispell> {
        let mut out = Ispell::default();
        if affix.lines().any(|l| l.starts_with("SFX ") || l.starts_with("PFX ")) {
            out.read_hunspell(affix)?;
        } else {
            out.read_ispell(affix)?;
        }
        // The order of rules that add the same string is the order of the lexemes they yield, and
        // `NISortAffixes` leaves it to `qsort`. Ordering by length afterwards is stable.
        pg_qsort(&mut out.affixes, &|a, b| {
            a.suffix.cmp(&b.suffix).then_with(|| match a.suffix {
                true => a.add.bytes().rev().cmp(b.add.bytes().rev()),
                false => a.add.cmp(&b.add),
            })
        });
        out.affixes.sort_by(|a, b| a.add.chars().count().cmp(&b.add.chars().count()).then_with(|| a.add.cmp(&b.add)));
        for line in dict.lines() {
            // `NIImportDictionary`: the flags follow the first '/', the word ends at a space.
            let (word, flags) = line.split_once('/').unwrap_or((line, ""));
            let word = word.split(char::is_whitespace).next().unwrap_or("");
            if word.is_empty() {
                continue;
            }
            let flags: BTreeSet<char> = flags.chars().take_while(char::is_ascii_graphic).collect();
            let only = out.only_compound.is_some_and(|c| flags.contains(&c));
            // Listings that differ only in case are one entry (`mkSPNode`).
            let entry = out.words.entry(lower(word)).or_insert_with(|| Entry { flags: BTreeSet::new(), only_compound: true });
            entry.flags.extend(flags);
            entry.only_compound &= only;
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
        let mut cross_of = BTreeMap::new();
        for line in text.lines() {
            // A comment may end any line.
            let fields: Vec<&str> = line.split_whitespace().take_while(|f| !f.starts_with('#')).collect();
            let Some(&first) = fields.first() else { continue };
            // Directives that change what a word means and are not read here. `FLAG default`
            // is what is read; `NIImportOOAffixes` skips every other directive it does not name.
            let changes_meaning = ["COMPOUNDBEGIN", "COMPOUNDMIDDLE", "COMPOUNDEND", "COMPOUNDLAST", "COMPOUNDPERMITFLAG", "COMPOUNDFORBIDFLAG"]
                .iter()
                .any(|name| first.starts_with(name))
                || first.eq_ignore_ascii_case("AF")
                || first == "FLAG" && fields.get(1) != Some(&"default");
            if changes_meaning {
                return Err(PgError::unimplemented("CAT-EXT-TS", format!("hunspell affix directive {first}")));
            }
            if first.starts_with("COMPOUNDFLAG") {
                self.compound = fields.get(1).and_then(|flag| flag.chars().next());
            } else if first.starts_with("ONLYINCOMPOUND") {
                self.only_compound = fields.get(1).and_then(|flag| flag.chars().next());
            }
            let suffix = first.eq_ignore_ascii_case("SFX");
            if !suffix && !first.eq_ignore_ascii_case("PFX") {
                continue;
            }
            match fields.as_slice() {
                // The header of a flag's rules.
                [_, flag, cross, _count] => {
                    cross_of.insert((suffix, flag.chars().next()), cross.eq_ignore_ascii_case("Y"));
                }
                [_, flag, strip, add, mask, ..] => {
                    let (add, extra) = add.split_once('/').unwrap_or((add, ""));
                    let Some(flag) = flag.chars().next() else { continue };
                    let blank = |s: &str| if s == "0" { String::new() } else { lower(s) };
                    self.affixes.push(Affix {
                        flag,
                        suffix,
                        cross: cross_of.get(&(suffix, Some(flag))).copied().unwrap_or(false),
                        compound_only: self.only_compound.is_some_and(|only| extra.contains(only)),
                        strip: blank(strip),
                        add: blank(add),
                        condition: condition(&lower(mask)),
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Whether `word` is a dictionary entry that takes `flag` and may stand as `part`.
    fn find(&self, word: &str, flags: &[char], part: Part) -> bool {
        self.words.get(word).is_some_and(|entry| {
            let compound = self.compound.is_some_and(|c| entry.flags.contains(&c));
            let restricted = self.only_compound.is_some_and(|c| entry.flags.contains(&c));
            let placed = if part == Part::Alone { !entry.only_compound } else { compound || restricted };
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
                // `CheckAffix`: the prefix must not be all the suffix left of the word.
                if word.len().saturating_sub(suffix.add.len()) + prefix.strip.len() <= prefix.add.len() {
                    continue;
                }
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
        // Either directive turns compound splitting on.
        if (self.compound.is_none() && self.only_compound.is_none()) || word.len() > MAX_WORD_BYTES {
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
