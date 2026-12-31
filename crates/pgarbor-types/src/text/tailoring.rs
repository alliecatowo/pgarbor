//! Custom ICU collation rules (`&a < b << c <<< d = e`) as a layer over a collator without them, which cannot
//! be changed at run time.
//!
//! Every tailored string gets a stand-in: text that the plain collator already sorts at the wanted place, next
//! to the anchor of the rule. The primary and secondary levels of a sort key are those of the text with its
//! tailored strings replaced. The tertiary level, for which no such text exists, is written here, one
//! character at a time.

use std::collections::{HashMap, VecDeque};

use pgarbor_common::{PgError, Result};
use unicode_normalization::char::canonical_combining_class;
use unicode_normalization::UnicodeNormalization;

use super::icu_rules::{Chain, IDENTICAL, PRIMARY, SECONDARY, TERTIARY};

/// Ends a level of a sort key: lower than every byte of a weight.
const LEVEL_END: u8 = 1;
/// Combining grapheme joiner: ignored, but keeps its neighbors from combining or changing places.
const JOINER: char = '\u{34F}';
/// The greatest primary weight. Twice in a row it marks a primary addition: the text being sorted never has
/// two of them together.
const LAST_PRIMARY: char = '\u{FFFF}';
/// The mark with the greatest secondary weight.
const LAST_MARK: char = '\u{20E9}';
/// Han characters sort in code point order: the rank of a string among the primary additions to an anchor.
const FIRST_RANK: u32 = 0x4E00;
const MAX_PRIMARY: u32 = 20_000;
const MAX_SECONDARY: u32 = 64;
const MAX_TERTIARY: u32 = 200;

/// The keys of the plain collator that the layer is built from.
pub(super) trait PlainKeys {
    /// `primary 01 secondary`.
    fn two_levels(&self, s: &str) -> Vec<u8>;
    fn three_levels(&self, s: &str) -> Vec<u8>;
}

struct Element {
    /// In canonical decomposition.
    text: Vec<char>,
    stand_in: String,
    tertiary: Vec<u8>,
}

pub(super) struct Tailoring {
    /// By first character, longest text first.
    elements: HashMap<char, Vec<Element>>,
    ascii_tertiary: Vec<Vec<u8>>,
}

/// The strings tailored to one anchor, in order. A node's strength is that of its difference from the node
/// before it.
struct Anchor {
    text: String,
    primary: Vec<u8>,
    nodes: Vec<(usize, u8)>,
}

fn unsupported(what: &str) -> PgError {
    PgError::unimplemented("CAT-EXT-04", format!("custom ICU collation rules with {what}"))
}

fn primary_level(keys: &dyn PlainKeys, s: &str) -> Vec<u8> {
    keys.two_levels(s).into_iter().take_while(|b| *b != LEVEL_END).collect()
}

fn tertiary_level(keys: &dyn PlainKeys, c: char) -> Vec<u8> {
    let key = keys.three_levels(c.encode_utf8(&mut [0; 4]));
    key.split(|b| *b == LEVEL_END).nth(2).unwrap_or_default().to_vec()
}

