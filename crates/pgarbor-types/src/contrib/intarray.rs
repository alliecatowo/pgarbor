//! `intarray`: set operations on integer arrays without nulls, and the `query_int` searches
//! (`1 & (2 | !3)`) over them.

use super::{array, boolean, int4, scalar, text, Output};
use crate::array::Array;
use crate::datum::Datum;
use crate::oids;
use pgarbor_common::{PgError, Result, SqlState};

fn syntax() -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, "syntax error")
}

// --------------------------------------------------------------------------------------- query_int

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Val(i32),
    Not,
    And,
    Or,
}

/// A `query_int` in postfix order.
pub struct QueryInt(Vec<Item>);

/// The value of an operand's text as C's `strtol` with base 0 reads it: a leading zero means octal,
/// and reading stops at the first digit the base does not have.
fn operand(text: &str) -> Result<i32> {
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1, text),
    };
    let base = if digits.starts_with('0') { 8 } else { 10 };
    let mut value = 0i64;
    for d in digits.chars().map_while(|c| c.to_digit(base)) {
        value = value * i64::from(base) + i64::from(d);
        if value > i64::from(i32::MAX) + 1 {
            return Err(syntax());
        }
    }
    i32::try_from(sign * value).map_err(|_| syntax())
}

/// Binding strength of an operator.
fn priority(item: Item) -> u8 {
    match item {
        Item::Or => 1,
        Item::And => 2,
        Item::Not => 3,
        Item::Val(_) => 4,
    }
}

impl QueryInt {
    pub fn parse(s: &str) -> Result<QueryInt> {
        // The longest operand PostgreSQL's parser holds.
        const MAX_OPERAND: usize = 15;
        let mut out: Vec<Item> = Vec::new();
        // Pending operators; `None` is an open parenthesis.
        let mut pending: Vec<Option<Item>> = Vec::new();
        let mut open = 0usize;
        let mut want_operand = true;
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                ' ' => {}
                '0'..='9' | '-' if want_operand => {
                    let mut number = String::from(c);
                    while let Some(d) = chars.next_if(char::is_ascii_digit) {
                        number.push(d);
                        if number.len() > MAX_OPERAND {
                            return Err(syntax());
                        }
                    }
                    out.push(Item::Val(operand(&number)?));
                    want_operand = false;
                }
                '!' if want_operand => pending.push(Some(Item::Not)),
                '(' if want_operand => {
                    pending.push(None);
                    open += 1;
                }
                '&' | '|' if !want_operand => {
                    let op = if c == '&' { Item::And } else { Item::Or };
                    while let Some(Some(top)) = pending.last().copied() {
                        if priority(top) < priority(op) {
                            break;
                        }
                        out.push(top);
                        pending.pop();
                    }
                    pending.push(Some(op));
                    want_operand = true;
                }
                ')' if !want_operand && open > 0 => {
                    open -= 1;
                    while let Some(Some(top)) = pending.pop() {
                        out.push(top);
                    }
                }
                _ => return Err(syntax()),
            }
        }
        if want_operand || open > 0 {
            return Err(syntax());
        }
        out.extend(pending.into_iter().rev().flatten());
        Ok(QueryInt(out))
    }

    /// The canonical text.
    pub fn to_text(&self) -> String {
        // The operands of each item of the postfix form.
        let mut children = vec![(0usize, 0usize); self.0.len()];
        let mut roots = Vec::new();
        for (i, item) in self.0.iter().enumerate() {
            match item {
                Item::Val(_) => {}
                Item::Not => children[i].0 = roots.pop().unwrap_or_default(),
                Item::And | Item::Or => {
                    let right = roots.pop().unwrap_or_default();
                    children[i] = (roots.pop().unwrap_or_default(), right);
                }
            }
            roots.push(i);
        }
        enum Step {
            /// A node and the operator it is an operand of.
            Node(usize, Option<Item>),
            Text(&'static str),
        }
        let mut out = String::new();
        let mut steps: Vec<Step> = roots.pop().map(|r| Step::Node(r, None)).into_iter().collect();
        while let Some(step) = steps.pop() {
            let (i, parent) = match step {
                Step::Node(i, parent) => (i, parent),
                Step::Text(t) => {
                    out.push_str(t);
                    continue;
                }
            };
            let item = self.0[i];
            if let Item::Val(v) = item {
                out.push_str(&v.to_string());
                continue;
            }
            // PostgreSQL parenthesizes any operator under `!`, and `|` under any operator.
            if parent == Some(Item::Not) || (parent.is_some() && item == Item::Or) {
                out.push_str("( ");
                steps.push(Step::Text(" )"));
            }
            let (left, right) = children[i];
            if item == Item::Not {
                out.push('!');
                steps.push(Step::Node(left, Some(item)));
            } else {
                steps.push(Step::Node(right, Some(item)));
                steps.push(Step::Text(if item == Item::And { " & " } else { " | " }));
                steps.push(Step::Node(left, Some(item)));
            }
        }
        out
    }

    /// Whether the set of `values`, sorted, satisfies the query.
    pub fn matches(&self, values: &[i32]) -> bool {
        let mut stack: Vec<bool> = Vec::new();
        for item in &self.0 {
            let result = match item {
                Item::Val(v) => values.binary_search(v).is_ok(),
                Item::Not => !stack.pop().unwrap_or_default(),
                Item::And | Item::Or => {
                    let (a, b) = (stack.pop().unwrap_or_default(), stack.pop().unwrap_or_default());
                    if *item == Item::And { a && b } else { a || b }
                }
            };
            stack.push(result);
        }
        stack.pop().unwrap_or_default()
    }
}

