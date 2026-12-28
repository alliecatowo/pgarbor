//! The builtin xml functions and `xmlagg` (PG `utils/adt/xml.c`).
use pgarbor_common::{PgError, Result, SqlState};

use super::parser::{self, Doc, Kind, Options};
use super::xpath::{self, Evaluator, NodeRef, Value};
use super::{comment, concat, escape_text, parse_value, serialize};
use crate::array::Array;
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::Datum;
use crate::agg::AggState;
use crate::func::{FuncImpl, ScalarFn};
use crate::oids;

fn text(args: &[Datum], i: usize) -> Result<&str> {
    args.get(i).and_then(Datum::as_str).ok_or_else(|| PgError::internal("xml function argument is not text"))
}

fn well_formed(args: &[Datum], document: bool) -> Result<Datum> {
    Ok(Datum::Bool(parse_value(text(args, 0)?, document, false).is_ok()))
}

pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let function: ScalarFn = match proc.prosrc {
        // text::xml: XMLPARSE under `xmloption`, keeping whitespace.
        "texttoxml" => |args, ctx| {
            let value = text(args, 0)?;
            let parsed = super::parse_value(value, ctx.io.xml_option_document, false)?;
            if let Some(message) = parsed.doc.version_warning {
                ctx.session.notice(super::warning(message));
            }
            Ok(Datum::Text(value.to_string()))
        },
        "xmlcomment" => |args, _| comment(text(args, 0)?).map(Datum::Text),
        "xmltext" => |args, _| Ok(Datum::Text(encode_special_chars(text(args, 0)?))),
        "xmlconcat2" => |args, _| match args {
            [Datum::Null, other] | [other, Datum::Null] => Ok(other.clone()),
            _ => concat([text(args, 0)?, text(args, 1)?]).map(Datum::Text),
        },
        "xml_is_well_formed" => |args, ctx| well_formed(args, ctx.io.xml_option_document),
        "xml_is_well_formed_document" => |args, _| well_formed(args, true),
        "xml_is_well_formed_content" => |args, _| well_formed(args, false),
        "xpath" => xpath_values,
        "xmlexists" | "xpath_exists" => exists,
        // The two-argument forms are SQL-language wrappers that pass no namespaces.
        _ if proc.oid == 2932 => |args, ctx| xpath_values(args, ctx).map_err(|e| in_wrapper(e, "xpath")),
        _ if proc.oid == 3050 => |args, ctx| exists(args, ctx).map_err(|e| in_wrapper(e, "xpath_exists")),
        _ => return None,
    };
    Some(FuncImpl::Scalar(function))
}

fn in_wrapper(e: PgError, name: &str) -> PgError {
    e.with_context_line(format!("SQL function \"{name}\" statement 1"))
}

fn xpath_values(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    evaluate(args, |doc, value| {
        for message in &doc.namespace_warnings {
            let mut warning = super::warning(message.clone());
            // The two-argument form is an SQL function around the three-argument one.
            if args.len() < 3 {
                warning = in_wrapper(warning, "xpath");
            }
            ctx.session.notice(warning);
        }
        Ok(Datum::Array(Box::new(Array::from_vec(oids::XML, results(doc, value)))))
    })
}

fn exists(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    evaluate(args, |_, value| {
        Ok(Datum::Bool(match value {
            Value::Nodes(nodes) => !nodes.is_empty(),
            _ => true,
        }))
    })
}

/// The `[prefix, URI]` elements of the namespace array, `ARRAY[ARRAY[p, u], ..]`.
fn namespace_array(value: Option<&Datum>) -> Result<&[Datum]> {
    let Some(Datum::Array(array)) = value else { return Ok(&[]) };
    if array.items.is_empty() {
        return Ok(&[]);
    }
    if array.dims.len() != 2 || array.dims.get(1).is_none_or(|d| d.0 != 2) {
        return Err(PgError::new(SqlState(*b"22000"), "invalid array for XML namespace mapping").with_detail(
            "The array must be two-dimensional with length of the second axis equal to 2.",
        ));
    }
    Ok(&array.items)
}

/// Check the mappings in order, as PostgreSQL does when it registers them, used or not.
fn register_namespaces(items: &[Datum]) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for pair in items.chunks(2) {
        match pair {
            [p, u] => match (p.as_str(), u.as_str()) {
                // libxml2 refuses to register an empty prefix.
                (Some(""), Some(u)) => {
                    return Err(PgError::internal(format!(
                        "could not register XML namespace with name \"\" and URI \"{u}\""
                    )));
                }
                (Some(p), Some(u)) => out.push((p.to_string(), u.to_string())),
                _ => {
                    return Err(PgError::new(SqlState(*b"22004"), "neither namespace name nor URI may be null"));
                }
            },
            _ => return Err(PgError::internal("odd namespace array")),
        }
    }
    Ok(out)
}

fn xpath_error(e: xpath::Error) -> PgError {
    let (message, detail) = match e {
        xpath::Error::Syntax(d) => ("invalid XPath expression", d),
        xpath::Error::Eval(d) => ("could not create XPath object", d),
    };
    PgError::new(SqlState(*b"10608"), message).with_detail(detail)
}

