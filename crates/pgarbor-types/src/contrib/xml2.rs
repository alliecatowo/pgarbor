//! `xml2`: XPath queries over documents held as text. `xpath_table` (which runs a query) and
//! `xslt_process` are not implemented.

use super::{boolean, scalar, text, Output, Session};
use crate::datum::Datum;
use crate::xml::parser::{self, Doc, Kind, Options};
use crate::xml::serialize::{self, Style};
use crate::xml::xpath::{self, Evaluator, NodeRef, Value};
use pgarbor_common::{PgError, Result, SqlState};

/// The document in `s`, or `None` when it is not well formed.
fn document(s: &str) -> Option<Doc> {
    crate::xml::parse_value(s, true, false).ok()?;
    parser::parse(s, Options { document: true, drop_blanks: false, strict_namespaces: false }).ok()
}

/// Evaluate `path` from the root element; `None` when the document does not parse.
fn evaluate<T>(args: &[Datum], path: &str, finish: impl FnOnce(&Evaluator, Value) -> T) -> Result<Option<T>> {
    let Some(doc) = document(text(args, 0)?) else { return Ok(None) };
    let failed = |e: xpath::Error| {
        let (xpath::Error::Syntax(detail) | xpath::Error::Eval(detail)) = e;
        PgError::new(SqlState(*b"10608"), "XPath Syntax Error").with_detail(detail)
    };
    let path = xpath::compile(path).map_err(failed)?;
    let root = doc.nodes.iter().position(|n| n.kind == Kind::Element).unwrap_or(0);
    // No prefix is declared, not even those of the document. A path that cannot be evaluated has no result.
    let evaluator = Evaluator { doc: &doc, namespaces: &[] };
    Ok(evaluator.evaluate(&path, NodeRef::node(root)).ok().map(|value| finish(&evaluator, value)))
}

/// How `node_list` separates and wraps the nodes of a result.
enum Layout<'a> {
    /// The text of each node.
    Plain { separator: &'a str },
    /// The markup of each node, in elements of these names (none when empty).
    Markup { around: &'a str, each: &'a str },
}

fn node_markup(out: &mut String, doc: &Doc, node: NodeRef) {
    let n = &doc.nodes[node.id];
    let style = Style { format: false, ascii_text: false, ascii_attr: false };
    match n.kind {
        Kind::Attribute => {
            out.push(' ');
            out.push_str(&n.qname());
            out.push_str("=\"");
            serialize::escape_attr(out, &n.value, false);
            out.push('"');
        }
        _ => serialize::node(out, doc, node.id, style, &[]),
    }
}

fn result_text(session: &Session, doc: &Doc, value: Value, layout: Layout) -> String {
    let nodes = match value {
        Value::Nodes(nodes) => nodes,
        Value::Str(s) => return s,
        other => {
            let kind = if matches!(other, Value::Bool(_)) { 2 } else { 3 };
            (session.notice)(PgError::notice(format!("unsupported XQuery result: {kind}")));
            return "<unsupported/>".to_string();
        }
    };
    let (around, each) = match layout {
        Layout::Plain { separator } => {
            return nodes.iter().map(|n| xpath::string_value(doc, *n)).collect::<Vec<_>>().join(separator);
        }
        Layout::Markup { around, each } => (around, each),
    };
    fn wrapped(out: &mut String, tag: &str, inner: impl FnOnce(&mut String)) {
        if tag.is_empty() {
            return inner(out);
        }
        out.push_str(&format!("<{tag}>"));
        inner(out);
        out.push_str(&format!("</{tag}>"));
    }
    let mut out = String::new();
    wrapped(&mut out, around, |out| {
        for node in nodes {
            wrapped(out, each, |out| node_markup(out, doc, node));
        }
    });
    out
}

pub(super) fn call(session: &Session, symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    let nullable = |value: Option<Datum>| scalar(value.unwrap_or(Datum::Null));
    match symbol {
        "xml_is_well_formed" => boolean(document(text(args, 0)?).is_some()),
        "xml_encode_special_chars" => {
            let mut out = String::new();
            for c in text(args, 0)?.chars() {
                match c {
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '&' => out.push_str("&amp;"),
                    '"' => out.push_str("&quot;"),
                    '\r' => out.push_str("&#13;"),
                    c => out.push(c),
                }
            }
            scalar(Datum::Text(out))
        }
        "xpath_nodeset" | "xpath_list" => {
            let layout = if symbol == "xpath_list" {
                Layout::Plain { separator: text(args, 2)? }
            } else {
                Layout::Markup { around: text(args, 2)?, each: text(args, 3)? }
            };
            let out = evaluate(args, text(args, 1)?, |e, v| Datum::Text(result_text(session, e.doc, v, layout)))?;
            nullable(out)
        }
        "xpath_string" => {
            nullable(evaluate(args, text(args, 1)?, |e, v| Datum::Text(e.to_string(&v)))?)
        }
        "xpath_number" => {
            let number = evaluate(args, text(args, 1)?, |e, v| e.to_number(&v))?;
            nullable(number.filter(|n| !n.is_nan()).map(|n| Datum::Float4(n as f32)))
        }
        "xpath_bool" => boolean(evaluate(args, text(args, 1)?, |_, v| Evaluator::to_bool(&v))?.unwrap_or(false)),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::IoConfig;
    use crate::registry::BuiltinTypeEnv;

    fn test_session<'a>(env: &'a BuiltinTypeEnv, io: &'a IoConfig) -> Session<'a> {
        Session {
            env,
            io,
            setting: &|_| None,
            set_setting: &|_, _| Ok(()),
            notice: &|_| {},
            check_interrupts: &|| Ok(()),
        }
    }

    #[test]
    fn xpath_string_rejects_unbalanced_parens() {
        let env = BuiltinTypeEnv;
        let io = IoConfig::default();
        let session = test_session(&env, &io);
        let err = call(
            &session,
            "xpath_string",
            &[Datum::Text("<a/>".into()), Datum::Text("1) + (2".into())],
        )
        .err()
        .expect("unbalanced XPath must error");
        assert_eq!(err.sqlstate, SqlState(*b"10608"));

        let ok = call(
            &session,
            "xpath_string",
            &[Datum::Text("<a>hello</a>".into()), Datum::Text("/a".into())],
        )
        .unwrap();
        assert!(matches!(ok, Some(Output::Scalar(Datum::Text(s))) if s == "hello"));
    }
}
