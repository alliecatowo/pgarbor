//! Binding of the SQL/XML constructs rewritten by `parser_xml` (PG `transformXmlExpr`,
//! `transformXmlSerialize`).
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::datum::TypeId;
use pgarbor_types::oids;
use pgarbor_types::xml::{map_name, unmap_name, Standalone};
use sqlparser::ast::{Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectNamePart, Value};

use super::coerce;
use crate::diag;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::{bare_value_function, bind_arg};
use crate::ir::{BoundExpr, ExprKind, RangeColumn, XmlColumn, XmlExpr, XmlOp};
use crate::parser_xml::decode_spec;
use crate::table_layout::SyntaxMarker;

fn broken() -> PgError {
    PgError::internal("malformed XML construct")
}

/// The spec fields and argument expressions of a marker call; `None` for any other function.
fn call<'a>(b: &Binder, f: &'a Function) -> Option<(Vec<&'a str>, Vec<&'a Expr>)> {
    let [ObjectNamePart::Identifier(id)] = f.name.0.as_slice() else { return None };
    if b.syntax_marker(id.span) != Some(&SyntaxMarker::Xml) {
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
    Some((decode_spec(spec)?, args))
}

/// Whether the marker call with these arguments is `XMLTABLE`.
pub(super) fn is_table(args: &[FunctionArg]) -> bool {
    let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(spec)))) = args.first() else { return false };
    matches!(&spec.value, Value::SingleQuotedString(s) if decode_spec(s).is_some_and(|f| f.first() == Some(&"xmltable")))
}

/// PG `FigureColname`: the construct's name.
pub(super) fn column_name(b: &Binder, f: &Function) -> Option<String> {
    call(b, f).and_then(|(spec, _)| spec.first().map(|s| s.to_string()))
}

/// Bind `e` as a value of type `target` for the construct `what`.
fn typed(b: &mut Binder, e: &Expr, target: u32, what: &str, ec: ExprCtx) -> Result<BoundExpr> {
    let arg = bind_arg(b, e, ec)?;
    if arg.ty() == TypeId::of(target) {
        return Ok(arg.expr);
    }
    coerce::coerce_to_specific(b, &arg, TypeId::of(target), what)
}

/// A value XML is made of, with its cursor position. PostgreSQL coerces none of these, so an unknown
/// literal stays unknown, which is why a stored view writes it without a type.
fn content(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<(BoundExpr, Option<u32>)> {
    let arg = bind_arg(b, e, ec)?;
    Ok((arg.expr, arg.pos))
}

/// The XML name of a labelled value: the label, else the name of the column it references.
fn value_name(label: &str, e: &Expr, what: &str) -> Result<String> {
    if !label.is_empty() {
        return Ok(map_name(label, false, false));
    }
    // PostgreSQL's raw grammar drops parentheses, so `(v)` is still a column reference.
    let mut e = e;
    while let Expr::Nested(inner) = e {
        e = inner;
    }
    let column = match e {
        Expr::Identifier(id) => Some(id).filter(|id| bare_value_function(id).is_none()),
        Expr::CompoundIdentifier(ids) => ids.last(),
        _ => None,
    };
    let Some(id) = column else {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("unnamed XML {what} value must be a column reference")));
    };
    let name = if id.quote_style.is_some() { id.value.clone() } else { id.value.to_ascii_lowercase() };
    Ok(map_name(&name, true, false))
}

/// The names stored text means by the labels `names` (`StoredExpr::xml_names`).
fn stored_names(b: &Binder, names: Vec<String>) -> Vec<String> {
    let same = |stored: &[String]| stored.iter().map(|n| unmap_name(n)).eq(names.iter().map(|n| unmap_name(n)));
    b.env.stored_xml_names().into_iter().find(|s| same(s)).unwrap_or(names)
}