impl Tailoring {
    pub(super) fn new(chains: &[Chain], keys: &dyn PlainKeys) -> Result<Tailoring> {
        let mut anchors: Vec<Anchor> = Vec::new();
        // The place of every tailored string: its anchor, and its node there (none: equal to the anchor).
        let mut places: HashMap<String, (usize, Option<usize>)> = HashMap::new();
        let mut nodes = 0;
        for chain in chains {
            let text: String = chain.anchor.nfd().collect();
            let mut place = match places.get(&text) {
                Some(place) => *place,
                None => (Self::anchor(&mut anchors, &places, text, keys)?, None),
            };
            for (strength, string) in &chain.relations {
                match *strength {
                    IDENTICAL => {}
                    PRIMARY..=TERTIARY => {
                        let list = &mut anchors[place.0].nodes;
                        let after = place.1.and_then(|id| list.iter().position(|(n, _)| *n == id)).map_or(0, |i| i + 1);
                        // What differs less from the current place belongs to it.
                        let weaker = list[after..].iter().take_while(|(_, s)| s > strength).count();
                        list.insert(after + weaker, (nodes, *strength));
                        place.1 = Some(nodes);
                        nodes += 1;
                    }
                    _ => return Err(unsupported("quaternary differences")),
                }
                places.insert(string.nfd().collect(), place);
            }
        }

        let common = tertiary_level(keys, 'a');
        let mut stand_ins: HashMap<(usize, Option<usize>), (String, Vec<u8>)> = HashMap::new();
        for (i, anchor) in anchors.iter().enumerate() {
            let levels: Vec<Vec<u8>> = anchor.text.chars().map(|c| tertiary_level(keys, c)).filter(|t| !t.is_empty()).collect();
            let own = levels.join(&LEVEL_END);
            stand_ins.insert((i, None), (format!("{JOINER}{}{JOINER}", anchor.text), own.clone()));
            let (mut p, mut s, mut t) = (0u32, 0u32, 0u32);
            for (id, strength) in &anchor.nodes {
                match *strength {
                    PRIMARY => (p, s, t) = (p + 1, 0, 0),
                    SECONDARY => (s, t) = (s + 1, 0),
                    _ => t += 1,
                }
                if p > MAX_PRIMARY || s > MAX_SECONDARY || t > MAX_TERTIARY {
                    return Err(unsupported("this many relations to one position"));
                }
                let mut stand_in = format!("{JOINER}{}", anchor.text);
                if let Some(rank) = char::from_u32(FIRST_RANK + p).filter(|_| p > 0) {
                    stand_in.extend([LAST_PRIMARY, LAST_PRIMARY, rank]);
                }
                stand_in.push(JOINER);
                stand_in.extend(std::iter::repeat_n(LAST_MARK, s as usize));
                stand_in.push(JOINER);
                let mut tertiary = if p + s == 0 { own.clone() } else { common.clone() };
                if let Some(rank) = u8::try_from(t).ok().filter(|t| *t > 0) {
                    tertiary.push(LEVEL_END + rank);
                }
                stand_ins.insert((i, Some(*id)), (stand_in, tertiary));
            }
        }

        let mut elements: HashMap<char, Vec<Element>> = HashMap::new();
        for (text, place) in places {
            let text: Vec<char> = text.chars().collect();
            if let (Some(first), Some((stand_in, tertiary))) = (text.first().copied(), stand_ins.get(&place)) {
                let element = Element { text, stand_in: stand_in.clone(), tertiary: tertiary.clone() };
                elements.entry(first).or_default().push(element);
            }
        }
        for list in elements.values_mut() {
            list.sort_by_key(|e| std::cmp::Reverse(e.text.len()));
        }
        let ascii_tertiary = ('\0'..='\u{7F}').map(|c| tertiary_level(keys, c)).collect();
        Ok(Tailoring { elements, ascii_tertiary })
    }

    /// The anchor for text that no rule has tailored.
    fn anchor(
        anchors: &mut Vec<Anchor>,
        places: &HashMap<String, (usize, Option<usize>)>,
        text: String,
        keys: &dyn PlainKeys,
    ) -> Result<usize> {
        if let Some(i) = anchors.iter().position(|a| a.text == text) {
            return Ok(i);
        }
        if places.keys().any(|t| text.contains(t.as_str())) {
            return Err(unsupported("a position that contains a tailored string"));
        }
        let primary = primary_level(keys, &text);
        if primary.is_empty() {
            return Err(unsupported("an ignorable position"));
        }
        // Strings that differ by case or accents share the place for primary additions.
        if anchors.iter().any(|a| a.primary == primary) {
            return Err(unsupported("positions that differ only by case or accents"));
        }
        anchors.push(Anchor { text, primary, nodes: Vec::new() });
        Ok(anchors.len() - 1)
    }

    pub(super) fn sort_key(&self, s: &str, keys: &dyn PlainKeys) -> Vec<u8> {
        let mut text: Vec<char> = if s.is_ascii() { s.chars().collect() } else { s.nfd().collect() };
        let mut plain = String::with_capacity(s.len());
        let mut third = Vec::new();
        let mut at = 0;
        while at < text.len() {
            at = self.element(&mut text, at, keys, &mut plain, &mut third);
        }
        let mut key = keys.two_levels(&plain);
        key.push(LEVEL_END);
        key.append(&mut third);
        key
    }

    /// Append what the element at `at` sorts as to `plain` and its tertiary weights to `third`, and return
    /// where the next one starts. `text` is in canonical decomposition, and `at` is inside it.
    fn element(&self, text: &mut [char], at: usize, keys: &dyn PlainKeys, plain: &mut String, third: &mut Vec<u8>) -> usize {
        let Some(&c) = text.get(at) else { return at + 1 };
        let found = self.elements.get(&c).and_then(|list| list.iter().find_map(|e| Some((e, matched(text, at, &e.text)?))));
        if let Some((element, used)) = found {
            plain.push_str(&element.stand_in);
            third.extend_from_slice(&element.tertiary);
            third.push(LEVEL_END);
            return skip_matched(text, at, &used);
        }
        plain.push(c);
        // A greatest weight of the text's own is told apart from the mark of an addition: something lower
        // follows it, so every string that starts with an anchor sorts before the additions to it.
        if c == LAST_PRIMARY {
            plain.extend(['a', JOINER]);
        }
        let own = match self.ascii_tertiary.get(c as usize) {
            Some(known) => std::borrow::Cow::Borrowed(known),
            None => std::borrow::Cow::Owned(tertiary_level(keys, c)),
        };
        if !own.is_empty() {
            third.extend_from_slice(&own);
            third.push(LEVEL_END);
        }
        at + 1
    }

