//! Loading, parsing, sorting, and compound-affix extraction for [`Ispell`].

use std::cmp::Ordering;
use std::collections::HashSet;

use pgarbor_common::Result;

use super::{
    config_error, lower, Affix, Atom, Class, FlagMode, Ispell, BEGIN, COMPOUND, FORBID, LAST,
    MAX_WORD_BYTES, MIDDLE, ONLY_IN_COMPOUND, PERMIT,
};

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
                    out.extend(std::iter::repeat_with(|| Atom { class: Class::One(c), star }).take(count - 1));
                }
                continue;
            }
            c => Class::One(c),
        };
        out.push(Atom { class, star: false });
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

impl Ispell {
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
                    if words.next() == Some("controlled")
                        && let Some(flag) = line.split_whitespace().nth(2).and_then(|w| w.chars().next()) {
                            self.compound_flags.insert(flag.to_string(), COMPOUND);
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
}

/// `getAffixFlagSet`: the flag set the alias number `text` stands for.
fn resolve_alias<'t>(aliases: &[&'t str], text: &str) -> Result<&'t str> {
    if text.is_empty() {
        return Ok("");
    }
    let number: usize = text.parse().map_err(|_| config_error(&format!("invalid affix alias \"{text}\"")))?;
    aliases.get(number).copied().ok_or_else(|| config_error(&format!("invalid affix alias \"{text}\"")))
}
