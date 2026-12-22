//! `ts_rank` and `ts_rank_cd`.
use super::matching::{evaluate, Source, Tri};
use super::query::{Node, Operand, TsQuery};
use super::vector::{entry, pos_of, weight_of, Lexeme, TsVector, MAX_POSITION};
use std::collections::HashMap;

/// Default weights of the labels D, C, B and A.
pub const DEFAULT_WEIGHTS: [f32; 4] = [0.1, 0.2, 0.4, 1.0];

const LOG_LENGTH: i32 = 1;
const LENGTH: i32 = 2;
const EXTENT_DISTANCE: i32 = 4;
const UNIQUE: i32 = 8;
const LOG_UNIQUE: i32 = 16;
const DIVIDE_BY_SELF_PLUS_ONE: i32 = 32;

/// Word count of a document: a lexeme without positions counts once.
fn length(t: &TsVector) -> usize {
    t.lexemes().iter().map(|l| l.positions.len().max(1)).sum()
}

/// The distinct operand words of a query, in byte order, keeping the first prefix flag seen.
fn unique_operands(q: &TsQuery) -> Vec<&Operand> {
    let mut items = q.operands();
    items.sort_by(|a, b| a.word.cmp(&b.word));
    items.dedup_by(|a, b| a.word == b.word);
    items
}

fn word_distance(distance: i32) -> f32 {
    if distance > 100 {
        return 1e-30;
    }
    (1.0 / (1.005 + 0.05 * (f64::from(distance) / 1.5 - 2.0).exp())) as f32
}

/// Positions standing in for a lexeme that has none.
const NO_POSITION: &[u16] = &[MAX_POSITION];

fn rank_and(w: &[f32; 4], t: &TsVector, items: &[&Operand]) -> f32 {
    let mut seen: Vec<Option<(&[u16], bool)>> = vec![None; items.len()];
    let mut result: f32 = -1.0;
    for (i, item) in items.iter().enumerate() {
        for lexeme in t.matching(&item.word, item.prefix) {
            let null = lexeme.positions.is_empty();
            let post: &[u16] = if null { NO_POSITION } else { &lexeme.positions };
            seen[i] = Some((post, null));
            for &(other, other_null) in seen[..i].iter().flatten() {
                for &a in post {
                    for &b in other {
                        let mut distance = i32::from(pos_of(a)).abs_diff(i32::from(pos_of(b))) as i32;
                        if distance == 0 && !(null || other_null) {
                            continue;
                        }
                        if distance == 0 {
                            distance = i32::from(MAX_POSITION) + 1;
                        }
                        let current = f64::from(
                            w[usize::from(weight_of(a))] * w[usize::from(weight_of(b))] * word_distance(distance),
                        )
                        .sqrt() as f32;
                        result = if result < 0.0 {
                            current
                        } else {
                            (1.0 - (1.0 - f64::from(result)) * (1.0 - f64::from(current))) as f32
                        };
                    }
                }
            }
        }
    }
    result
}

fn rank_or(w: &[f32; 4], t: &TsVector, items: &[&Operand]) -> f32 {
    let mut result: f32 = 0.0;
    for item in items {
        for lexeme in t.matching(&item.word, item.prefix) {
            let post: &[u16] = if lexeme.positions.is_empty() { &[0] } else { &lexeme.positions };
            let mut sum: f32 = 0.0;
            let (mut best, mut best_at): (f32, usize) = (-1.0, 0);
            for (j, &p) in post.iter().enumerate() {
                let weight = w[usize::from(weight_of(p))];
                sum += weight / ((j + 1) * (j + 1)) as f32;
                if weight > best {
                    best = weight;
                    best_at = j;
                }
            }
            let adjusted = best + sum - best / ((best_at + 1) * (best_at + 1)) as f32;
            result = (f64::from(result) + f64::from(adjusted) / 1.644_934_066_85) as f32;
        }
    }
    if !items.is_empty() {
        result /= items.len() as f32;
    }
    result
}

pub fn rank(weights: &[f32; 4], t: &TsVector, q: &TsQuery, method: i32) -> f32 {
    let Some(root) = &q.root else { return 0.0 };
    if t.is_empty() {
        return 0.0;
    }
    let items = unique_operands(q);
    let mut result = if matches!(root, Node::And(..) | Node::Phrase(..)) && items.len() >= 2 {
        rank_and(weights, t, &items)
    } else {
        rank_or(weights, t, &items)
    };
    if result < 0.0 {
        result = 1e-20;
    }
    let size = t.len() as f64;
    let mut r = f64::from(result);
    let narrow = |v: f64| f64::from(v as f32);
    if method & LOG_LENGTH != 0 {
        r = narrow(r / ((length(t) + 1) as f64).log2());
    }
    if method & LENGTH != 0 && length(t) > 0 {
        r = narrow(r / f64::from(length(t) as f32));
    }
    if method & UNIQUE != 0 {
        r = narrow(r / f64::from(size as f32));
    }
    if method & LOG_UNIQUE != 0 {
        r = narrow(r / (size + 1.0).log2());
    }
    if method & DIVIDE_BY_SELF_PLUS_ONE != 0 {
        r = narrow(r / (r + 1.0));
    }
    r as f32
}

/// One document position and the operands that matched there.
struct Entry<'a> {
    pos: u16,
    lexeme: &'a str,
    items: Vec<usize>,
}

