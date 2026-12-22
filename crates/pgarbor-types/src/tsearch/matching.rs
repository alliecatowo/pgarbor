//! `@@`: three-valued evaluation of a query against lexeme positions, with phrase position lists.
use super::query::{Node, Operand, TsQuery};
use super::vector::{pos_of, weight_of, TsVector};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tri {
    No,
    Yes,
    Maybe,
}

/// The matches of a phrase sub-expression: end positions, their span, and whether they are the
/// positions where it does NOT match.
#[derive(Clone, Debug, Default)]
pub struct Matches {
    pub positions: Vec<i32>,
    pub width: i32,
    pub negated: bool,
}

/// Where operands are looked up. `lookup` fills `positions` when the caller needs them.
pub trait Source {
    fn lookup(&self, operand: &Operand, positions: Option<&mut Vec<i32>>) -> Tri;
}

impl Source for TsVector {
    fn lookup(&self, operand: &Operand, mut positions: Option<&mut Vec<i32>>) -> Tri {
        let mut result = Tri::No;
        for lexeme in self.matching(&operand.word, operand.prefix) {
            if lexeme.positions.is_empty() {
                // A stripped lexeme satisfies any weight, but has no position for a phrase.
                if positions.is_none() {
                    return Tri::Yes;
                }
                if result == Tri::No {
                    result = Tri::Maybe;
                }
                continue;
            }
            let mut found = lexeme
                .positions
                .iter()
                .filter(|p| operand.weight == 0 || operand.weight & (1 << weight_of(**p)) != 0)
                .map(|p| i32::from(pos_of(*p)))
                .peekable();
            if found.peek().is_none() {
                continue;
            }
            result = Tri::Yes;
            match positions.as_deref_mut() {
                Some(out) => out.extend(found),
                None => return Tri::Yes,
            }
        }
        if let Some(out) = positions {
            out.sort_unstable();
            out.dedup();
        }
        result
    }
}

/// Merge two shifted position lists, keeping those found only left, only right or in both.
fn merge(l: &Matches, r: &Matches, l_off: i32, r_off: i32, keep: (bool, bool, bool)) -> Vec<i32> {
    let (only_left, only_right, both) = keep;
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    loop {
        let a = l.positions.get(i).map(|p| p + l_off);
        let b = r.positions.get(j).map(|p| p + r_off);
        match (a, b) {
            (Some(a), Some(b)) if a == b => {
                if both {
                    out.push(a);
                }
                i += 1;
                j += 1;
            }
            (Some(a), b) if b.is_none_or(|b| a < b) => {
                if only_left {
                    out.push(a);
                }
                i += 1;
            }
            (_, Some(b)) => {
                if only_right {
                    out.push(b);
                }
                j += 1;
            }
            _ => return out,
        }
    }
}

/// Evaluate `node` as part of a phrase, producing its match positions.
pub fn phrase<S: Source + ?Sized>(node: &Node, source: &S, out: &mut Matches) -> Tri {
    *out = Matches::default();
    match node {
        Node::Val(operand) => source.lookup(operand, Some(&mut out.positions)),
        Node::Not(inner) => match phrase(inner, source, out) {
            Tri::No => {
                out.negated = true;
                Tri::Yes
            }
            Tri::Maybe => Tri::Maybe,
            Tri::Yes if !out.positions.is_empty() => {
                out.negated = !out.negated;
                Tri::Yes
            }
            // NOT of "matches everywhere" matches nowhere.
            Tri::Yes if out.negated => {
                out.negated = false;
                Tri::No
            }
            Tri::Yes => Tri::Yes,
        },
        Node::And(a, b) | Node::Or(a, b) | Node::Phrase(a, b, _) => {
            let is_or = matches!(node, Node::Or(..));
            let (mut l, mut r) = (Matches::default(), Matches::default());
            let lm = phrase(a, source, &mut l);
            if lm == Tri::No && !is_or {
                return Tri::No;
            }
            let rm = phrase(b, source, &mut r);
            if (rm == Tri::No && !is_or) || (lm == Tri::No && rm == Tri::No) {
                return Tri::No;
            }
            if lm == Tri::Maybe || rm == Tri::Maybe {
                return Tri::Maybe;
            }
            if lm == Tri::No {
                l = Matches::default();
            }
            if rm == Tri::No {
                r = Matches::default();
            }
            let (l_off, r_off, width) = match node {
                Node::Phrase(_, _, d) => {
                    let d = i32::from(*d);
                    (d + r.width, 0, l.width + d + r.width)
                }
                _ => {
                    let w = l.width.max(r.width);
                    (w - l.width, w - r.width, w)
                }
            };
            out.width = width;
            // (left only, right only, both); negated inputs complement their side.
            let (keep, negated) = match (l.negated, r.negated, is_or) {
                (true, true, false) => ((true, true, true), true),
                (true, false, false) => ((false, true, false), false),
                (false, true, false) => ((true, false, false), false),
                (false, false, false) => ((false, false, true), false),
                (true, true, true) => ((false, false, true), true),
                (true, false, true) => ((true, false, false), true),
                (false, true, true) => ((false, true, false), true),
                (false, false, true) => ((true, true, true), false),
            };
            out.positions = merge(&l, &r, l_off, r_off, keep);
            out.negated = negated;
            if negated || !out.positions.is_empty() {
                Tri::Yes
            } else {
                Tri::No
            }
        }
    }
}

pub fn evaluate<S: Source + ?Sized>(node: &Node, source: &S) -> Tri {
    match node {
        Node::Val(operand) => source.lookup(operand, None),
        Node::Not(inner) => match evaluate(inner, source) {
            Tri::No => Tri::Yes,
            Tri::Yes => Tri::No,
            Tri::Maybe => Tri::Maybe,
        },
        Node::And(a, b) => match evaluate(a, source) {
            Tri::No => Tri::No,
            l => match evaluate(b, source) {
                Tri::Yes => l,
                r => r,
            },
        },
        Node::Or(a, b) => match evaluate(a, source) {
            Tri::Yes => Tri::Yes,
            l => match evaluate(b, source) {
                Tri::No => l,
                r => r,
            },
        },
        // Without positions a phrase cannot match.
        Node::Phrase(..) => match phrase(node, source, &mut Matches::default()) {
            Tri::Yes => Tri::Yes,
            _ => Tri::No,
        },
    }
}

/// `vector @@ query`.
pub fn matches(vector: &TsVector, query: &TsQuery) -> bool {
    query.root.as_ref().is_some_and(|root| evaluate(root, vector) != Tri::No)
}