/// Run `args = (path, document[, namespaces])` and pass the XPath value to `finish`.
fn evaluate(
    args: &[Datum],
    finish: impl FnOnce(&Doc, Value) -> Result<Datum>,
) -> Result<Datum> {
    let expression = text(args, 0)?;
    let mappings = namespace_array(args.get(2))?;
    if expression.is_empty() {
        return Err(PgError::new(SqlState(*b"10608"), "empty XPath expression"));
    }
    let data = text(args, 1)?;
    let doc = parse_document(data)?;
    let namespaces = register_namespaces(mappings)?;
    let path = xpath::compile(expression).map_err(xpath_error)?;
    let evaluator = Evaluator { doc: &doc, namespaces: &namespaces };
    let value = evaluator.evaluate(&path, NodeRef::node(0)).map_err(xpath_error)?;
    finish(&doc, value)
}

/// The document `xpath()` and `XMLTABLE` query. Namespace errors, which `xml_in` accepts, are fatal.
fn parse_document(data: &str) -> Result<Doc> {
    let options = Options { document: true, drop_blanks: false, strict_namespaces: true };
    parse_value(data, true, false)
        .and_then(|_| {
            parser::parse(data, options).map_err(|detail| PgError::internal("namespace error").with_detail(detail))
        })
        .map_err(|e| {
            let mut out = PgError::new(SqlState(*b"2200M"), "could not parse XML document");
            out.detail = e.into_inner().detail;
            out
        })
}

/// An XMLTABLE XPath result, retaining booleans until the SQL destination type is known.
#[derive(Debug, PartialEq)]
pub enum TableValue {
    Text(String),
    Boolean(bool),
}

/// The values `XMLTABLE` takes from `document`: one row per node `row_path` selects, one value per
/// column. A column is `(path, is_xml)`; `None` (the ordinality column) yields no value.
pub fn table(
    document: &str,
    namespaces: &[(String, String)],
    row_path: &str,
    columns: &[Option<(String, bool)>],
) -> Result<Vec<Vec<Option<TableValue>>>> {
    let doc = parse_document(document)?;
    let compile = |path: &str| xpath::compile(path).map_err(xpath_error);
    let row_path = compile(row_path)?;
    let paths = columns
        .iter()
        .map(|c| c.as_ref().map(|(path, is_xml)| Ok((compile(path)?, *is_xml))).transpose())
        .collect::<Result<Vec<_>>>()?;
    let evaluator = Evaluator { doc: &doc, namespaces };
    let Value::Nodes(rows) = evaluator.evaluate(&row_path, NodeRef::node(0)).map_err(xpath_error)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(rows.len());
    for node in rows {
        let mut values = Vec::with_capacity(paths.len());
        for column in &paths {
            let Some((path, is_xml)) = column else {
                values.push(None);
                continue;
            };
            let value = evaluator.evaluate(path, node).map_err(xpath_error)?;
            values.push(match value {
                Value::Nodes(nodes) if nodes.is_empty() => None,
                Value::Nodes(nodes) if *is_xml => Some(TableValue::Text(nodes.into_iter().map(|n| node_value(&doc, n)).collect())),
                Value::Nodes(nodes) if nodes.len() > 1 => {
                    let message = "more than one value returned by column XPath expression";
                    return Err(PgError::new(SqlState(*b"21000"), message));
                }
                Value::Str(s) if *is_xml => Some(TableValue::Text(escape_text(&s))),
                Value::Bool(value) => Some(TableValue::Boolean(value)),
                value => Some(TableValue::Text(evaluator.to_string(&value))),
            });
        }
        out.push(values);
    }
    Ok(out)
}

/// PG `xml_xpathobjtoxmlarray`: nodes are copied out as markup, other values become escaped text.
fn results(doc: &Doc, value: Value) -> Vec<Datum> {
    match value {
        Value::Nodes(nodes) => nodes.into_iter().map(|n| Datum::Text(node_value(doc, n))).collect(),
        Value::Bool(b) => vec![Datum::Text(b.to_string())],
        Value::Num(n) => vec![Datum::Text(xpath::format_number(n))],
        Value::Str(s) => vec![Datum::Text(escape_text(&s))],
    }
}

fn node_value(doc: &Doc, n: NodeRef) -> String {
    if n.ns > 0 || matches!(doc.nodes[n.id].kind, Kind::Attribute | Kind::Text) {
        return escape_text(&xpath::string_value(doc, n));
    }
    let style = serialize::Style { format: false, ascii_text: false, ascii_attr: false };
    let mut out = String::new();
    serialize::node(&mut out, doc, n.id, style, &serialize::inherited_namespaces(doc, n.id));
    out
}

/// `xmlagg`: `xmlconcat` over the non-null inputs.
#[derive(Default)]
pub(crate) struct XmlAgg {
    values: Vec<String>,
}

impl AggState for XmlAgg {
    fn transition(&mut self, args: &[Datum], _: &FuncCtx) -> Result<()> {
        if let Some(value) = args.first().and_then(Datum::as_str) {
            self.values.push(value.to_string());
        }
        Ok(())
    }

    fn finalize(&self, _: &FuncCtx) -> Result<Datum> {
        if self.values.is_empty() {
            return Ok(Datum::Null);
        }
        concat(self.values.iter().map(String::as_str)).map(Datum::Text)
    }
}
/// `xmltext` encodes as libxml2's `xmlEncodeSpecialChars` does, which unlike element content also
/// escapes double quotes and writes a carriage return in decimal.
fn encode_special_chars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            c => out.push(c),
        }
    }
    out
}
