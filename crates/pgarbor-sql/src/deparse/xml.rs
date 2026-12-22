//! Deparse of the SQL/XML constructs (PG `get_rule_expr`, `T_XmlExpr`).
use pgarbor_common::{PgError, Result};
use pgarbor_types::datum::TypeId;
use pgarbor_types::xml::{unmap_name, Standalone};

use super::expr::expr;
use super::DeparseCtx;
use crate::ir::{BoundExpr, XmlExpr, XmlOp};

fn list(ctx: &DeparseCtx, args: &[BoundExpr], labels: &[String], out: &mut String) -> Result<()> {
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        expr(ctx, a, out)?;
        if let Some(label) = labels.get(i) {
            out.push_str(" AS ");
            out.push_str(&pgarbor_types::text::format::quote_identifier(label)?);
        }
    }
    Ok(())
}

/// The SQL labels of XML names the binder mapped, so that rebinding does not escape them twice.
fn sql_names(names: &[String]) -> Vec<String> {
    names.iter().map(|name| unmap_name(name)).collect()
}

pub(super) fn construct(ctx: &DeparseCtx, x: &XmlExpr, ty: TypeId, out: &mut String) -> Result<()> {
    let mode = |document: bool| if document { "DOCUMENT " } else { "CONTENT " };
    match &x.op {
        XmlOp::Element { name, attributes } => {
            out.push_str("XMLELEMENT(NAME ");
            out.push_str(&pgarbor_types::text::format::quote_identifier(&unmap_name(name))?);
            let (values, content) = x.args.split_at(attributes.len().min(x.args.len()));
            if !values.is_empty() {
                out.push_str(", XMLATTRIBUTES(");
                list(ctx, values, &sql_names(attributes), out)?;
                out.push(')');
            }
            if !content.is_empty() {
                out.push_str(", ");
                list(ctx, content, &[], out)?;
            }
        }
        XmlOp::Forest { names } => {
            out.push_str("XMLFOREST(");
            list(ctx, &x.args, &sql_names(names), out)?;
        }
        XmlOp::Concat => {
            out.push_str("XMLCONCAT(");
            list(ctx, &x.args, &[], out)?;
        }
        XmlOp::Pi { target } => {
            out.push_str("XMLPI(NAME ");
            out.push_str(&pgarbor_types::text::format::quote_identifier(target)?);
            if !x.args.is_empty() {
                out.push_str(", ");
                list(ctx, &x.args, &[], out)?;
            }
        }
        XmlOp::Root { standalone } => {
            out.push_str("XMLROOT(");
            list(ctx, x.args.get(..1).unwrap_or_default(), &[], out)?;
            out.push_str(", VERSION ");
            match x.args.get(1) {
                Some(version) => expr(ctx, version, out)?,
                None => out.push_str("NO VALUE"),
            }
            out.push_str(match standalone {
                Standalone::Yes => ", STANDALONE YES",
                Standalone::No => ", STANDALONE NO",
                Standalone::NoValue => ", STANDALONE NO VALUE",
                Standalone::Omitted => "",
            });
        }
        XmlOp::Parse { document, preserve_whitespace } => {
            out.push_str("XMLPARSE(");
            out.push_str(mode(*document));
            list(ctx, &x.args, &[], out)?;
            out.push_str(if *preserve_whitespace { " PRESERVE WHITESPACE" } else { " STRIP WHITESPACE" });
        }
        XmlOp::Serialize { document, indent } => {
            out.push_str("XMLSERIALIZE(");
            out.push_str(mode(*document));
            list(ctx, &x.args, &[], out)?;
            out.push_str(" AS ");
            out.push_str(&super::expr::type_display_name(ctx, ty)?);
            out.push_str(if *indent { " INDENT" } else { " NO INDENT" });
        }
        XmlOp::IsDocument { negated } => {
            out.push('(');
            list(ctx, &x.args, &[], out)?;
            out.push_str(if *negated { " IS NOT DOCUMENT" } else { " IS DOCUMENT" });
        }
        XmlOp::Table { .. } => return Err(PgError::unimplemented("TYP-42", "deparse of XMLTABLE")),
    }
    out.push(')');
    Ok(())
}
