//! Index conditions implied by `column LIKE 'prefix%'` (PG `like_support.c`), for btree keys ordered
//! byte by byte: the `*_pattern_ops` classes and the C / POSIX collations.
use pgarbor_common::Oid;
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpExpr, OpRef};
use pgarbor_types::catalog_data::{builtin_operator, Volatility};
use pgarbor_types::{Datum, TypeId};

/// `text_pattern_ops` and `varchar_pattern_ops` of btree.
const PATTERN_OPCLASSES: [Oid; 2] = [4217, 4218];
/// The C and POSIX collations.
const BYTE_COLLATIONS: [Oid; 2] = [950, 951];

const TEXT_EQ: Oid = 98;
const TEXT_LT: Oid = 664;
const TEXT_GE: Oid = 667;
const TEXT_PATTERN_LT: Oid = 2314;
const TEXT_PATTERN_GE: Oid = 2317;

/// What a LIKE pattern demands of a value, as index conditions.
pub(crate) enum Implied {
    /// The pattern has no wildcard: `column = value`.
    Equal(BoundExpr, BoundExpr),
    /// `column >= prefix`, and `column < next` unless no string is greater than every match.
    Range { lower: (BoundExpr, BoundExpr), upper: Option<(BoundExpr, BoundExpr)> },
}

/// The conditions `qual` implies for the key column that `is_key` recognizes. Each is a pair of
/// (condition, its value).
pub(crate) fn implied(
    qual: &BoundExpr,
    opclass: Oid,
    collation: Oid,
    is_key: &dyn Fn(&BoundExpr) -> bool,
) -> Option<Implied> {
    let pattern_class = PATTERN_OPCLASSES.contains(&opclass);
    if !pattern_class && !BYTE_COLLATIONS.contains(&collation) {
        return None;
    }
    let ExprKind::Op(o) = &qual.kind else { return None };
    let [column, pattern] = o.args.as_slice() else { return None };
    if o.op.name != "~~" || !is_key(column) {
        return None;
    }
    let ExprKind::Const(Datum::Text(pattern)) = &pattern.kind else { return None };
    let (prefix, exact) = fixed_prefix(pattern);
    let condition = |op: Oid, value: String| {
        let op = builtin_operator(op)?;
        let op = OpRef {
            op: op.oid,
            proc: op.proc,
            name: op.name.to_string(),
            volatility: Volatility::Immutable,
            strict: true,
        };
        let value = BoundExpr::constant(Datum::Text(value), TypeId::TEXT);
        let cond = OpExpr { op, args: vec![column.clone(), value.clone()] };
        Some((BoundExpr::new(ExprKind::Op(Box::new(cond)), qual.ty), value))
    };
    if exact {
        let (cond, value) = condition(TEXT_EQ, prefix)?;
        return Some(Implied::Equal(cond, value));
    }
    if prefix.is_empty() {
        return None;
    }
    let (ge, lt) = if pattern_class { (TEXT_PATTERN_GE, TEXT_PATTERN_LT) } else { (TEXT_GE, TEXT_LT) };
    let upper = match greater_string(&prefix) {
        Some(next) => Some(condition(lt, next)?),
        None => None,
    };
    Some(Implied::Range { lower: condition(ge, prefix)?, upper })
}

/// The literal text every match of `pattern` starts with, and whether that is the whole pattern.
fn fixed_prefix(pattern: &str) -> (String, bool) {
    let mut prefix = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '%' | '_' => return (prefix, false),
            // A trailing escape is an error the LIKE filter reports.
            '\\' => match chars.next() {
                Some(escaped) => prefix.push(escaped),
                None => return (prefix, false),
            },
            c => prefix.push(c),
        }
    }
    (prefix, true)
}

/// The smallest string of the same or shorter length above every string starting with `prefix`.
fn greater_string(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        let next = (u32::from(last) + 1..=u32::from(char::MAX)).find_map(char::from_u32);
        if let Some(next) = next {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_and_upper_bound() {
        assert_eq!(fixed_prefix("x12%"), ("x12".to_string(), false));
        assert_eq!(fixed_prefix("a\\%b"), ("a%b".to_string(), true));
        assert_eq!(greater_string("x12").as_deref(), Some("x13"));
        assert_eq!(greater_string("a\u{10FFFF}").as_deref(), Some("b"));
    }
}
