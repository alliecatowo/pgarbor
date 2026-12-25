//! `fuzzystrmatch`: `fuzzystrmatch.c`, `levenshtein.c` and `daitch_mokotoff.c`; Double Metaphone is in
//! [`dmetaphone`](super::dmetaphone).

use pgarbor_common::{PgError, Result, SqlState};

use super::daitch_mokotoff_table::{LATIN1_UPPER, LETTERS};
use super::{array_of, dmetaphone, int4, scalar, text, Output};
use crate::datum::Datum;
use crate::oids;

pub fn call(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    let distance = |costs: Costs, max: Option<i32>| -> Result<Option<Output>> {
        scalar(Datum::Int4(levenshtein(text(args, 0)?, text(args, 1)?, costs, max)?))
    };
    let costs = || -> Result<Costs> {
        Ok(Costs { insert: int4(args, 2)?.into(), delete: int4(args, 3)?.into(), substitute: int4(args, 4)?.into() })
    };
    const ONE: Costs = Costs { insert: 1, delete: 1, substitute: 1 };
    match symbol {
        "levenshtein" => distance(ONE, None),
        "levenshtein_with_costs" => distance(costs()?, None),
        "levenshtein_less_equal" => distance(ONE, Some(int4(args, 2)?)),
        "levenshtein_less_equal_with_costs" => distance(costs()?, Some(int4(args, 5)?)),
        "metaphone" => scalar(Datum::text(metaphone(text(args, 0)?, args)?)),
        "soundex" => scalar(Datum::text(soundex(text(args, 0)?))),
        "difference" => {
            let (a, b) = (soundex(text(args, 0)?), soundex(text(args, 1)?));
            let same = (0..4).filter(|&i| a.as_bytes().get(i) == b.as_bytes().get(i)).count();
            scalar(Datum::Int4(same as i32))
        }
        "dmetaphone" => scalar(Datum::text(dmetaphone::codes(text(args, 0)?).0)),
        "dmetaphone_alt" => scalar(Datum::text(dmetaphone::codes(text(args, 0)?).1)),
        "daitch_mokotoff" => scalar(match daitch_mokotoff(text(args, 0)?) {
            Some(codes) => array_of(oids::TEXT, codes.into_iter().map(Datum::text).collect()),
            None => Datum::Null,
        }),
        _ => Ok(None),
    }
}

#[derive(Clone, Copy)]
struct Costs {
    insert: i64,
    delete: i64,
    substitute: i64,
}

fn result(distance: i64) -> Result<i32> {
    i32::try_from(distance)
        .map_err(|_| PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "levenshtein distance out of range"))
}

/// `varstr_levenshtein[_less_equal]`: with `max`, only a band of the table is filled, and a distance
/// above `max` is reported as whatever that leaves, as PostgreSQL does.
fn levenshtein(source: &str, target: &str, mut costs: Costs, max: Option<i32>) -> Result<i32> {
    const LIMIT: usize = 255;
    let count = |s: &str| s.chars().count();
    let (m, n) = (count(source), count(target));
    if m == 0 {
        return result((n as i64).saturating_mul(costs.insert));
    }
    if n == 0 {
        return result((m as i64).saturating_mul(costs.delete));
    }
    if m > LIMIT || n > LIMIT {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("levenshtein argument exceeds maximum length of {LIMIT} characters"),
        ));
    }
    let source: Vec<char> = source.chars().collect();
    let mut max = i64::from(max.unwrap_or(-1));
    let (mut start, mut stop) = (0, m + 1);
    if max >= 0 {
        let net = n as i64 - m as i64;
        let least = if net < 0 { -net * costs.delete } else { net * costs.insert };
        if least > max {
            return result(max + 1);
        }
        if costs.insert + costs.delete < costs.substitute {
            costs.substitute = costs.insert + costs.delete;
        }
        if max >= least + costs.substitute * m.min(n) as i64 {
            max = -1;
        } else if costs.insert + costs.delete > 0 {
            let best = if net < 0 { -net } else { 0 };
            let column = best + (max - least) / (costs.insert + costs.delete) + 1;
            stop = column.clamp(0, m as i64 + 1) as usize;
        }
    }
    let (m, n) = (m + 1, n + 1);
    let mut previous = vec![0i64; m];
    let mut current = vec![0i64; m];
    for (i, cell) in previous.iter_mut().enumerate().take(stop).skip(start) {
        *cell = i as i64 * costs.delete;
    }
    for (j, y) in (1..n).zip(target.chars()) {
        if stop < m {
            previous[stop] = max + 1;
            stop += 1;
        }
        let first = if start == 0 {
            current[0] = j as i64 * costs.insert;
            1
        } else {
            start
        };
        for i in first..stop {
            let insert = previous[i] + costs.insert;
            let delete = current[i - 1] + costs.delete;
            let substitute = previous[i - 1] + if source[i - 1] == y { 0 } else { costs.substitute };
            current[i] = insert.min(delete).min(substitute);
        }
        std::mem::swap(&mut previous, &mut current);
        if max >= 0 {
            let zero = j as i64 - (n - m) as i64;
            let reach = |i: usize, value: i64| {
                let net = i as i64 - zero;
                value + if net > 0 { net * costs.insert } else { -net * costs.delete }
            };
            while stop > 0 && reach(stop - 1, previous[stop - 1]) > max {
                stop -= 1;
            }
            while start < stop && reach(start, previous[start]) > max {
                previous[start] = max + 1;
                current[start] = max + 1;
                start += 1;
            }
            if start >= stop {
                return result(max + 1);
            }
        }
    }
    result(previous[m - 1])
}