/// `XMLTABLE` in FROM: the table expression and its columns.
pub(super) fn bind_table(b: &mut Binder, f: &Function) -> Result<(BoundExpr, Vec<RangeColumn>)> {
    let (spec, args) = call(b, f).ok_or_else(broken)?;
    if spec.first() != Some(&"xmltable") {
        return Err(broken());
    }
    let ec = ExprCtx::function_in_from();
    let mut fields = spec.into_iter().skip(1);
    let mut args = args.into_iter();
    let mut field = move || fields.next().ok_or_else(broken);
    let count: usize = field()?.parse().map_err(|_| broken())?;
    let mut namespaces = Vec::new();
    let mut bound = Vec::new();
    for _ in 0..count {
        let name = field()?;
        if name.is_empty() {
            // PG has no default namespace in XPath 1.0 either.
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "DEFAULT namespace is not supported"));
        }
        namespaces.push(name.to_string());
        bound.push(typed(b, args.next().ok_or_else(broken)?, oids::TEXT, "XMLTABLE", ec)?);
    }
    bound.push(typed(b, args.next().ok_or_else(broken)?, oids::TEXT, "XMLTABLE", ec)?);
    bound.push(typed(b, args.next().ok_or_else(broken)?, oids::XML, "XMLTABLE", ec)?);
    let mut columns: Vec<XmlColumn> = Vec::new();
    while let Ok(name) = field() {
        let letters = field()?;
        if columns.iter().any(|c| c.name == name) {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("column name \"{name}\" is not unique")));
        }
        let ordinality = letters.starts_with('o');
        let ty = if ordinality {
            if columns.iter().any(|c| c.ordinality) {
                let message = "only one FOR ORDINALITY column is allowed";
                let position = letters.get(1..).and_then(|p| p.parse().ok());
                return Err(diag::with_position(PgError::new(SqlState::SYNTAX_ERROR, message), position));
            }
            TypeId::of(oids::INT4)
        } else {
            bind_arg(b, args.next().ok_or_else(broken)?, ec)?.expr.ty
        };
        let has_path = letters.contains('p');
        let has_default = letters.contains('d');
        if has_path {
            bound.push(typed(b, args.next().ok_or_else(broken)?, oids::TEXT, "XMLTABLE", ec)?);
        }
        if has_default {
            let value = bind_arg(b, args.next().ok_or_else(broken)?, ec)?;
            // PG `coerce_to_specific_type_typmod`: a value already of the column's type keeps its own
            // typmod; only one of another type is coerced, to the column's typmod too.
            bound.push(if value.ty().oid == ty.oid { value.expr } else { coerce::coerce_to_specific(b, &value, ty, "XMLTABLE")? });
        }
        let not_null = letters.contains('n');
        columns.push(XmlColumn { name: name.to_string(), ty, ordinality, not_null, has_path, has_default });
    }
    let range = columns.iter().map(|c| RangeColumn { name: c.name.clone(), ty: c.ty, dropped: false, mark: Default::default() }).collect();
    let node = XmlExpr { op: XmlOp::Table { namespaces, columns }, args: bound };
    Ok((BoundExpr::new(ExprKind::Xml(Box::new(node)), TypeId::RECORD), range))
}

pub(super) fn bind_call(b: &mut Binder, f: &Function, ec: ExprCtx) -> Result<BoundExpr> {
    let (spec, args) = call(b, f).ok_or_else(broken)?;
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
            if count > args.len() || count > spec.len().saturating_sub(3) {
                return Err(broken());
            }
            let mut attributes: Vec<String> = Vec::with_capacity(count);
            for (i, a) in args.iter().enumerate() {
                let (value, pos) = content(b, a, ec)?;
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
            let attributes = stored_names(b, attributes);
            XmlOp::Element { name: map_name(field(1)?, false, false), attributes }
        }
        "xmlforest" => {
            let mut names = Vec::with_capacity(args.len());
            for (i, a) in args.iter().enumerate() {
                let (value, pos) = content(b, a, ec)?;
                names.push(value_name(field(1 + i)?, a, "element").map_err(|e| diag::with_position(e, pos))?);
                bound.push(value);
            }
            XmlOp::Forest { names: stored_names(b, names) }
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
        "xmltable" => return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "XMLTABLE is only supported in FROM")),
        _ => return Err(broken()),
    };
    Ok(BoundExpr::new(ExprKind::Xml(Box::new(XmlExpr { op, args: bound })), ty))
}

/// `x IS [NOT] DOCUMENT`, which the parser writes as `x IS NULL IN (marker)`.
pub(super) fn bind_is_document(b: &mut Binder, tested: &Expr, list: &[Expr], ec: ExprCtx) -> Result<Option<BoundExpr>> {
    let (Expr::IsNull(left), [Expr::Identifier(id)]) = (tested, list) else { return Ok(None) };
    let Some(&SyntaxMarker::IsDocument { negated }) = b.syntax_marker(id.span) else { return Ok(None) };
    let value = typed(b, left, oids::XML, "IS DOCUMENT", ec)?;
    let node = XmlExpr { op: XmlOp::IsDocument { negated }, args: vec![value] };
    Ok(Some(BoundExpr::new(ExprKind::Xml(Box::new(node)), TypeId::BOOL)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::context::{BindContext, BindSession};
    use crate::source::SourceMap;
    use sqlparser::ast::{Ident, ObjectName};

    #[test]
    fn oversized_element_attribute_count_is_refused_before_allocation() -> Result<()> {
        let (_, env) = pgarbor_catalog::testing::bootstrapped()?;
        let ctx = BindContext {
            env: &env, session: BindSession { database: "postgres".into() }, io_config: Default::default(),
            statement_timestamp: 0, declared_params: Vec::new(), transform_null_equals: false,
        };
        let source = SourceMap::new("");
        let mut binder = Binder::new(&ctx, &source);
        let spec = crate::parser_xml::encode_spec(&["xmlelement", "r", &usize::MAX.to_string()]);
        let expr = crate::parse_expr_text(&format!("marker('{spec}')"))?;
        let Expr::Function(mut f) = expr else { panic!("function expression") };
        let span = sqlparser::tokenizer::Span::new(
            sqlparser::tokenizer::Location::new(1, 1),
            sqlparser::tokenizer::Location::new(1, 7),
        );
        f.name = ObjectName(vec![ObjectNamePart::Identifier(Ident {
            value: crate::table_layout::XML_PLACEHOLDER.to_string(),
            quote_style: Some('"'),
            span,
        })]);
        binder.table_layout = Some(crate::table_layout::TableLayout {
            syntax_markers: vec![crate::table_layout::SyntaxMarkerEntry { span, marker: SyntaxMarker::Xml }],
            ..Default::default()
        });
        let error = bind_call(&mut binder, &f, ExprCtx::check()).expect_err("oversized marker");
        assert_eq!(error.message, "malformed XML construct");
        Ok(())
    }
}
