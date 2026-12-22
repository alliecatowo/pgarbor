//! `ts_rewrite`: substitute a sub-query. `&` and `|` match as commutative and associative.
use super::query::{node_cmp, Node, TsQuery, MAX_NODES};
use super::{too_long, TsResult};

/// A query tree with chains of `&` or `|` flattened. Binary children are kept right operand
/// first, which is the order PostgreSQL sorts and rebuilds them in.
#[derive(Clone)]
enum Flat {
    Leaf(Node),
    Not(Box<Flat>),
    Set { and: bool, children: Vec<Flat> },
    Phrase(Box<Flat>, Box<Flat>, u16),
}

fn flatten(node: &Node) -> Flat {
    match node {
        Node::Val(_) => Flat::Leaf(node.clone()),
        Node::Not(a) => Flat::Not(Box::new(flatten(a))),
        Node::Phrase(a, b, d) => Flat::Phrase(Box::new(flatten(a)), Box::new(flatten(b)), *d),
        Node::And(a, b) | Node::Or(a, b) => {
            let and = matches!(node, Node::And(..));
            let mut children = Vec::new();
            // Right operand first; a chain is as deep as it is long, so walk it with a stack.
            let mut chain: Vec<&Node> = vec![a, b];
            while let Some(child) = chain.pop() {
                match child {
                    Node::And(a, b) if and => chain.extend([&**a, &**b]),
                    Node::Or(a, b) if !and => chain.extend([&**a, &**b]),
                    other => children.push(flatten(other)),
                }
            }
            Flat::Set { and, children }
        }
    }
}

fn binary(flat: &Flat) -> Node {
    match flat {
        Flat::Leaf(n) => n.clone(),
        Flat::Not(a) => Node::negate(binary(a)),
        Flat::Phrase(a, b, d) => Node::phrase(binary(a), binary(b), *d),
        Flat::Set { and, children } => {
            let join = |first: Node, second: Node| {
                if *and {
                    Node::and(second, first)
                } else {
                    Node::or(second, first)
                }
            };
            let mut nodes = children.iter().map(binary);
            // At least two children: a set with fewer is replaced by its child.
            let mut result = match nodes.next() {
                Some(first) => first,
                None => return Node::Val(super::query::Operand { word: String::new(), weight: 0, prefix: false }),
            };
            for next in nodes {
                result = join(result, next);
            }
            result
        }
    }
}

fn sort(flat: &mut Flat) {
    match flat {
        Flat::Leaf(_) => {}
        Flat::Not(a) => sort(a),
        Flat::Phrase(a, b, _) => {
            sort(a);
            sort(b);
        }
        Flat::Set { children, .. } => {
            children.iter_mut().for_each(sort);
            children.sort_by(|a, b| node_cmp(&binary(a), &binary(b)));
        }
    }
}

fn equal(a: &Flat, b: &Flat) -> bool {
    node_cmp(&binary(a), &binary(b)).is_eq()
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
    if equal(&node, &rule.target) {
        spend(&rule.substitute)?;
        return Ok(rule.substitute.clone());
    }
    let node = match node {
        Flat::Set { and, mut children } => {
            // A subset of the children may match a target with the same operator.
            if let Flat::Set { and: other, children: wanted } = &rule.target {
                if *other == and && children.len() > wanted.len() {
                    let mut used = vec![false; children.len()];
                    let all = wanted.iter().all(|w| {
                        let at = (0..children.len()).find(|&i| !used[i] && equal(&children[i], w));
                        if let Some(i) = at {
                            used[i] = true;
                        }
                        at.is_some()
                    });
                    if all {
                        let mut used = used.into_iter();
                        children.retain(|_| !used.next().unwrap_or(false));
                        spend(&rule.substitute)?;
                        // The substituted part is not rewritten again.
                        let mut rest = Vec::new();
                        for child in children {
                            rest.extend(apply(child, rule, budget)?);
                        }
                        rest.extend(rule.substitute.clone());
                        return Ok(collapse(and, rest));
                    }
                }
            }
            let mut rest = Vec::new();
            for child in children {
                rest.extend(apply(child, rule, budget)?);
            }
            return Ok(collapse(and, rest));
        }
        Flat::Not(a) => apply(*a, rule, budget)?.map(|a| Flat::Not(Box::new(a))),
        Flat::Phrase(a, b, d) => match (apply(*a, rule, budget)?, apply(*b, rule, budget)?) {
            (Some(a), Some(b)) => Some(Flat::Phrase(Box::new(a), Box::new(b), d)),
            (a, b) => a.or(b),
        },
        leaf => Some(leaf),
    };
    Ok(node)
}

fn collapse(and: bool, mut children: Vec<Flat>) -> Option<Flat> {
    if children.len() > 1 {
        Some(Flat::Set { and, children })
    } else {
        children.pop()
    }
}

/// A query being rewritten one rule at a time. The query is put into canonical order before the
/// first rule.
pub struct Rewriter(Option<Flat>);

impl Rewriter {
    pub fn new(query: &TsQuery) -> Rewriter {
        let mut tree = query.root.as_ref().map(flatten);
        if let Some(node) = tree.as_mut() {
            sort(node);
        }
        Rewriter(tree)
    }

    /// The rules so far removed every term.
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    /// `resort` also reorders the result of the rule (the form that reads rules from a query does).
    pub fn apply(&mut self, target: &TsQuery, substitute: &TsQuery, resort: bool) -> TsResult<()> {
        let Some(target) = &target.root else { return Ok(()) };
        let Some(node) = self.0.take() else { return Ok(()) };
        let mut rule = Rule { target: flatten(target), substitute: substitute.root.as_ref().map(flatten) };
        sort(&mut rule.target);
        self.0 = apply(node, &rule, &mut (MAX_NODES * 2))?;
        if let Some(t) = self.0.as_mut().filter(|_| resort) {
            sort(t);
        }
        Ok(())
    }

    pub fn finish(self) -> TsResult<TsQuery> {
        TsQuery::checked(self.0.as_ref().map(binary))
    }
}