/// `_soundex`; empty when the text has no letter.
fn soundex(input: &str) -> String {
    const CODES: &[u8; 26] = b"01230120022455012623010202";
    let code = |b: u8| match b.to_ascii_uppercase() {
        c @ b'A'..=b'Z' => CODES[usize::from(c - b'A')],
        c => c,
    };
    let bytes = input.as_bytes();
    let Some(first) = bytes.iter().position(u8::is_ascii_alphabetic) else { return String::new() };
    let mut out = String::from(char::from(bytes[first].to_ascii_uppercase()));
    for i in first + 1..bytes.len() {
        if out.len() >= 4 {
            break;
        }
        let digit = code(bytes[i]);
        if bytes[i].is_ascii_alphabetic() && digit != code(bytes[i - 1]) && digit != b'0' {
            out.push(char::from(digit));
        }
    }
    while out.len() < 4 {
        out.push('0');
    }
    out
}

fn metaphone(word: &str, args: &[Datum]) -> Result<String> {
    const LIMIT: usize = 255;
    let invalid = |m: String| PgError::new(SqlState::INVALID_PARAMETER_VALUE, m);
    if word.is_empty() {
        return Ok(String::new());
    }
    if word.len() > LIMIT {
        return Err(invalid(format!("argument exceeds the maximum length of {LIMIT} bytes")));
    }
    let wanted = int4(args, 1)?;
    if wanted > LIMIT as i32 {
        return Err(invalid(format!("output exceeds the maximum length of {LIMIT} bytes")));
    }
    let Ok(wanted @ 1..) = usize::try_from(wanted) else {
        return Err(PgError::new(SqlState(*b"2200F"), "output cannot be empty string"));
    };
    Ok(phonemes(word.as_bytes(), wanted))
}

