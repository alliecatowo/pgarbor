//! `ts_rewrite`: substitute a sub-query. `&` and `|` match as commutative and associative.
use super::query::{node_cmp, operand_crc, Node, TsQuery, MAX_NODES};
use super::{too_long, TsResult};
use std::cmp::Ordering;

/// A query tree as `ts_rewrite` sees it: `&` and `|` hold a list of children, two until
/// [`ternary`] merges a chain. Children are kept right operand first, which is the order
/// PostgreSQL sorts them in.
///
/// Every operator carries PostgreSQL's signature: one bit per lexeme that was below it when it was
/// built. A substitution below a node does not update it, and matching relies on it, so a later
/// rule does not see the new lexemes through an old operator.
#[derive(Clone)]
enum Flat {
    Leaf(Node),
    Not(Box<Flat>, u32),
    Set { and: bool, children: Vec<Flat>, sign: u32 },
    Phrase(Box<Flat>, Box<Flat>, u16, u32),
}

fn sign(flat: &Flat) -> u32 {
    match flat {
        Flat::Leaf(Node::Val(v)) => 1 << (operand_crc(&v.word) as u32 % 32),
        Flat::Leaf(_) => 0,
        Flat::Not(_, sign) | Flat::Set { sign, .. } | Flat::Phrase(.., sign) => *sign,
    }
}

fn build(node: &Node) -> Flat {
    match node {
        Node::Val(_) => Flat::Leaf(node.clone()),
        Node::Not(a) => {
            let a = build(a);
            let below = sign(&a);
            Flat::Not(Box::new(a), below)
        }
        Node::Phrase(a, b, d) => {
            let (a, b) = (build(a), build(b));
            let below = sign(&a) | sign(&b);
            Flat::Phrase(Box::new(a), Box::new(b), *d, below)
        }
        Node::And(a, b) | Node::Or(a, b) => {
            let and = matches!(node, Node::And(..));
            // A chain of one operator is as deep as it is long, so gather it with a stack. It
            // becomes a single set here; `binary` restores the shape of a chain without sorting.
            let mut chain: Vec<&Node> = vec![a, b];
            let mut children = Vec::new();
            while let Some(child) = chain.pop() {
                match child {
                    Node::And(a, b) if and => chain.extend([&**a, &**b]),
                    Node::Or(a, b) if !and => chain.extend([&**a, &**b]),
                    other => children.push(build(other)),
                }
            }
            let sign = children.iter().fold(0, |all, c| all | sign(c));
            Flat::Set { and, children, sign }
        }
    }
}

/// A substitute keeps the shape it was written in until the next [`ternary`].
fn substitute_tree(node: &Node) -> Flat {
    match node {
        Node::Val(_) => build(node),
        Node::Not(a) => {
            let a = substitute_tree(a);
            let below = sign(&a);
            Flat::Not(Box::new(a), below)
        }
        Node::Phrase(a, b, d) => {
            let (a, b) = (substitute_tree(a), substitute_tree(b));
            let below = sign(&a) | sign(&b);
            Flat::Phrase(Box::new(a), Box::new(b), *d, below)
        }
        Node::And(a, b) | Node::Or(a, b) => {
            let children = vec![substitute_tree(b), substitute_tree(a)];
            let sign = children.iter().fold(0, |all, c| all | sign(c));
            Flat::Set { and: matches!(node, Node::And(..)), children, sign }
        }
    }
}

/// Merge nested sets of one operator (PostgreSQL's `QTNTernary`).
fn ternary(flat: &mut Flat) {
    match flat {
        Flat::Leaf(_) => {}
        Flat::Not(a, _) => ternary(a),
        Flat::Phrase(a, b, ..) => {
            ternary(a);
            ternary(b);
        }
        Flat::Set { and, children, .. } => {
            let mut merged = Vec::with_capacity(children.len());
            for mut child in std::mem::take(children) {
                ternary(&mut child);
                match child {
                    Flat::Set { and: same, children: inner, .. } if same == *and => merged.extend(inner),
                    other => merged.push(other),
                }
            }
            *children = merged;
        }
    }
}

/// The order of PostgreSQL's `QTNodeCompare`: operators first, sets with more children first.
fn flat_cmp(a: &Flat, b: &Flat) -> Ordering {
    fn code(flat: &Flat) -> u8 {
        match flat {
            Flat::Leaf(_) => 0,
            Flat::Not(..) => 1,
            Flat::Set { and: true, .. } => 2,
            Flat::Set { .. } => 3,
            Flat::Phrase(..) => 4,
        }
    }
    match (a, b) {
        (Flat::Leaf(x), Flat::Leaf(y)) => node_cmp(x, y),
        (Flat::Not(x, _), Flat::Not(y, _)) => flat_cmp(x, y),
        (Flat::Set { and: x_and, children: x, .. }, Flat::Set { and: y_and, children: y, .. })
            if x_and == y_and =>
        {
            y.len().cmp(&x.len()).then_with(|| {
                x.iter().zip(y).map(|(x, y)| flat_cmp(x, y)).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
            })
        }
        (Flat::Phrase(x1, x2, dx, _), Flat::Phrase(y1, y2, dy, _)) => {
            flat_cmp(x2, y2).then_with(|| flat_cmp(x1, y1)).then_with(|| dy.cmp(dx))
        }
        _ => code(b).cmp(&code(a)),
    }
}

