//! The ispell template (`spell.c`): a word list whose entries name the affix rules they accept.
//! Reads the `ispell` affix format and the `hunspell` one (`FLAG long` and `num`, `AF` flag
//! aliases and the compound flags); compound words are split.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use pgarbor_common::{PgError, Result, SqlState};

use super::dict::{lower, Lexeme};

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

/// The regular expression of an affix condition, as far as the shipped files use it: characters, `.`,
/// bracket expressions, `{n}` and `*`.
fn condition(text: &str) -> Vec<Atom> {
    let mut out: Vec<Atom> = Vec::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let class = match c {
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
            '*' => {
                if let Some(last) = out.last_mut() {
                    last.star = true;
                }
                continue;
            }
            '{' => {
                let count: String = chars.by_ref().take_while(|&c| c != '}').collect();
                let count = count.parse::<usize>().unwrap_or(1).clamp(1, MAX_WORD_BYTES);
                if let Some(Atom { class: Class::One(c), star }) = out.last() {
                    let (c, star) = (*c, *star);
                    out.extend((1..count).map(|_| Atom { class: Class::One(c), star }));
                }
                continue;
            }
            c => Class::One(c),
        };
        out.push(Atom { class, star: false });
    }
    out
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
        let mut aliases = None;
        if affix.lines().any(|l| l.starts_with("SFX ") || l.starts_with("PFX ")) {
            aliases = out.read_hunspell(affix)?;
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
        let mut listed = Vec::new();
        for line in dict.lines() {
            // `NIImportDictionary`: the flags follow the first '/', the word ends at a space.
            let (word, flags) = line.split_once('/').unwrap_or((line, ""));
            let word = word.split(char::is_whitespace).next().unwrap_or("");
            if word.is_empty() {
                continue;
            }
            let flags = &flags[..flags.find(|c: char| !c.is_ascii_graphic()).unwrap_or(flags.len())];
            let flags = match &aliases {
                Some(aliases) => resolve_alias(aliases, flags)?,
                None => flags,
            };
            listed.push((lower(word), flags));
        }
        // PostgreSQL reads the flags in the order of the words.
        listed.sort_by(|a, b| a.0.cmp(&b.0));
        for (word, flags) in listed {
            out.add_word(word, flags)?;
        }
        out.find_compound_affixes();
        Ok(out)
    }

    fn compound_bits(&self, set: &str) -> Result<u8> {
        if self.compound_flags.is_empty() {
            return Ok(0);
        }
        let flags = self.mode.split(set)?;
        Ok(flags.iter().fold(0, |bits, flag| bits | self.compound_flags.get(flag).copied().unwrap_or(0)))
    }

    /// `mkSPNode`: the entries of a word listed twice are merged.
    fn add_word(&mut self, word: String, set: &str) -> Result<()> {
        let flags = self.mode.split(set)?;
        let new = self.compound_bits(set)?;
        let entry = self.words.entry(word.into_bytes());
        let listed = matches!(entry, std::collections::btree_map::Entry::Occupied(_));
        let entry = entry.or_default();
        // A word is only for compounds if each of its listings says so.
        let clear_only = listed && entry.compound & new & ONLY_IN_COMPOUND == 0;
        entry.flags.extend(flags);
        entry.compound |= new;
        if entry.compound & ONLY_IN_COMPOUND != 0 && entry.compound & COMPOUND == 0 {
            entry.compound |= COMPOUND;
        }
        if clear_only {
            entry.compound &= !ONLY_IN_COMPOUND;
        }
        Ok(())
    }

    fn find_compound_affixes(&mut self) {
        let used: HashSet<&String> = self.words.values().flat_map(|w| &w.flags).collect();
        let mut found: Vec<(String, bool)> = self
            .affixes
            .iter()
            .filter(|a| a.compound & COMPOUND != 0 && !a.add.is_empty() && used.contains(&a.flag))
            .map(|a| (a.add.clone(), a.suffix))
            .collect();
        // Prefixes first, each kind in the order of its strings; one that starts with the one before adds nothing.
        found.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        found.dedup_by(|next, kept| next.1 == kept.1 && next.0.starts_with(kept.0.as_str()));
        self.compound_affixes = found;
    }

    fn add_affix(&mut self, mut affix: Affix) {
        if affix.compound & (ONLY_IN_COMPOUND | PERMIT) != 0 && affix.compound & COMPOUND == 0 {
            affix.compound |= COMPOUND;
        }
        self.affixes.push(affix);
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
                        if let Some(flag) = line.split_whitespace().nth(2).and_then(|w| w.chars().next()) {
                            self.compound_flags.insert(flag.to_string(), COMPOUND);
                        }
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
                    let compound = if compound_only { ONLY_IN_COMPOUND } else { 0 };
                    let condition = condition(&mask);
                    self.add_affix(Affix { flag: flag.to_string(), suffix, cross, compound, strip, add, condition });
                }
            }
        }
        Ok(())
    }

    /// `NIImportOOAffixes`. Returns the flag sets of the `AF` lines, which stand for them by number.
    fn read_hunspell<'t>(&mut self, text: &'t str) -> Result<Option<Vec<&'t str>>> {
        // The flag mode and the compound flags may follow their use.
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let (Some(directive), Some(value)) = (fields.next(), fields.next()) else { continue };
            if line.starts_with(char::is_whitespace) {
                continue;
            }
            let bits = match directive {
                "COMPOUNDFLAG" => COMPOUND,
                "COMPOUNDBEGIN" => BEGIN,
                "COMPOUNDLAST" | "COMPOUNDEND" => LAST,
                "COMPOUNDMIDDLE" => MIDDLE,
                "ONLYINCOMPOUND" => ONLY_IN_COMPOUND,
                "COMPOUNDPERMITFLAG" => PERMIT,
                "COMPOUNDFORBIDFLAG" => FORBID,
                "FLAG" => {
                    self.mode = match value {
                        "long" => FlagMode::Long,
                        "num" => FlagMode::Num,
                        "default" => FlagMode::Char,
                        _ => return Err(config_error("Ispell dictionary supports only \"default\", \"long\", and \"num\" flag values")),
                    };
                    continue;
                }
                _ => continue,
            };
            *self.compound_flags.entry(value.to_owned()).or_default() |= bits;
        }
        let mut aliases: Option<Vec<&str>> = None;
        let mut cross = false;
        let mut suffix = false;
        for line in text.lines() {
            if line.starts_with(char::is_whitespace) {
                continue;
            }
            let fields: Vec<&str> = line.split_whitespace().take_while(|f| !f.starts_with('#')).take(5).collect();
            let Some(kind) = fields.first().map(|f| lower(f)) else { continue };
            if kind == "af" {
                // The first line gives their number; alias 0 is the empty set.
                match &mut aliases {
                    None => aliases = Some(vec![""]),
                    Some(aliases) => aliases.extend(fields.get(1)),
                }
                continue;
            }
            if kind != "sfx" && kind != "pfx" {
                continue;
            }
            match fields.as_slice() {
                [_, _, flag, _] => {
                    suffix = kind == "sfx";
                    cross = flag.eq_ignore_ascii_case("y");
                }
                [_, flag, strip, add, mask] => {
                    let (add, extra) = add.split_once('/').unwrap_or((add, ""));
                    let extra = match &aliases {
                        Some(aliases) if !extra.is_empty() => resolve_alias(aliases, extra)?,
                        _ => extra,
                    };
                    let blank = |s: &str| if s == "0" { String::new() } else { lower(s) };
                    let compound = self.compound_bits(extra)?;
                    let mask = lower(mask);
                    let condition = if mask == "." { Vec::new() } else { condition(&mask) };
                    let affix = Affix { flag: (*flag).to_owned(), suffix, cross, compound, strip: blank(strip), add: blank(add), condition };
                    self.add_affix(affix);
                }
                _ => {}
            }
        }
        Ok(aliases)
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
            if let Some(stem) = self.strip_affix(word, prefix, part, None) {
                if self.find(&stem, Some(&prefix.flag), part) {
                    push(&stem);
                }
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

/// `getAffixFlagSet`: the flag set the alias number `text` stands for.
fn resolve_alias<'t>(aliases: &[&'t str], text: &str) -> Result<&'t str> {
    if text.is_empty() {
        return Ok("");
    }
    let number: usize = text.parse().map_err(|_| config_error(&format!("invalid affix alias \"{text}\"")))?;
    aliases.get(number).copied().ok_or_else(|| config_error(&format!("invalid affix alias \"{text}\"")))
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
