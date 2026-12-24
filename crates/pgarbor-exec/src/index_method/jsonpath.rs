//! What a `jsonpath` query (`@?`, `@@`) requires of the items of a document.
//!
//! The answer is a tree of items joined by AND and OR ([`Need`]). Every document the operator accepts
//! satisfies it; others may too, so the rows are rechecked. `None` means the query requires no item.
//!
//! | part of the path | required |
//! |---|---|
//! | `.key` | the key (`jsonb_ops`); it extends the path hash (`jsonb_path_ops`) |
//! | `[*]`, `[0]` | nothing, items do not tell arrays from their elements |
//! | `.*`, `.**` | nothing, and the path hash is unknown from there on |
//! | `? (condition)` | what the condition requires, `@` being the path so far |
//! | `.method()` | nothing, and what follows is about computed values |
//! | `path == scalar` | the path and the scalar at its end |
//! | other comparisons, `starts with`, `like_regex`, `exists` | the paths, which must yield something |
//! | `&&`, <code>&#124;&#124;</code> | both sides, either side (exchanged under `!`) |
//!
//! Nothing else under `!` requires an item: a condition also fails when its path yields nothing.
use pgarbor_common::Result;
use pgarbor_types::compare::pg_hash_bytes_extended;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::json::Jsonb;
use pgarbor_types::jsonpath::{Cmp, JsonPath, Node, Step};

use super::entries::{bounded, json_key, json_path_item, json_scalar};

/// Items a document must have.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Need {
    Item(Vec<u8>),
    /// An item that starts with these bytes (a `tsquery` prefix operand).
    Prefix(Vec<u8>),
    All(Vec<Need>),
    Any(Vec<Need>),
}

/// All of `parts`; `None` when there are none.
fn all(parts: impl IntoIterator<Item = Need>) -> Option<Need> {
    let mut out = Vec::new();
    for p in parts {
        match p {
            Need::All(inner) => out.extend(inner),
            one => out.push(one),
        }
    }
    if out.len() > 1 {
        return Some(Need::All(out));
    }
    out.pop()
}

/// Items `doc @? path` requires: the path yields something.
pub(super) fn exists(env: &dyn TypeEnv, by_path: bool, path: &JsonPath) -> Result<Option<Need>> {
    let x = Extract { env, by_path };
    x.path(&path.expr, &Place::root(), None)
}

/// Items `doc @@ path` requires: the predicate is true, or the first thing the path yields is `true`.
pub(super) fn matches(env: &dyn TypeEnv, by_path: bool, path: &JsonPath) -> Result<Option<Need>> {
    let x = Extract { env, by_path };
    if path.expr.is_predicate() {
        x.condition(&path.expr, &Place::root(), false)
    } else {
        x.path(&path.expr, &Place::root(), Some(&Jsonb::Bool(true)))
    }
}

/// Where in the document a path has arrived.
#[derive(Clone)]
struct Place {
    /// `jsonb_ops`: items of the object keys on the way.
    keys: Vec<Vec<u8>>,
    /// `jsonb_path_ops`: hash of the object keys on the way, `None` when the path does not name them all.
    hash: Option<u64>,
}

impl Place {
    fn root() -> Place {
        Place { keys: Vec::new(), hash: Some(0) }
    }
}

struct Extract<'a> {
    env: &'a dyn TypeEnv,
    /// `jsonb_path_ops` rather than `jsonb_ops`.
    by_path: bool,
}

impl Extract<'_> {
    /// Items required for `node`, a path that starts at `$` or at `@` = `at`, to yield something: the scalar
    /// `value` when given.
    fn path(&self, node: &Node, at: &Place, value: Option<&Jsonb>) -> Result<Option<Need>> {
        let (start, steps) = match node {
            Node::Chain(start, steps) => (start.as_ref(), steps.as_slice()),
            other => (other, &[][..]),
        };
        let mut here = match start {
            Node::Root => Place::root(),
            Node::Current => at.clone(),
            _ => return Ok(None),
        };
        let mut needs = Vec::new();
        let mut computed = false;
        for step in steps {
            match step {
                Step::Key(k) => {
                    let key = json_key(self.env, k)?;
                    if self.by_path {
                        here.hash = here.hash.map(|h| pg_hash_bytes_extended(&key, h)).transpose()?;
                    } else {
                        here.keys.push(bounded(key)?.0);
                    }
                }
                Step::AnyArray | Step::Index(_) => {}
                Step::AnyKey | Step::Any(..) => here.hash = None,
                Step::Filter(condition) => needs.extend(self.condition(condition, &here, false)?),
                Step::Method(_) => {
                    computed = true;
                    break;
                }
            }
        }
        if let (Some(v), false) = (value, computed) {
            needs.extend(self.scalar(v, &here)?);
        }
        needs.extend(here.keys.into_iter().map(Need::Item));
        Ok(all(needs))
    }

    /// The scalar `v` at `here`.
    fn scalar(&self, v: &Jsonb, here: &Place) -> Result<Option<Need>> {
        if self.by_path {
            return here.hash.map(|h| json_path_item(self.env, v, h).map(Need::Item)).transpose();
        }
        let value = Need::Item(bounded(json_scalar(self.env, v)?)?.0);
        Ok(Some(match v {
            // A string that is an array element is stored like a key.
            Jsonb::String(s) => Need::Any(vec![value, Need::Item(bounded(json_key(self.env, s)?)?.0)]),
            _ => value,
        }))
    }

    /// Items required for the predicate `node` to be true, or false when `negated`.
    fn condition(&self, node: &Node, at: &Place, negated: bool) -> Result<Option<Need>> {
        match node {
            Node::And(..) | Node::Or(..) => {
                let is_and = matches!(node, Node::And(..));
                let parts = operands(node, is_and).into_iter().map(|n| self.condition(n, at, negated));
                if is_and != negated {
                    return Ok(all(parts.collect::<Result<Vec<_>>>()?.into_iter().flatten()));
                }
                // A side that requires nothing leaves nothing required of the whole.
                Ok(parts.collect::<Result<Option<Vec<_>>>>()?.map(Need::Any))
            }
            Node::Not(inner) => self.condition(inner, at, !negated),
            _ if negated => Ok(None),
            Node::Exists(p) | Node::StartsWith(p, _) | Node::LikeRegex { expr: p, .. } => self.path(p, at, None),
            Node::Compare(cmp, a, b) => match (cmp, literal(a), literal(b)) {
                (Cmp::Eq, None, Some(v)) => self.path(a, at, Some(&v)),
                (Cmp::Eq, Some(v), None) => self.path(b, at, Some(&v)),
                _ => Ok(all([self.path(a, at, None)?, self.path(b, at, None)?].into_iter().flatten())),
            },
            _ => Ok(None),
        }
    }
}