/// `_metaphone`: at most `wanted` sounds of `word`.
fn phonemes(word: &[u8], wanted: usize) -> String {
    // The upper case byte at `i`, 0 past the end.
    let at = |i: usize| word.get(i).map_or(0, u8::to_ascii_uppercase);
    let vowel = |c: u8| matches!(c, b'A' | b'E' | b'I' | b'O' | b'U');
    let affects_h = |c: u8| matches!(c, b'C' | b'G' | b'P' | b'S' | b'T');
    let soft = |c: u8| matches!(c, b'E' | b'I' | b'Y');
    let no_gh_to_f = |c: u8| matches!(c, b'B' | b'D' | b'H');
    let mut out = String::new();
    let mut i = 0;
    while !at(i).is_ascii_alphabetic() {
        if at(i) == 0 {
            return out;
        }
        i += 1;
    }
    match at(i) {
        b'A' if at(i + 1) == b'E' => {
            out.push('E');
            i += 2;
        }
        b'G' | b'K' | b'P' if at(i + 1) == b'N' => {
            out.push('N');
            i += 2;
        }
        b'W' if matches!(at(i + 1), b'H' | b'R') => {
            out.push(char::from(at(i + 1)));
            i += 2;
        }
        b'W' if vowel(at(i + 1)) => {
            out.push('W');
            i += 2;
        }
        b'X' => {
            out.push('S');
            i += 1;
        }
        c @ (b'A' | b'E' | b'I' | b'O' | b'U') => {
            out.push(char::from(c));
            i += 1;
        }
        _ => {}
    }
    while at(i) != 0 && out.len() < wanted {
        let c = at(i);
        let back = |n: usize| if i >= n { at(i - n) } else { 0 };
        let next = at(i + 1);
        let after = if next == 0 { 0 } else { at(i + 2) };
        // Looking further ahead stops at the end.
        let third = at((i + 3).min(word.len()));
        let mut skip = 0;
        if c.is_ascii_alphabetic() && (c != back(1) || c == b'C') {
            match c {
                b'B' if back(1) != b'M' => out.push('B'),
                b'C' if soft(next) => {
                    if after == b'A' && next == b'I' {
                        out.push('X');
                    } else if back(1) != b'S' {
                        out.push('S');
                    }
                }
                b'C' if next == b'H' => {
                    out.push(if after == b'R' || back(1) == b'S' { 'K' } else { 'X' });
                    skip = 1;
                }
                b'C' => out.push('K'),
                b'D' if next == b'G' && soft(after) => {
                    out.push('J');
                    skip = 1;
                }
                b'D' => out.push('T'),
                b'G' if next == b'H' => {
                    if !(no_gh_to_f(back(3)) || back(4) == b'H') {
                        out.push('F');
                        skip = 1;
                    }
                }
                b'G' if next == b'N' => {
                    if after.is_ascii_alphabetic() && !(after == b'E' && third == b'D') {
                        out.push('K');
                    }
                }
                b'G' => out.push(if soft(next) && back(1) != b'G' { 'J' } else { 'K' }),
                b'H' if vowel(next) && !affects_h(back(1)) => out.push('H'),
                b'K' if back(1) != b'C' => out.push('K'),
                b'P' => out.push(if next == b'H' { 'F' } else { 'P' }),
                b'Q' => out.push('K'),
                b'S' if next == b'I' && matches!(after, b'O' | b'A') => out.push('X'),
                b'S' if next == b'H' => {
                    out.push('X');
                    skip = 1;
                }
                b'S' if next == b'C' && after == b'H' && third == b'W' => {
                    out.push('X');
                    skip = 2;
                }
                b'S' => out.push('S'),
                b'T' if next == b'I' && matches!(after, b'O' | b'A') => out.push('X'),
                b'T' if next == b'H' => {
                    out.push('0');
                    skip = 1;
                }
                b'T' => out.push('T'),
                b'V' => out.push('F'),
                b'W' if vowel(next) => out.push('W'),
                b'X' => {
                    out.push('K');
                    if out.len() < wanted {
                        out.push('S');
                    }
                }
                b'Y' if vowel(next) => out.push('Y'),
                b'Z' => out.push('S'),
                b'F' | b'J' | b'L' | b'M' | b'N' | b'R' => out.push(char::from(c)),
                _ => {}
            }
        }
        i += skip + 1;
    }
    out
}

/// One letter of a word as a letter of the coding chart, if it is one. `[`, `\` and `]` are the
/// Polish and Romanian letters.
fn chart_letter(c: char) -> Option<char> {
    let mapped = match u32::from(c) {
        0x5b..=0x5d => return None,
        code @ 0..=0x5f => char::from(code as u8),
        code @ 0x60..=0xff => char::from(LATIN1_UPPER[(code - 0x60) as usize]),
        0x104 | 0x105 => '[',
        0x118 | 0x119 => '\\',
        0x162 | 0x163 | 0x21a | 0x21b => ']',
        _ => return None,
    };
    ('A'..=']').contains(&mapped).then_some(mapped)
}

