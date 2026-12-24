//! The items a `tsvector` must have to match a `tsquery`, so that `@@` reads the posting lists of the
//! query's words and not the whole index. The index has no positions or weights, so every row found is
//! rechecked: a phrase asks for its words, a weighted operand for its word.
//!
//! A negation requires nothing. So does an OR with such a side, and a prefix operand where item order is
//! not the byte order of the words (ICU sort keys); the whole index is read for a query that requires
//! nothing.
use pgarbor_common::Result;
use pgarbor_types::text::collate::TextOrder;
use pgarbor_types::tsearch::query::{Node, Operand};
use pgarbor_types::{Datum, TypeEnv, TypeId};

use super::entries::{bounded, tagged, MAX_ITEM};
use super::jsonpath::Need;

/// `None` when `node` requires no item.
pub(super) fn need(env: &dyn TypeEnv, node: &Node) -> Result<Option<Need>> {
    Ok(match node {
        Node::Val(operand) => word(env, operand)?,
        Node::Not(_) => None,
        Node::And(a, b) | Node::Phrase(a, b, _) => match (need(env, a)?, need(env, b)?) {
            (Some(a), Some(b)) => Some(Need::All(vec![a, b])),
            (a, b) => a.or(b),
        },
        Node::Or(a, b) => match (need(env, a)?, need(env, b)?) {
            (Some(a), Some(b)) => Some(Need::Any(vec![a, b])),
            _ => None,
        },
    })
}

fn word(env: &dyn TypeEnv, operand: &Operand) -> Result<Option<Need>> {
    let mut item = tagged(env, b'L', TypeId::TEXT, &Datum::text(&operand.word))?;
    if !operand.prefix {
        return Ok(Some(Need::Item(bounded(item)?.0)));
    }
    if !matches!(env.text_order(), TextOrder::CodePoint | TextOrder::Bytes(_)) {
        return Ok(None);
    }
    // Without the terminator of the string, and no longer than the part a cut item keeps of its own.
    item.truncate(item.len().saturating_sub(2).min(MAX_ITEM));
    Ok(Some(Need::Prefix(item)))
}