/// Operands of a run of `&&` (`is_and`) or `||`. The parser builds left-deep trees as long as the input.
fn operands(mut node: &Node, is_and: bool) -> Vec<&Node> {
    let mut out = Vec::new();
    loop {
        match node {
            Node::And(a, b) if is_and => {
                out.push(b.as_ref());
                node = a;
            }
            Node::Or(a, b) if !is_and => {
                out.push(b.as_ref());
                node = a;
            }
            _ => {
                out.push(node);
                return out;
            }
        }
    }
}

fn literal(node: &Node) -> Option<Jsonb> {
    match node {
        Node::Null => Some(Jsonb::Null),
        Node::Bool(b) => Some(Jsonb::Bool(*b)),
        Node::Number(n) => Some(Jsonb::Number(n.clone())),
        Node::String(s) => Some(Jsonb::String(s.clone())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_types::registry::BuiltinTypeEnv;
    use pgarbor_types::jsonpath::parse;

    fn key(k: &str) -> Need {
        Need::Item(json_key(&BuiltinTypeEnv, k).expect("key"))
    }

    fn scalar(v: Jsonb) -> Need {
        Need::Item(json_scalar(&BuiltinTypeEnv, &v).expect("scalar"))
    }

    fn need(by_path: bool, path: &str) -> Option<Need> {
        matches(&BuiltinTypeEnv, by_path, &parse(path).expect("jsonpath")).expect("need")
    }

    #[test]
    fn a_path_requires_its_keys_and_the_scalar_it_is_compared_with() {
        let yes = || scalar(Jsonb::Bool(true));
        assert_eq!(need(false, "$.a.b == true"), all([yes(), key("a"), key("b")]));
        assert_eq!(need(false, "$.a > 5"), Some(key("a")));
        assert_eq!(need(false, "$.a.size() == 1"), Some(key("a")));
        let either = Need::Any(vec![scalar(Jsonb::String("x".into())), key("x")]);
        assert_eq!(need(false, "$.a == \"x\""), all([either, key("a")]));
        assert_eq!(need(false, "$.a == true || $.b == true"), Some(Need::Any(vec![
            Need::All(vec![yes(), key("b")]),
            Need::All(vec![yes(), key("a")]),
        ])));
        assert_eq!(need(false, "!(!($.a == true))"), need(false, "$.a == true"));
    }

    #[test]
    fn nothing_is_required_when_a_document_without_items_can_match() {
        for path in ["!($.a == 1)", "$.a == 1 || !($.b == 1)", "($.a == 1) is unknown", "$ > 1"] {
            assert_eq!(need(false, path), None, "{path}");
        }
        assert!(exists(&BuiltinTypeEnv, false, &parse("$.a == 1").expect("jsonpath")).expect("need").is_none());
    }

    #[test]
    fn a_path_hash_needs_every_key_by_name() {
        let item = |j: &Jsonb, keys: &[&str]| {
            let hash = keys.iter().fold(0, |h, k| {
                pg_hash_bytes_extended(&json_key(&BuiltinTypeEnv, k).expect("key"), h).expect("hash")
            });
            Some(Need::Item(json_path_item(&BuiltinTypeEnv, j, hash).expect("item")))
        };
        assert_eq!(need(true, "$.a[*].b == null"), item(&Jsonb::Null, &["a", "b"]));
        assert_eq!(need(true, "$.a ? (@.b == true).c > 1"), item(&Jsonb::Bool(true), &["a", "b"]));
        for path in ["$.a > 1", "$.*.b == 1", "$.**.b == 1"] {
            assert_eq!(need(true, path), None, "{path}");
        }
    }
}