/// The sound codes (start of name, before a vowel, other) of the alternatives of a letter group.
type Sounds = Vec<[&'static str; 3]>;

/// `read_letter`: the longest group of letters of the chart at `*at`.
fn read_letters(word: &[char], at: &mut usize) -> Option<Sounds> {
    let find = |group: &str| LETTERS.binary_search_by(|(letters, _)| (*letters).cmp(group)).map(|i| LETTERS[i].1);
    let mut group = String::from(*word.get(*at)?);
    *at += 1;
    let mut codes = find(&group).ok()?;
    let mut next = *at;
    while let Some(&c) = word.get(next) {
        next += 1;
        group.push(c);
        let from = LETTERS.partition_point(|(letters, _)| *letters < group.as_str());
        if !LETTERS.get(from).is_some_and(|(letters, _)| letters.starts_with(&group)) {
            break;
        }
        if let Ok(found) = find(&group) {
            codes = found;
            *at = next;
        }
    }
    let sounds = codes.split('|').map(|alternative| {
        let mut parts = alternative.split(',');
        std::array::from_fn(|_| parts.next().unwrap_or_default())
    });
    Some(sounds.collect())
}

/// A node of the tree of sound codes (`dm_node`).
#[derive(Clone, Default)]
struct Node {
    soundex: Vec<u8>,
    is_leaf: bool,
    last_update: usize,
    previous_digits: [u8; 2],
    next_digits: [u8; 2],
    previous_index: u8,
    next_index: u8,
    children: [Option<usize>; 10],
}

#[derive(Default)]
struct Tree {
    nodes: Vec<Node>,
    /// The leaves of the letter being coded.
    leaves: Vec<usize>,
    codes: Vec<String>,
}

const DIGITS: usize = 6;

impl Tree {
    fn initialize(&mut self, node: usize, letter: usize) {
        let node = &mut self.nodes[node];
        if node.last_update < letter {
            node.previous_digits = node.next_digits;
            node.next_digits = [0; 2];
            node.previous_index = node.next_index;
            node.next_index = 0;
            node.is_leaf = false;
            node.last_update = letter;
        }
    }

    /// The child for one more digit, unless its code is complete.
    fn child(&mut self, parent: usize, digit: u8) -> Option<usize> {
        let slot = usize::from(digit.wrapping_sub(b'0')).min(9);
        if let Some(found) = self.nodes[parent].children[slot] {
            return (self.nodes[found].soundex.len() < DIGITS).then_some(found);
        }
        let from = &self.nodes[parent];
        let mut soundex = from.soundex.clone();
        soundex.push(digit);
        let node = Node { soundex, next_index: from.previous_index, ..Node::default() };
        let full = node.soundex.len() >= DIGITS;
        if full {
            self.codes.push(padded(&node.soundex));
        }
        self.nodes.push(node);
        self.nodes[parent].children[slot] = Some(self.nodes.len() - 1);
        (!full).then_some(self.nodes.len() - 1)
    }

    fn update(&mut self, node: usize, letter: usize, previous: u8, index: u8, digits: &[u8], mut at: usize) {
        let digit = digits.get(at).copied().unwrap_or(b'X');
        self.initialize(node, letter);
        let current = &self.nodes[node];
        if current.previous_index != 0 && current.previous_index & previous == 0 {
            return;
        }
        let same = at == 0 && current.previous_digits.contains(&digit);
        let new = digit != b'X' && (at > 0 || current.previous_digits[0] != digit || current.previous_digits[1] != 0);
        let mut dirty = Vec::with_capacity(2);
        if digit == b'X' || same {
            dirty.push(node);
        }
        if new {
            if let Some(child) = self.child(node, digit) {
                self.initialize(child, letter);
                dirty.push(child);
            }
        }
        for node in dirty {
            let target = &mut self.nodes[node];
            target.next_index |= index;
            if target.next_digits[0] == 0 {
                target.next_digits[0] = digit;
            } else if target.next_digits[0] != digit {
                target.next_digits[1] = digit;
            }
            at += 1;
            if digits.get(at).is_some() {
                self.update(node, letter, previous, index, digits, at);
            } else if !self.nodes[node].is_leaf {
                self.nodes[node].is_leaf = true;
                self.leaves.push(node);
            }
        }
    }
}

fn padded(soundex: &[u8]) -> String {
    (0..DIGITS).map(|i| char::from(soundex.get(i).copied().unwrap_or(b'0'))).collect()
}

/// `None` when the word has no letter of the chart.
fn daitch_mokotoff(word: &str) -> Option<Vec<String>> {
    let letters: Vec<char> = word.chars().filter_map(chart_letter).collect();
    let mut at = 0;
    let mut sounds = read_letters(&letters, &mut at)?;
    let mut tree = Tree { nodes: vec![Node::default()], leaves: vec![0], codes: Vec::new() };
    let mut letter = 0;
    while !tree.leaves.is_empty() {
        let next = read_letters(&letters, &mut at);
        let following = next.clone().unwrap_or_else(|| vec![["X", "X", "X"]]);
        for node in std::mem::take(&mut tree.leaves) {
            for code in &sounds {
                // Alternatives of a group start either with a vowel's digit or a consonant's.
                let previous = if code[0] > "1" { 2 } else { 1 };
                for after in &following {
                    let index = match letter {
                        0 => 0,
                        _ if after[0] <= "1" => 1,
                        _ => 2,
                    };
                    tree.update(node, letter, previous, index, code[usize::from(index)].as_bytes(), 0);
                }
            }
        }
        letter += 1;
        match next {
            Some(next) => sounds = next,
            None => break,
        }
    }
    let leaves: Vec<String> = tree.leaves.iter().map(|&n| padded(&tree.nodes[n].soundex)).collect();
    tree.codes.extend(leaves);
    Some(tree.codes)
}
