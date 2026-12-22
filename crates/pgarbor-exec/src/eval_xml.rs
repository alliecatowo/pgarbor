//! Evaluation of the SQL/XML constructs (PG `ExecEvalXmlExpr`).
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{XmlExpr, XmlOp};
use pgarbor_types::datum::{Datum, TypeId};
use pgarbor_types::{oids, xml};

use crate::eval::eval;
use crate::Executor;

fn text(d: &Datum) -> Result<&str> {
    d.as_str().ok_or_else(|| PgError::internal("XML argument is not text"))
}

/// The rows of an `XMLTABLE` (PG `nodeTableFuncscan.c`).
pub(crate) fn table_rows(ex: &mut Executor, e: &XmlExpr, row: &[Datum]) -> Result<Vec<Vec<Datum>>> {
    let XmlOp::Table { namespaces, columns } = &e.op else {
        return Err(PgError::internal("not an XMLTABLE"));
    };
    let null_filter = |message: &str| PgError::new(SqlState(*b"22004"), message.to_string());
    // The document is evaluated first. A NULL document has no rows, so no XPath or namespace
    // expression should be evaluated for it.
    let document = eval(ex, e.args.get(namespaces.len() + 1).ok_or_else(|| PgError::internal("XMLTABLE document missing"))?, row)?;
    if document.is_null() {
        return Ok(Vec::new());
    }
    let mut args = e.args.iter();
    let mut next = || args.next().ok_or_else(|| PgError::internal("XMLTABLE argument missing"));
    let mut uris = Vec::with_capacity(namespaces.len());
    for name in namespaces {
        let uri = eval(ex, next()?, row)?;
        if uri.is_null() {
            return Err(null_filter("namespace URI must not be null"));
        }
        uris.push((name.clone(), text(&uri)?.to_string()));
    }
    let row_path = eval(ex, next()?, row)?;
    next()?;
    if row_path.is_null() {
        return Err(null_filter("row filter expression must not be null"));
    }
    let mut paths = Vec::with_capacity(columns.len());
    let mut defaults = Vec::with_capacity(columns.len());
    for column in columns {
        let path = if column.ordinality {
            None
        } else if column.has_path {
            let path = eval(ex, next()?, row)?;
            if path.is_null() {
                return Err(null_filter("column filter expression must not be null"));
            }
            Some((text(&path)?.to_string(), column.ty.oid == oids::XML))
        } else {
            Some((column.name.clone(), column.ty.oid == oids::XML))
        };
        paths.push(path);
        defaults.push(if column.has_default { Some(next()?) } else { None });
    }
    let found = xml::table(text(&document)?, &uris, text(&row_path)?, &paths)?;
    let mut rows = Vec::with_capacity(found.len());
    for (number, values) in (1..).zip(found) {
        let mut out = Vec::with_capacity(columns.len());
        for ((column, value), default) in columns.iter().zip(values).zip(&defaults) {
            let mut datum = match value {
                _ if column.ordinality => Datum::Int4(number),
                Some(xml::TableValue::Text(value)) => pgarbor_types::io::input(&ex.cx.se.io_ctx(), column.ty, &value)?,
                Some(xml::TableValue::Boolean(value)) => {
                    let numeric = pgarbor_types::registry::type_category(&ex.cx.se.env, column.ty.oid) == b'N';
                    let text = match (numeric, value) {
                        (true, true) => "1", (true, false) => "0",
                        (false, true) => "true", (false, false) => "false",
                    };
                    pgarbor_types::io::input(&ex.cx.se.io_ctx(), column.ty, text)?
                }
                None => Datum::Null,
            };
            // PG `domain_in` checks what it reads. A missing value is not read, so only a DEFAULT
            // (coerced by the binder) or NOT NULL applies to it.
            if !datum.is_null() {
                crate::eval_cast::check_domain_input(ex, column.ty, &datum)?;
            }
            if datum.is_null() {
                if let Some(default) = default {
                    datum = eval(ex, default, row)?;
                }
                if datum.is_null() && column.not_null {
                    let message = format!("null is not allowed in column \"{}\"", column.name);
                    return Err(PgError::new(SqlState(*b"22004"), message));
                }
            }
            out.push(datum);
        }
        rows.push(out);
    }
    Ok(rows)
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
                let parsed = xml::parse_value(text(&value)?, *document, !*preserve_whitespace)?;
                if let Some(message) = parsed.doc.version_warning {
                    ex.cx.se.notice(xml::warning(message));
                }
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
        XmlOp::Table { .. } => Err(PgError::internal("XMLTABLE outside a FROM item")),
        XmlOp::IsDocument { negated } => match args.first() {
            None | Some(Datum::Null) => Ok(Datum::Null),
            Some(value) => Ok(Datum::Bool(xml::is_document(text(value)?) != *negated)),
        },
    }
}