fn binary(flat: &Flat) -> Node {
    match flat {
        Flat::Leaf(n) => n.clone(),
        Flat::Not(a, _) => Node::negate(binary(a)),
        Flat::Phrase(a, b, d, _) => Node::phrase(binary(a), binary(b), *d),
        Flat::Set { and, children, .. } => {
            let join = |first: Node, second: Node| {
                if *and {
                    Node::and(second, first)
                } else {
                    Node::or(second, first)
                }
            };
            // PostgreSQL's `QTNBinary` joins the first two children, then the others from the
            // last one back to the third.
            let mut nodes = children.iter().map(binary);
            // At least two children: a set with fewer is replaced by its child.
            let (Some(first), second) = (nodes.next(), nodes.next()) else {
                return Node::Val(super::query::Operand { word: String::new(), weight: 0, prefix: false });
            };
            let start = match second {
                Some(second) => join(first, second),
                None => first,
            };
            nodes.rev().fold(start, join)
        }
    }
}

fn sort(flat: &mut Flat) {
    match flat {
        Flat::Leaf(_) => {}
        Flat::Not(a, _) => sort(a),
        Flat::Phrase(a, b, ..) => {
            sort(a);
            sort(b);
        }
        Flat::Set { children, .. } => {
            children.iter_mut().for_each(sort);
            children.sort_by(flat_cmp);
        }
    }
}

struct Rule {
    target: Flat,
    substitute: Option<Flat>,
}

/// Apply the rule below `node`; `None` removes the node.
fn apply(node: Flat, rule: &Rule, budget: &mut usize) -> TsResult<Option<Flat>> {
    let mut spend = |flat: &Option<Flat>| -> TsResult<()> {
        let size = flat.as_ref().map_or(0, |f| binary(f).count());
        *budget = budget.checked_sub(size).ok_or_else(|| too_long("tsquery is too large".into()))?;
        Ok(())
    };
    let (mine, wanted_sign) = (sign(&node), sign(&rule.target));
    if mine == wanted_sign && flat_cmp(&node, &rule.target).is_eq() {
        spend(&rule.substitute)?;
        return Ok(rule.substitute.clone());
    }
    let node = match node {
        Flat::Set { and, mut children, sign: own } => {
            // A subset of the children may match a target with the same operator.
            if let Flat::Set { and: other, children: wanted, .. } = &rule.target {
                if *other == and && children.len() > wanted.len() && mine & wanted_sign == wanted_sign {
                    let mut used = vec![false; children.len()];
                    let all = wanted.iter().all(|w| {
                        let at = (0..children.len()).find(|&i| !used[i] && flat_cmp(&children[i], w).is_eq());
                        if let Some(i) = at {
                            used[i] = true;
                        }
                        at.is_some()
                    });
                    if all {
                        let mut used = used.into_iter();
                        children.retain(|_| !used.next().unwrap_or(false));
                        spend(&rule.substitute)?;
                        // The node is sorted again with the substitute in it, and only then are
                        // the other children rewritten. The substitute is not rewritten again.
                        let mut rest: Vec<(Flat, bool)> = children.into_iter().map(|c| (c, false)).collect();
                        rest.extend(rule.substitute.clone().map(|c| (c, true)));
                        rest.iter_mut().for_each(|(child, _)| sort(child));
                        rest.sort_by(|(a, _), (b, _)| flat_cmp(a, b));
                        let mut kept = Vec::new();
                        for (child, substituted) in rest {
                            if substituted {
                                kept.push(child);
                            } else {
                                kept.extend(apply(child, rule, budget)?);
                            }
                        }
                        let set = collapse(and, kept, own);
                        return Ok(set);
                    }
                }
            }
            let mut rest = Vec::new();
            for child in children {
                rest.extend(apply(child, rule, budget)?);
            }
            return Ok(collapse(and, rest, own));
        }
        Flat::Not(a, own) => apply(*a, rule, budget)?.map(|a| Flat::Not(Box::new(a), own)),
        Flat::Phrase(a, b, d, own) => match (apply(*a, rule, budget)?, apply(*b, rule, budget)?) {
            (Some(a), Some(b)) => Some(Flat::Phrase(Box::new(a), Box::new(b), d, own)),
            (a, b) => a.or(b),
        },
        leaf => Some(leaf),
    };
    Ok(node)
}

fn collapse(and: bool, mut children: Vec<Flat>, sign: u32) -> Option<Flat> {
    if children.len() > 1 {
        Some(Flat::Set { and, children, sign })
    } else {
        children.pop()
    }
}

/// A query being rewritten one rule at a time. The query is put into canonical order before the
/// first rule.
pub struct Rewriter(Option<Flat>);

impl Rewriter {
    pub fn new(query: &TsQuery) -> Rewriter {
        let mut tree = query.root.as_ref().map(build);
        if let Some(node) = tree.as_mut() {
            sort(node);
        }
        Rewriter(tree)
    }

    /// The rules so far removed every term.
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// `resort` (the form that reads rules from a query) also makes the result of the rule canonical.
    pub fn apply(&mut self, target: &TsQuery, substitute: &TsQuery, resort: bool) -> TsResult<()> {
        let Some(target) = &target.root else { return Ok(()) };
        let Some(node) = self.0.take() else { return Ok(()) };
        let mut rule = Rule { target: build(target), substitute: substitute.root.as_ref().map(substitute_tree) };
        sort(&mut rule.target);
        self.0 = apply(node, &rule, &mut (MAX_NODES * 2))?;
        if let Some(t) = self.0.as_mut().filter(|_| resort) {
            ternary(t);
            sort(t);
        }
        Ok(())
    }

    pub fn finish(self) -> TsResult<TsQuery> {
        TsQuery::checked(self.0.as_ref().map(binary))
    }
}
