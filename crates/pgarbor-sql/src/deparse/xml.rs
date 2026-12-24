//! Deparse of the SQL/XML constructs (PG `get_rule_expr`, `T_XmlExpr`).
use pgarbor_common::{PgError, Result};
use pgarbor_types::datum::TypeId;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::xml::{unmap_name, Standalone};

use super::expr::{expr, expr_showing_cast, type_display_name};
use super::DeparseCtx;
use crate::ir::{BoundExpr, XmlColumn, XmlExpr, XmlOp};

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

/// `XMLTABLE` (PG `get_xmltable`), up to the closing parenthesis. `args` are laid out as
/// [`XmlOp::Table`] describes.
fn table(ctx: &DeparseCtx, namespaces: &[String], columns: &[XmlColumn], args: &[BoundExpr], out: &mut String) -> Result<()> {
    let mut args = args.iter();
    let mut next = |out: &mut String| {
        let arg = args.next().ok_or_else(|| PgError::internal("XMLTABLE argument missing"))?;
        expr_showing_cast(ctx, arg, out)
    };
    out.push_str("XMLTABLE(");
    for (i, name) in namespaces.iter().enumerate() {
        out.push_str(if i == 0 { "XMLNAMESPACES (" } else { ", " });
        next(out)?;
        out.push_str(" AS ");
        out.push_str(&quote_identifier(name)?);
    }
    if !namespaces.is_empty() {
        out.push_str("), ");
    }
    out.push('(');
    next(out)?;
    out.push_str(") PASSING (");
    next(out)?;
    out.push_str(") COLUMNS ");
    for (i, column) in columns.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&quote_identifier(&column.name)?);
        if column.ordinality {
            out.push_str(" FOR ORDINALITY");
            continue;
        }
        out.push(' ');
        out.push_str(&type_display_name(ctx, column.ty)?);
        // The path precedes the default in `args`, but PG prints it after.
        let mut path = String::new();
        if column.has_path {
            next(&mut path)?;
        }
        if column.has_default {
            out.push_str(" DEFAULT (");
            next(out)?;
            out.push(')');
        }
        if column.has_path {
            out.push_str(" PATH (");
            out.push_str(&path);
            out.push(')');
        }
        if column.not_null {
            out.push_str(" NOT NULL");
        }
    }
    Ok(())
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
            // PostgreSQL serializes to text and then coerces to the target type; ruleutils shows
            // that coercion as a cast around the call, and no cast when the target is text.
            let cast = ty != TypeId::TEXT;
            if cast {
                out.push('(');
            }
            out.push_str("XMLSERIALIZE(");
            out.push_str(mode(*document));
            list(ctx, &x.args, &[], out)?;
            out.push_str(" AS ");
            out.push_str(&super::expr::type_display_name(ctx, ty)?);
            out.push_str(if *indent { " INDENT" } else { " NO INDENT" });
            if cast {
                out.push_str("))::");
                out.push_str(&super::expr::type_display_name(ctx, ty)?);
                return Ok(());
            }
        }
        XmlOp::IsDocument { negated } => {
            // PG has no XML expression for the negation, only a NOT around the test, and only
            // `PRETTY_PAREN` puts its argument in parentheses.
            let (pretty, negated) = (ctx.opts.pretty_paren, *negated);
            if negated {
                out.push_str(if pretty { "NOT " } else { "(NOT " });
            }
            out.push_str(if pretty { "(" } else { "" });
            list(ctx, &x.args, &[], out)?;
            out.push_str(if pretty { ")" } else { "" });
            out.push_str(" IS DOCUMENT");
            if negated && !pretty {
                out.push(')');
            }
            return Ok(());
        }
        XmlOp::Table { namespaces, columns } => table(ctx, namespaces, columns, &x.args, out)?,
    }
    out.push(')');
    Ok(())
}
