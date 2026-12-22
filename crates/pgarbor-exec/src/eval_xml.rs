//! Evaluation of the SQL/XML constructs (PG `ExecEvalXmlExpr`).
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{XmlExpr, XmlOp};
use pgarbor_types::datum::{Datum, TypeId};
use pgarbor_types::xml;

use crate::eval::eval;
use crate::Executor;

fn text(d: &Datum) -> Result<&str> {
    d.as_str().ok_or_else(|| PgError::internal("XML argument is not text"))
}

pub(crate) fn eval_xml(ex: &mut Executor, e: &XmlExpr, ty: TypeId, row: &[Datum]) -> Result<Datum> {
    let mut args = Vec::with_capacity(e.args.len());
    for a in &e.args {
        args.push(eval(ex, a, row)?);
    }
    match &e.op {
        XmlOp::Element { name, attributes } => {
            let io = ex.cx.se.io_ctx();
            let mut out = format!("<{name}");
            for (i, attribute) in attributes.iter().enumerate() {
                let (Some(value), Some(arg)) = (args.get(i), e.args.get(i)) else { continue };
                if value.is_null() {
                    continue;
                }
                let value = xml::sql_value(&io, arg.ty, value, false)?;
                out.push(' ');
                out.push_str(attribute);
                out.push_str("=\"");
                xml::serialize::escape_attr(&mut out, &value, false);
                out.push('"');
            }
            let mut content: Option<String> = None;
            for (value, arg) in args.iter().zip(&e.args).skip(attributes.len()) {
                if !value.is_null() {
                    content.get_or_insert_with(String::new).push_str(&xml::sql_value(&io, arg.ty, value, true)?);
                }
            }
            match content {
                Some(content) => out.push_str(&format!(">{content}</{name}>")),
                None => out.push_str("/>"),
            }
            Ok(Datum::Text(out))
        }
        XmlOp::Forest { names } => {
            let io = ex.cx.se.io_ctx();
            let mut out: Option<String> = None;
            for ((value, arg), name) in args.iter().zip(&e.args).zip(names) {
                if !value.is_null() {
                    let value = xml::sql_value(&io, arg.ty, value, true)?;
                    out.get_or_insert_with(String::new).push_str(&format!("<{name}>{value}</{name}>"));
                }
            }
            Ok(out.map_or(Datum::Null, Datum::Text))
        }
        XmlOp::Concat => {
            let mut values = Vec::new();
            for value in args.iter().filter(|v| !v.is_null()) {
                values.push(text(value)?);
            }
            if values.is_empty() {
                return Ok(Datum::Null);
            }
            xml::concat(values).map(Datum::Text)
        }
        XmlOp::Pi { target } => {
            let content = match args.first() {
                None => None,
                Some(Datum::Null) => Some(None),
                Some(value) => Some(Some(text(value)?)),
            };
            Ok(xml::processing_instruction(target, content)?.map_or(Datum::Null, Datum::Text))
        }
        XmlOp::Root { standalone } => match args.first() {
            None | Some(Datum::Null) => Ok(Datum::Null),
            Some(value) => {
                let version = match args.get(1) {
                    None | Some(Datum::Null) => None,
                    Some(v) => Some(text(v)?),
                };
                Ok(Datum::Text(xml::root(text(value)?, version, *standalone)))
            }
        },
        XmlOp::Parse { document, preserve_whitespace } => match args.pop() {
            None | Some(Datum::Null) => Ok(Datum::Null),
            Some(value) => {
                xml::parse_value(text(&value)?, *document, !*preserve_whitespace)?;
                Ok(value)
            }
        },
        XmlOp::Serialize { document, indent } => {
            let value = match args.pop() {
                None | Some(Datum::Null) => return Ok(Datum::Null),
                Some(value) => value,
            };
            let value = text(&value)?;
            let result = if *indent {
                xml::indent(value, *document)?
            } else {
                if *document && !xml::is_document(value) {
                    return Err(PgError::new(SqlState(*b"2200L"), "not an XML document"));
                }
                value.to_string()
            };
            let io = ex.cx.se.io_ctx();
            // Implicit coercion to the target type: a too long value is an error, not truncated.
            pgarbor_types::io::input(&io, ty, &result)
        }
        XmlOp::IsDocument { negated } => match args.first() {
            None | Some(Datum::Null) => Ok(Datum::Null),
            Some(value) => Ok(Datum::Bool(xml::is_document(text(value)?) != *negated)),
        },
    }
}
