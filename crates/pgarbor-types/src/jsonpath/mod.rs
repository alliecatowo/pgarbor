//! The `jsonpath` type and the SQL/JSON path engine (PG18 `utils/adt/jsonpath*.c`).
//!
//! A `jsonpath` value is stored as `Datum::Text` holding its canonical output form; [`parse`] rebuilds
//! the tree when the path is evaluated.
pub mod datetime;
pub mod exec;
pub mod funcs;
mod lexer;
mod mutable;
pub use mutable::is_mutable;
mod parse;
mod print;

use crate::numeric::Numeric;

pub use exec::{Item, Vars};
pub use parse::parse;

/// A parsed path: `[strict] expression`.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonPath {
    pub strict: bool,
    pub expr: Node,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arith {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

/// One expression or predicate.
#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Null,
    Bool(bool),
    Number(Numeric),
    String(String),
    Variable(String),
    Root,
    Current,
    Last,
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    Not(Box<Node>),
    IsUnknown(Box<Node>),
    Exists(Box<Node>),
    Compare(Cmp, Box<Node>, Box<Node>),
    StartsWith(Box<Node>, Box<Node>),
    LikeRegex { expr: Box<Node>, pattern: String, flags: String },
    Arith(Arith, Box<Node>, Box<Node>),
    Plus(Box<Node>),
    Minus(Box<Node>),
    /// A primary followed by at least one accessor.
    Chain(Box<Node>, Vec<Step>),
}

impl Node {
    /// The operands of a binary operator. Unparenthesized operators build a left-deep tree as long
    /// as the input, so walkers follow the left operands with a loop instead of recursing.
    pub(super) fn operands(&self) -> Option<(&Node, &Node)> {
        match self {
            Node::And(a, b)
            | Node::Or(a, b)
            | Node::Compare(_, a, b)
            | Node::StartsWith(a, b)
            | Node::Arith(_, a, b) => Some((a, b)),
            _ => None,
        }
    }

    pub fn is_predicate(&self) -> bool {
        matches!(
            self,
            Node::And(..)
                | Node::Or(..)
                | Node::Not(_)
                | Node::IsUnknown(_)
                | Node::Exists(_)
                | Node::Compare(..)
                | Node::StartsWith(..)
                | Node::LikeRegex { .. }
        )
    }
}

/// One accessor.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Key(String),
    AnyKey,
    AnyArray,
    /// `[a, b to c, ...]`
    Index(Vec<(Node, Option<Node>)>),
    /// `.**{first to last}`; `u32::MAX` stands for `last`.
    Any(u32, u32),
    Filter(Box<Node>),
    Method(Method),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Method {
    Type,
    Size,
    Double,
    Ceiling,
    Floor,
    Abs,
    KeyValue,
    BigInt,
    Boolean,
    Integer,
    Number,
    StringOf,
    Decimal(Option<Numeric>, Option<Numeric>),
    Datetime(Option<String>),
    Date,
    Time(Option<Numeric>),
    TimeTz(Option<Numeric>),
    Timestamp(Option<Numeric>),
    TimestampTz(Option<Numeric>),
}

impl Method {
    pub fn name(&self) -> &'static str {
        match self {
            Method::Type => "type",
            Method::Size => "size",
            Method::Double => "double",
            Method::Ceiling => "ceiling",
            Method::Floor => "floor",
            Method::Abs => "abs",
            Method::KeyValue => "keyvalue",
            Method::BigInt => "bigint",
            Method::Boolean => "boolean",
            Method::Integer => "integer",
            Method::Number => "number",
            Method::StringOf => "string",
            Method::Decimal(..) => "decimal",
            Method::Datetime(_) => "datetime",
            Method::Date => "date",
            Method::Time(_) => "time",
            Method::TimeTz(_) => "time_tz",
            Method::Timestamp(_) => "timestamp",
            Method::TimestampTz(_) => "timestamp_tz",
        }
    }
}

impl JsonPath {
    /// True when the path can only return the same items in every time zone and session (PG
    /// `jspIsMutable` inverted is not needed here; this reports use of datetime comparison methods).
    pub fn to_text(&self) -> pgarbor_common::Result<String> {
        print::to_text(self)
    }
}

/// `jsonpath_in`: validate and canonicalize.
pub fn canonicalize(s: &str) -> pgarbor_common::Result<String> {
    parse(s)?.to_text()
}

#[cfg(test)]
mod tests;
