//! Canonical text of a path (PG `jsonPathToCString` / `printJsonPathItem`).
use super::{Arith, Cmp, JsonPath, Method, Node, Step};
use crate::json::parse::escape_json;
use crate::numeric::io::format_numeric;
use pgarbor_common::Result;

pub(super) fn to_text(path: &JsonPath) -> Result<String> {
    let mut out = String::new();
    if path.strict {
        out.push_str("strict ");
    }
    node(&mut out, &path.expr, true)?;
    Ok(out)
}

/// PG `operationPriority`.
fn priority(n: &Node) -> u8 {
    match n {
        Node::Or(..) => 0,
        Node::And(..) => 1,
        Node::Compare(..) | Node::StartsWith(..) => 2,
        Node::Arith(Arith::Add | Arith::Sub, ..) => 3,
        Node::Arith(..) => 4,
        Node::Plus(_) | Node::Minus(_) => 5,
        Node::Chain(head, _) => priority(head),
        _ => 6,
    }
}

fn operator(n: &Node) -> &'static str {
    match n {
        Node::And(..) => "&&",
        Node::Or(..) => "||",
        Node::StartsWith(..) => "starts with",
        Node::Compare(Cmp::Eq, ..) => "==",
        Node::Compare(Cmp::Ne, ..) => "!=",
        Node::Compare(Cmp::Lt, ..) => "<",
        Node::Compare(Cmp::Le, ..) => "<=",
        Node::Compare(Cmp::Gt, ..) => ">",
        Node::Compare(Cmp::Ge, ..) => ">=",
        Node::Arith(Arith::Add, ..) => "+",
        Node::Arith(Arith::Sub, ..) => "-",
        Node::Arith(Arith::Mul, ..) => "*",
        Node::Arith(Arith::Div, ..) => "/",
        Node::Arith(Arith::Mod, ..) => "%",
        _ => "",
    }
}

/// A binary operator and the chain of binary operators on its left, without recursing down it.
fn binary(out: &mut String, top: &Node, brackets: bool) -> Result<()> {
    let mut spine = Vec::new();
    let (mut left, mut brackets) = (top, brackets);
    while let Some((a, b)) = left.operands() {
        if brackets {
            out.push('(');
        }
        spine.push((left, b, brackets));
        brackets = priority(a) <= priority(left);
        left = a;
    }
    node(out, left, brackets)?;
    for (me, right, brackets) in spine.into_iter().rev() {
        out.push(' ');
        out.push_str(operator(me));
        out.push(' ');
        node(out, right, priority(right) <= priority(me))?;
        if brackets {
            out.push(')');
        }
    }
    Ok(())
}

fn node(out: &mut String, n: &Node, brackets: bool) -> Result<()> {
    match n {
        Node::Null => out.push_str("null"),
        Node::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Node::Number(v) => out.push_str(&format_numeric(v)?),
        Node::String(s) => out.push_str(&escape_json(s)),
        Node::Variable(v) => {
            out.push('$');
            out.push_str(&escape_json(v));
        }
        Node::Root => out.push('$'),
        Node::Current => out.push('@'),
        Node::Last => out.push_str("last"),
        Node::And(..) | Node::Or(..) | Node::StartsWith(..) | Node::Compare(..) | Node::Arith(..) => {
            binary(out, n, brackets)?;
        }
        Node::Not(a) => {
            out.push_str("!(");
            node(out, a, false)?;
            out.push(')');
        }
        Node::IsUnknown(a) => {
            out.push('(');
            node(out, a, false)?;
            out.push_str(") is unknown");
        }
        Node::Exists(a) => {
            out.push_str("exists (");
            node(out, a, false)?;
            out.push(')');
        }
        Node::Plus(a) | Node::Minus(a) => {
            if brackets {
                out.push('(');
            }
            out.push(if matches!(n, Node::Plus(_)) { '+' } else { '-' });
            node(out, a, priority(a) <= priority(n))?;
            if brackets {
                out.push(')');
            }
        }
        Node::LikeRegex { expr, pattern, flags } => {
            if brackets {
                out.push('(');
            }
            node(out, expr, priority(expr) <= 6)?;
            out.push_str(" like_regex ");
            out.push_str(&escape_json(pattern));
            if !flags.is_empty() {
                out.push_str(" flag \"");
                out.push_str(flags);
                out.push('"');
            }
            if brackets {
                out.push(')');
            }
        }
        Node::Chain(head, steps) => {
            if matches!(**head, Node::Number(_)) {
                out.push('(');
                node(out, head, false)?;
                out.push(')');
            } else {
                // A parenthesized head keeps its parentheses in front of accessors.
                node(out, head, true)?;
            }
            for s in steps {
                step(out, s)?;
            }
        }
    }
    Ok(())
}

fn step(out: &mut String, s: &Step) -> Result<()> {
    match s {
        Step::Key(k) => {
            out.push('.');
            out.push_str(&escape_json(k));
        }
        Step::AnyKey => out.push_str(".*"),
        Step::AnyArray => out.push_str("[*]"),
        Step::Index(list) => {
            out.push('[');
            for (i, (from, to)) in list.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                node(out, from, false)?;
                if let Some(to) = to {
                    out.push_str(" to ");
                    node(out, to, false)?;
                }
            }
            out.push(']');
        }
        Step::Any(first, last) => {
            out.push_str(".**");
            let level = |v: u32| if v == u32::MAX { "last".to_string() } else { v.to_string() };
            if *first == 0 && *last == u32::MAX {
            } else if first == last {
                out.push_str(&format!("{{{}}}", level(*first)));
            } else {
                out.push_str(&format!("{{{} to {}}}", level(*first), level(*last)));
            }
        }
        Step::Filter(p) => {
            out.push_str("?(");
            node(out, p, false)?;
            out.push(')');
        }
        Step::Method(m) => {
            out.push('.');
            out.push_str(m.name());
            out.push('(');
            match m {
                Method::Decimal(precision, scale) => {
                    if let Some(p) = precision {
                        out.push_str(&format_numeric(p)?);
                    }
                    if let Some(s) = scale {
                        out.push(',');
                        out.push_str(&format_numeric(s)?);
                    }
                }
                Method::Datetime(Some(t)) => out.push_str(&escape_json(t)),
                Method::Time(Some(p)) | Method::TimeTz(Some(p)) | Method::Timestamp(Some(p)) | Method::TimestampTz(Some(p)) => {
                    out.push_str(&format_numeric(p)?);
                }
                _ => {}
            }
            out.push(')');
        }
    }
    Ok(())
}