// ------------------------------------------------------------------------------------------ arrays

/// The elements of argument `i`, which must have no nulls.
fn values(args: &[Datum], i: usize) -> Result<Vec<i32>> {
    array(args, i)?
        .items
        .iter()
        .map(|d| match d {
            Datum::Int4(n) => Ok(*n),
            Datum::Null => Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "array must not contain nulls")),
            _ => Err(PgError::internal("intarray element is not an integer")),
        })
        .collect()
}

/// [`values`], sorted and without duplicates.
fn set(args: &[Datum], i: usize) -> Result<Vec<i32>> {
    let mut v = values(args, i)?;
    v.sort_unstable();
    v.dedup();
    Ok(v)
}

/// A new one-dimensional array.
fn int_array(values: Vec<i32>) -> Result<Option<Output>> {
    let items = values.into_iter().map(Datum::Int4).collect();
    scalar(Datum::Array(Box::new(Array::from_vec(oids::INT4, items))))
}

/// `values` in the shape of `source`: as it is if the length is unchanged, and otherwise with the
/// new length as the first dimension's and 1 for the others.
fn reshaped(source: &Array, values: Vec<i32>) -> Result<Option<Output>> {
    if values.is_empty() {
        return int_array(values);
    }
    let mut dims = source.dims.clone();
    if values.len() != source.items.len() {
        let mut length = values.len() as i32;
        for dim in &mut dims {
            dim.0 = length;
            length = 1;
        }
    }
    let items = values.into_iter().map(Datum::Int4).collect();
    scalar(Datum::Array(Box::new(Array { elem: source.elem, dims, items })))
}

fn sorted(args: &[Datum], direction: Option<&str>) -> Result<Option<Output>> {
    let mut v = values(args, 0)?;
    // PostgreSQL looks at the direction only when there is something to sort.
    let descending = match direction {
        Some(d) if v.len() >= 2 => {
            if d.eq_ignore_ascii_case("desc") {
                true
            } else if d.eq_ignore_ascii_case("asc") {
                false
            } else {
                return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "second parameter must be \"ASC\" or \"DESC\""));
            }
        }
        _ => false,
    };
    v.sort_unstable();
    if descending {
        v.reverse();
    }
    reshaped(array(args, 0)?, v)
}

fn subarray(args: &[Datum]) -> Result<Option<Output>> {
    let v = values(args, 0)?;
    let count = v.len() as i64;
    let start = i64::from(int4(args, 1)?);
    let length = if args.len() > 2 { i64::from(int4(args, 2)?) } else { 0 };
    let start = match start {
        s if s > 0 => s - 1,
        s if s < 0 => count + s,
        _ => 0,
    };
    let end = match length {
        0 => count,
        l if l < 0 => count + l,
        l => start + l,
    };
    let (start, end) = (start.max(0), end.min(count));
    if start >= end {
        return int_array(Vec::new());
    }
    int_array(v[start as usize..end as usize].to_vec())
}