/// Every position of the document matching a query operand, in position order.
fn occurrences<'a>(t: &'a TsVector, operands: &[&Operand]) -> Vec<Entry<'a>> {
    let mut found: Vec<(u16, u16, &str, usize)> = Vec::new();
    for (i, operand) in operands.iter().enumerate() {
        for Lexeme { word, positions } in t.matching(&operand.word, operand.prefix) {
            for &p in positions {
                if operand.weight == 0 || operand.weight & (1 << weight_of(p)) != 0 {
                    found.push((pos_of(p), weight_of(p), word, i));
                }
            }
        }
    }
    found.sort_unstable();
    let mut out: Vec<Entry> = Vec::new();
    for (position, weight, lexeme, item) in found {
        match out.last_mut() {
            Some(last) if pos_of(last.pos) == position && last.lexeme == lexeme => last.items.push(item),
            _ => out.push(Entry { pos: entry(position, weight), lexeme, items: vec![item] }),
        }
    }
    out
}

/// The operand positions collected while looking for a cover.
struct Seen<'q> {
    operands: &'q HashMap<&'q Operand, usize>,
    positions: Vec<Option<Vec<i32>>>,
}

impl Seen<'_> {
    fn add(&mut self, entry: &Entry, reverse: bool) {
        let p = i32::from(pos_of(entry.pos));
        for &item in &entry.items {
            let list = self.positions[item].get_or_insert_with(Vec::new);
            if list.len() >= 256 || list.contains(&p) {
                continue;
            }
            if reverse {
                list.insert(0, p);
            } else {
                list.push(p);
            }
        }
    }
}

impl Source for Seen<'_> {
    fn lookup(&self, operand: &Operand, positions: Option<&mut Vec<i32>>) -> Tri {
        let index = self.operands.get(operand).copied();
        match index.and_then(|i| self.positions[i].as_ref()) {
            Some(found) => {
                if let Some(out) = positions {
                    out.extend_from_slice(found);
                }
                Tri::Yes
            }
            None => Tri::No,
        }
    }
}

/// The next minimal span of `doc` satisfying the query, starting the search at `from`.
fn cover(doc: &[Entry], root: &Node, seen: &mut Seen, from: &mut usize) -> Option<(usize, usize)> {
    while *from < doc.len() {
        seen.positions.iter_mut().for_each(|p| *p = None);
        let end = (*from..doc.len()).find(|&i| {
            seen.add(&doc[i], false);
            evaluate(root, seen) != Tri::No
        })?;
        seen.positions.iter_mut().for_each(|p| *p = None);
        let begin = (*from..=end).rev().find(|&i| {
            seen.add(&doc[i], true);
            evaluate(root, seen) != Tri::No
        });
        match begin {
            Some(begin) if pos_of(doc[begin].pos) <= pos_of(doc[end].pos) => {
                *from = begin + 1;
                return Some((begin, end));
            }
            _ => *from += 1,
        }
    }
    None
}

/// Cover density ranking. `weights` must not exceed 1.
pub fn rank_cd(weights: &[f32; 4], t: &TsVector, q: &TsQuery, method: i32) -> f32 {
    let Some(root) = &q.root else { return 0.0 };
    // Identical predicates share one occurrence list, regardless of the number of nodes that use it.
    let mut indexes = HashMap::new();
    let mut operands = Vec::new();
    for operand in q.operands() {
        indexes.entry(operand).or_insert_with(|| {
            let index = operands.len();
            operands.push(operand);
            index
        });
    }
    let inverse = weights.map(|w| 1.0 / f64::from(w));
    let doc = occurrences(t, &operands);
    let mut seen = Seen { operands: &indexes, positions: vec![None; operands.len()] };
    let (mut total, mut previous, mut distances, mut extents) = (0.0f64, 0.0f64, 0.0f64, 0u32);
    let mut from = 0;
    // The search does not look at more spans than a document can have.
    while let Some((begin, end)) = cover(&doc, root, &mut seen, &mut from) {
        let sum: f64 = doc[begin..=end].iter().map(|e| inverse[usize::from(weight_of(e.pos))]).sum();
        let cpos = (end - begin + 1) as f64 / sum;
        let (p, q) = (i32::from(pos_of(doc[begin].pos)), i32::from(pos_of(doc[end].pos)));
        let width = (end - begin) as i32;
        let mut noise = (q - p) - width;
        if noise < 0 {
            noise = width / 2;
        }
        total += cpos / f64::from(1 + noise);
        let middle = f64::from(q + p) / 2.0;
        if extents > 0 && middle > previous {
            distances += 1.0 / (middle - previous);
        }
        previous = middle;
        extents += 1;
    }
    let size = t.len() as f64;
    if method & LOG_LENGTH != 0 && !t.is_empty() {
        total /= ((length(t) + 1) as f64).ln();
    }
    if method & LENGTH != 0 && length(t) > 0 {
        total /= length(t) as f64;
    }
    if method & EXTENT_DISTANCE != 0 && extents > 0 && distances > 0.0 {
        total /= f64::from(extents) / distances;
    }
    if method & UNIQUE != 0 && !t.is_empty() {
        total /= size;
    }
    if method & LOG_UNIQUE != 0 && !t.is_empty() {
        total /= (size + 1.0).log2();
    }
    if method & DIVIDE_BY_SELF_PLUS_ONE != 0 {
        total /= total + 1.0;
    }
    total as f32
}