    /// The byte lengths, ascending, of the prefixes of `s` whose tertiary level is `wanted`: no other prefix
    /// has the sort key of a string with that level. The levels are built up one character at a time, and the
    /// walk ends once no longer prefix can have it.
    pub(super) fn prefixes_with_tertiary(&self, s: &str, wanted: &[u8], keys: &dyn PlainKeys) -> Vec<usize> {
        // An element is decided for good once this many starters follow its first character: a match reaches
        // over marks, but every starter it passes is one of its own.
        let longest = self.elements.values().filter_map(|list| list.first()).map(|e| e.text.len()).max().unwrap_or(1);
        let mut found = Vec::new();
        let mut text: Vec<char> = Vec::new();
        let mut starters: VecDeque<usize> = VecDeque::new();
        let (mut at, mut third, mut unused) = (0, Vec::new(), String::new());
        for (start, c) in s.char_indices() {
            for d in std::iter::once(c).nfd() {
                let class = canonical_combining_class(d);
                let mut to = text.len();
                if class == 0 {
                    starters.push_back(to);
                } else {
                    // Canonical ordering: before the marks of a greater class.
                    while to > at && text.get(to - 1).is_some_and(|&m| canonical_combining_class(m) > class) {
                        to -= 1;
                    }
                }
                text.insert(to, d);
            }
            loop {
                while starters.front().is_some_and(|&p| p <= at) {
                    starters.pop_front();
                }
                if starters.len() < longest {
                    break;
                }
                at = self.element(&mut text, at, keys, &mut unused, &mut third);
                unused.clear();
                if !wanted.starts_with(&third) {
                    return found;
                }
            }
            // What is left may still change with what follows: read it as the end of this prefix.
            let mut tail = text.get(at..).unwrap_or_default().to_vec();
            let decided = third.len();
            let mut next = 0;
            while next < tail.len() && wanted.starts_with(&third) {
                next = self.element(&mut tail, next, keys, &mut unused, &mut third);
            }
            unused.clear();
            if third == wanted {
                found.push(start + c.len_utf8());
            }
            third.truncate(decided);
        }
        found
    }
}

/// Where to go on after a match at the positions `used`, ascending, of `text` from `at` on. Marks between the
/// matched ones follow the element, so they are moved up to the rest of the text. Only the matched span is
/// touched: taking characters out of `text` would move all the rest of it each time.
fn skip_matched(text: &mut [char], at: usize, used: &[usize]) -> usize {
    let mut to = used.last().map_or(at, |last| last + 1);
    let mut used = used.iter().rev().peekable();
    for from in (at..to).rev() {
        if used.next_if_eq(&&from).is_none() {
            to -= 1;
            text.swap(to, from);
        }
    }
    to
}

/// The positions of `wanted` in `text` from `at` on. Its combining marks may have others between them that do not
/// interact with them (a discontiguous match).
fn matched(text: &[char], at: usize, wanted: &[char]) -> Option<Vec<usize>> {
    let mut used = Vec::with_capacity(wanted.len());
    let mut next = at;
    let mut skipped = 0;
    for w in wanted {
        let class = canonical_combining_class(*w);
        loop {
            let c = *text.get(next)?;
            next += 1;
            // A skipped mark of the same class, or a letter after one, is in the way.
            if c == *w && (skipped == 0 || skipped < class) {
                used.push(next - 1);
                break;
            }
            let own = canonical_combining_class(c);
            if class == 0 || own == 0 || used.is_empty() {
                return None;
            }
            skipped = own;
        }
    }
    Some(used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_marks_follow_the_match_in_their_order() {
        let mut text: Vec<char> = "_a12b3c_".chars().collect();
        // `a`, `b` and `c` matched.
        let next = skip_matched(&mut text, 1, &[1, 4, 6]);
        assert_eq!(text.get(next..), Some(&['1', '2', '3', '_'][..]));
        let next = skip_matched(&mut text, next, &[next]);
        assert_eq!(text.get(next..), Some(&['2', '3', '_'][..]));
    }
}