fn query(args: &[Datum], i: usize) -> Result<QueryInt> {
    QueryInt::parse(text(args, i)?)
}

pub(super) fn call(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    match symbol {
        "boolop" => boolean(query(args, 1)?.matches(&set(args, 0)?)),
        "rboolop" => boolean(query(args, 0)?.matches(&set(args, 1)?)),
        "querytree" => Err(PgError::internal("querytree is no longer implemented")),
        "_int_contains" | "_int_contained" => {
            let (a, b) = (set(args, 0)?, set(args, 1)?);
            let (outer, inner) = if symbol == "_int_contains" { (a, b) } else { (b, a) };
            boolean(inner.iter().all(|x| outer.binary_search(x).is_ok()))
        }
        "_int_overlap" => {
            let (a, b) = (set(args, 0)?, set(args, 1)?);
            boolean(b.iter().any(|x| a.binary_search(x).is_ok()))
        }
        "_int_same" | "_int_different" => {
            let (mut a, mut b) = (values(args, 0)?, values(args, 1)?);
            a.sort_unstable();
            b.sort_unstable();
            boolean((a == b) == (symbol == "_int_same"))
        }
        "_int_union" => {
            let mut a = values(args, 0)?;
            a.extend(values(args, 1)?);
            a.sort_unstable();
            a.dedup();
            int_array(a)
        }
        "_int_inter" | "intset_subtract" => {
            let (mut a, b) = (set(args, 0)?, set(args, 1)?);
            a.retain(|x| b.binary_search(x).is_ok() == (symbol == "_int_inter"));
            int_array(a)
        }
        "intset" => int_array(vec![int4(args, 0)?]),
        // The one function that takes nulls: it only counts.
        "icount" => scalar(Datum::Int4(array(args, 0)?.items.len() as i32)),
        "sort" => sorted(args, if args.len() > 1 { Some(text(args, 1)?) } else { None }),
        "sort_asc" => sorted(args, None),
        "sort_desc" => sorted(args, Some("desc")),
        "uniq" => {
            let mut v = values(args, 0)?;
            v.dedup();
            reshaped(array(args, 0)?, v)
        }
        "idx" => {
            let wanted = int4(args, 1)?;
            let at = values(args, 0)?.iter().position(|x| *x == wanted);
            scalar(Datum::Int4(at.map_or(0, |i| i as i32 + 1)))
        }
        "subarray" => subarray(args),
        "intarray_push_elem" => {
            let mut a = values(args, 0)?;
            a.push(int4(args, 1)?);
            int_array(a)
        }
        "intarray_push_array" => {
            let mut a = values(args, 0)?;
            a.extend(values(args, 1)?);
            int_array(a)
        }
        "intarray_del_elem" => {
            let unwanted = int4(args, 1)?;
            let mut v = values(args, 0)?;
            v.retain(|x| *x != unwanted);
            reshaped(array(args, 0)?, v)
        }
        "intset_union_elem" => {
            let mut a = values(args, 0)?;
            a.push(int4(args, 1)?);
            a.sort_unstable();
            a.dedup();
            int_array(a)
        }
        // Index support functions take `internal` arguments and cannot be called.
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_int_text_and_search() {
        let text = |s: &str| QueryInt::parse(s).map(|q| q.to_text()).ok();
        assert_eq!(text("1&2|3").as_deref(), Some("1 & 2 | 3"));
        assert_eq!(text("1|2|3").as_deref(), Some("( 1 | 2 ) | 3"));
        assert_eq!(text("1&(2&3)").as_deref(), Some("1 & 2 & 3"));
        assert_eq!(text("!!1&!(2|010)").as_deref(), Some("!( !1 ) & !( 2 | 8 )"));
        for bad in ["", "1&", "(1", "1)", "a", "99999999999"] {
            assert_eq!(text(bad), None, "{bad}");
        }
        let query = QueryInt::parse("3&!4");
        assert!(query.is_ok_and(|q| q.matches(&[1, 3]) && !q.matches(&[3, 4])));
    }
}
