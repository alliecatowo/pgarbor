//! Binding of the SQL/XML constructs rewritten by `parser_xml` (PG `transformXmlExpr`,
//! `transformXmlSerialize`).
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::datum::TypeId;
use pgarbor_types::oids;
use pgarbor_types::xml::{map_name, Standalone};
use sqlparser::ast::{Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectNamePart, Value};

use super::coerce;
use crate::diag;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::bind_arg;
use crate::ir::{BoundExpr, ExprKind, XmlExpr, XmlOp};
use crate::parser_xml::{IS_DOCUMENT_MARKER, SPEC_SEPARATOR, XML_MARKER};

fn broken() -> PgError {
    PgError::internal("malformed XML construct")
}

/// The spec fields and argument expressions of a marker call; `None` for any other function.
fn call(f: &Function) -> Option<(Vec<&str>, Vec<&Expr>)> {
    let [ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else { return None };
    if id.value != XML_MARKER {
        return None;
    }
    let FunctionArguments::List(list) = &f.args else { return None };
    let mut args = Vec::with_capacity(list.args.len());
    for a in &list.args {
        let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = a else { return None };
        args.push(e);
    }
    if args.is_empty() {
        return None;
    }
    let Expr::Value(spec) = args.remove(0) else { return None };
    let Value::SingleQuotedString(spec) = &spec.value else { return None };
    Some((spec.split(SPEC_SEPARATOR).collect(), args))
}

/// PG `FigureColname`: the construct's name.
pub(super) fn column_name(f: &Function) -> Option<String> {
    call(f).and_then(|(spec, _)| spec.first().map(|s| s.to_string()))
}

/// Bind `e` as a value of type `target` for the construct `what`.
fn typed(b: &mut Binder, e: &Expr, target: u32, what: &str, ec: ExprCtx) -> Result<BoundExpr> {
    let arg = bind_arg(b, e, ec)?;
    coerce::coerce_to_specific(b, &arg, TypeId::of(target), what)
}

/// An argument of any type, with its cursor position.
fn any(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<(BoundExpr, Option<u32>)> {
    let arg = bind_arg(b, e, ec)?;
    Ok((coerce::resolve_unknown_output(b, &arg)?, arg.pos))
}

/// The XML name of a labelled value: the label, else the name of the column it references.
fn value_name(label: &str, e: &Expr, what: &str) -> Result<String> {
    if !label.is_empty() {
        return Ok(map_name(label, false, false));
    }
    let column = match e {
        Expr::Identifier(id) => Some(id),
        Expr::CompoundIdentifier(ids) => ids.last(),
        _ => None,
    };
    let Some(id) = column else {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("unnamed XML {what} value must be a column reference")));
    };
    let name = if id.quote_style.is_some() { id.value.clone() } else { id.value.to_ascii_lowercase() };
    Ok(map_name(&name, true, false))
}

pub(super) fn bind_call(b: &mut Binder, f: &Function, ec: ExprCtx) -> Result<BoundExpr> {
    let (spec, args) = call(f).ok_or_else(broken)?;
    let field = |i: usize| spec.get(i).copied().ok_or_else(broken);
    let mut bound = Vec::with_capacity(args.len());
    let mut ty = TypeId::of(oids::XML);
    let op = match field(0)? {
        "xmlconcat" => {
            for a in &args {
                bound.push(typed(b, a, oids::XML, "XMLCONCAT", ec)?);
            }
            XmlOp::Concat
        }
        "xmlelement" => {
            let count: usize = field(2)?.parse().map_err(|_| broken())?;
            let mut attributes: Vec<String> = Vec::with_capacity(count);
            for (i, a) in args.iter().enumerate() {
                let (value, pos) = any(b, a, ec)?;
                if i < count {
                    let name = value_name(field(3 + i)?, a, "attribute").map_err(|e| diag::with_position(e, pos))?;
                    if attributes.contains(&name) {
                        let message = format!("XML attribute name \"{name}\" appears more than once");
                        return Err(diag::with_position(PgError::new(SqlState::SYNTAX_ERROR, message), pos));
                    }
                    attributes.push(name);
                }
                bound.push(value);
            }
            XmlOp::Element { name: map_name(field(1)?, false, false), attributes }
        }
        "xmlforest" => {
            let mut names = Vec::with_capacity(args.len());
            for (i, a) in args.iter().enumerate() {
                let (value, pos) = any(b, a, ec)?;
                names.push(value_name(field(1 + i)?, a, "element").map_err(|e| diag::with_position(e, pos))?);
                bound.push(value);
            }
            XmlOp::Forest { names }
        }
        "xmlpi" => {
            for a in &args {
                bound.push(typed(b, a, oids::TEXT, "XMLPI", ec)?);
            }
            XmlOp::Pi { target: field(1)?.to_string() }
        }
        "xmlroot" => {
            for (i, a) in args.iter().enumerate() {
                let target = if i == 0 { oids::XML } else { oids::TEXT };
                bound.push(typed(b, a, target, "XMLROOT", ec)?);
            }
            let standalone = match field(1)? {
                "yes" => Standalone::Yes,
                "no" => Standalone::No,
                "novalue" => Standalone::NoValue,
                _ => Standalone::Omitted,
            };
            XmlOp::Root { standalone }
        }
        "xmlparse" => {
            let [a] = args.as_slice() else { return Err(broken()) };
            bound.push(typed(b, a, oids::TEXT, "XMLPARSE", ec)?);
            XmlOp::Parse { document: field(1)? == "document", preserve_whitespace: field(2)? == "1" }
        }
        "xmlserialize" => {
            let [a, target] = args.as_slice() else { return Err(broken()) };
            bound.push(typed(b, a, oids::XML, "XMLSERIALIZE", ec)?);
            let target = bind_arg(b, target, ec)?;
            ty = target.expr.ty;
            let text = BoundExpr::new(ExprKind::CaseTestValue, TypeId::TEXT);
            let castable = BoundArg::new(text, None);
            if coerce::try_coerce(b, &castable, ty, pgarbor_types::cast::CastContext::Implicit, crate::ir::CoercionForm::Implicit)?.is_none() {
                let message = format!("cannot cast XMLSERIALIZE result to {}", b.type_name(ty));
                return Err(PgError::new(SqlState::CANNOT_COERCE, message));
            }
            XmlOp::Serialize { document: field(1)? == "document", indent: field(2)? == "1" }
        }
        _ => return Err(broken()),
    };
    Ok(BoundExpr::new(ExprKind::Xml(Box::new(XmlExpr { op, args: bound })), ty))
}

/// `left IS [NOT] DOCUMENT`, which the parser writes as `IS DISTINCT FROM` a marker.
pub(super) fn bind_is_document(b: &mut Binder, left: &Expr, right: &Expr, ec: ExprCtx) -> Result<Option<BoundExpr>> {
    let Expr::Identifier(id) = right else { return Ok(None) };
    let Some(rest) = id.value.strip_prefix(IS_DOCUMENT_MARKER) else { return Ok(None) };
    let negated = rest.trim() == "1";
    let value = typed(b, left, oids::XML, "IS DOCUMENT", ec)?;
    let node = XmlExpr { op: XmlOp::IsDocument { negated }, args: vec![value] };
    Ok(Some(BoundExpr::new(ExprKind::Xml(Box::new(node)), TypeId::BOOL)))
}
