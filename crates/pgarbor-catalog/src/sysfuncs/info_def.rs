//! View, rule, serial sequence, function default, partitioning, and replica-identity helpers
//! extracted from `info`.
use super::{arg_oid, nsname, opt_text, pretty_arg, qi, qual, resolve_relation_text};
use crate::deparse;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::{ArgMode, FuncArg, RelKind, ReplicaIdentity};
use crate::printer::{PrintStyle, TextOwner};
use crate::snapshot::ClassRef;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::catalog_data;
use pgarbor_types::Datum;

use super::CatalogCallCtx;

/// `pg_get_expr(node_tree, relation [, pretty])`. A tree is first turned back into its object's SQL text.
/// An expression column holds text the scan already printed
/// for this session (`crate::printer`), so only the pretty form is printed again.
pub(super) fn pg_get_expr(env: &CatalogEnv, args: &[Datum]) -> Result<Datum> {
    let (Some(text), Some(rel)) = (args.first().and_then(Datum::as_str), arg_oid(args, 1)) else {
        return Ok(Datum::Null);
    };
    let snap = env.snapshot();
    if rel != 0 && snap.class_identity(rel).is_none() {
        return Ok(Datum::Null);
    }
    // A tree read from a catalog column stands for the SQL text of the object that holds it.
    let source = match text.starts_with('{') || text.starts_with("({") {
        true => crate::nodetree::source_of(env, rel, text, env.io_config())?,
        false => None,
    };
    let text = source.as_deref().unwrap_or(text);
    if rel != 0 {
        env.check_expr_relations(text)?;
    }
    // A partition bound holds constants only.
    if !pretty_arg(args, 2) || text.starts_with("FOR VALUES") || text == "DEFAULT" {
        return Ok(Datum::text(deparse::case_layout(text)));
    }
    let style = PrintStyle::new(true);
    if rel == 0 {
        // The CHECK of a domain is over `VALUE`, whose type only the domain knows.
        let checks = snap.data().constraints.values().filter(|c| c.is_domain_constraint());
        let same = checks.filter_map(|c| Some((c, c.check.as_ref()?))).find(|(c, e)| env.list_stored(c.text_owner(), e) == text);
        if let Some((c, check)) = same {
            return Ok(Datum::text(deparse::case_layout(&env.print_stored(c.text_owner(), check, style)?)));
        }
    }
    // `indexprs`, `partexprs`, `stxexprs` and `proargdefaults` hold a list.
    let items = split_top_level_commas(text);
    let printed = items.iter().map(|item| env.restyle_text(rel, item.trim(), style)).collect::<Result<Vec<_>>>()?;
    Ok(Datum::text(deparse::case_layout(&printed.join(", "))))
}

pub(super) fn viewdef_call(ctx: &CatalogCallCtx, args: &[Datum]) -> Result<Datum> {
    let env = ctx.env;
    let rel = match args.first() {
        Some(Datum::Text(name)) => resolve_relation_text(env, name)?.0,
        _ => match arg_oid(args, 0) {
            Some(oid) => oid,
            None => return Ok(Datum::Null),
        },
    };
    // (.., int) is the wrap-column form, which PG prints pretty; a negative column never wraps.
    let wrap = match args.get(1) {
        Some(Datum::Int4(column)) => Some(usize::try_from(*column).unwrap_or(usize::MAX)),
        Some(Datum::Bool(true)) => Some(0),
        _ => None,
    };
    let style = PrintStyle { pretty: wrap.is_some(), wrap_column: wrap.unwrap_or(0) };
    Ok(opt_text(viewdef_checked(env, rel, style)?))
}

/// PG returns NULL for unknown OIDs and for relations without a `_RETURN` rule.
fn viewdef_checked(env: &CatalogEnv, rel: Oid, style: PrintStyle) -> Result<Option<String>> {
    match env.snapshot().relation(rel) {
        Some(r) if matches!(r.kind, RelKind::View | RelKind::MatView) => deparse::viewdef(env, rel, style),
        _ => Ok(None),
    }
}

/// `pg_get_ruledef` for the `_RETURN` rule of a view (rule OID = view OID).
pub(super) fn ruledef(ctx: &CatalogCallCtx, rule: Oid, pretty: bool) -> Result<Option<String>> {
    let env = ctx.env;
    let snap = env.snapshot();
    if let Some(system) = crate::system_objects::SYSTEM_RULES.iter().find(|r| r.oid == rule) {
        return Ok(Some(system.definition(pretty)));
    }
    let Some(r) = snap.relation(rule) else {
        let user = snap.user_relations().into_iter().find_map(|r| r.rules.iter().find(|x| x.oid == rule).map(|x| (r, x)));
        return match user {
            Some((rel, x)) => crate::vrel::pg_policy::rule_definition(env, rel, x, pretty).map(Some),
            None => Ok(None),
        };
    };
    if !matches!(r.kind, RelKind::View | RelKind::MatView) {
        return Ok(None);
    }
    let Some(def) = deparse::viewdef(env, rule, PrintStyle::new(pretty))? else { return Ok(None) };
    let target = if pretty {
        env.qualified_class_name(rule)?
    } else {
        qual(&nsname(env, r.namespace), &r.name)?
    };
    Ok(Some(format!("CREATE RULE \"_RETURN\" AS\n    ON SELECT TO {target} DO INSTEAD {def}")))
}

pub(super) fn serial_sequence_call(env: &CatalogEnv, args: &[Datum]) -> Result<Datum> {
    let (Some(table), Some(column)) = (args.first().and_then(Datum::as_str), args.get(1).and_then(Datum::as_str)) else {
        return Ok(Datum::Null);
    };
    let (rel_oid, rel_name) = resolve_relation_text(env, table)?;
    let snap = env.snapshot();
    // (has user column, is a system column name)
    let found = match snap.class(rel_oid) {
        Some(ClassRef::Relation(o)) => snap.relation(o).map(|r| {
            let user = r.column_by_name(column).is_some();
            let system = !user
                && r.kind.has_system_columns()
                && matches!(column, "ctid" | "xmin" | "xmax" | "cmin" | "cmax" | "tableoid");
            (user, system)
        }),
        _ => None,
    };
    match found {
        Some((true, _)) => Ok(opt_text(deparse::serial_sequence(env, rel_oid, column)?)),
        // System columns have a (negative) attnum and never own a sequence.
        Some((false, true)) => Ok(Datum::Null),
        _ => Err(errors::column_of_relation_does_not_exist(column, &rel_name)),
    }
}

// ------------------------------------------------------------------ functions

pub(super) fn function_arg_default(env: &CatalogEnv, oid: Oid, nth: i32) -> Result<Option<String>> {
    if nth < 1 {
        return Ok(None);
    }
    let idx = (nth - 1) as usize;
    if let Some(f) = env.snapshot().function(oid) {
        let input = |a: &&FuncArg| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic);
        let arg = f.args.get(idx).filter(input);
        let default = arg.and_then(|a| Some((a.default.as_ref()?, a.type_oid)));
        let shown = default.map(|(d, ty)| env.print_stored(TextOwner::Argument(ty), d, PrintStyle::default()));
        return Ok(shown.transpose()?.map(|text| text.into_owned()));
    }
    Ok(builtin_arg_default(oid, idx))
}

fn builtin_arg_default(oid: Oid, idx: usize) -> Option<String> {
    let p = catalog_data::builtin_proc(oid)?;
    let numargs = if p.all_arg_types.is_empty() { p.arg_types.len() } else { p.all_arg_types.len() };
    let is_input = |i: usize| match p.arg_modes.get(i) {
        None => true,
        Some(m) => matches!(*m, b'i' | b'b' | b'v'),
    };
    if idx >= numargs || !is_input(idx) || p.arg_defaults.is_empty() {
        return None;
    }
    let nth_input = (0..=idx).filter(|i| is_input(*i)).count() as i64;
    let defaults = split_top_level_commas(p.arg_defaults);
    let nth_default = nth_input - 1 - (i64::from(p.nargs) - i64::from(p.ndefaults));
    if nth_default < 0 {
        return None;
    }
    defaults.get(nth_default as usize).map(|s| s.to_string())
}

/// Split `a, 'x,y', f(1, 2)` at commas outside quotes and brackets.
pub(super) fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '\'' | '"' => quote = Some(c),
                '(' | '[' => depth += 1,
                ')' | ']' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(s[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            },
        }
    }
    out.push(s[start..].trim());
    out
}

// ------------------------------------------------------------------ partitioning / replica identity

pub(super) fn partkeydef(env: &CatalogEnv, rel: Oid) -> Result<Option<String>> {
    let Some(r) = env.snapshot().relation(rel) else { return Ok(None) };
    let Some(pk) = r.partition_key.as_ref() else { return Ok(None) };
    let strat = match pk.strategy {
        b'h' => "HASH",
        b'l' => "LIST",
        b'r' => "RANGE",
        other => return Err(PgError::internal(format!("unexpected partition strategy: {other}"))),
    };
    let mut exprs = pk.exprs.iter();
    let method = crate::partition::key_method(pk);
    let mut parts = Vec::with_capacity(pk.columns.len());
    for (&attnum, item) in pk.columns.iter().zip(crate::partition::key_items(env, r)) {
        let mut part = if attnum != 0 {
            let col = r
                .column(attnum)
                .ok_or_else(|| PgError::internal(format!("cache lookup failed for attribute {attnum} of relation {rel}")))?;
            qi(&col.name)?
        } else {
            let e = exprs.next().ok_or_else(|| PgError::internal("too few entries in partexprs list"))?;
            let text = env.print_stored(TextOwner::Relation(rel), e, PrintStyle::default())?;
            deparse::index_expr_key_text(&text)
        };
        if item.collation != 0 && item.collation != item.type_collation {
            part.push_str(" COLLATE ");
            part.push_str(&crate::deparse::collation_name(env, item.collation)?);
        }
        crate::deparse::append_opclass(env, item.opclass, item.ty.oid, method.am_oid(), &mut part)?;
        parts.push(part);
    }
    Ok(Some(format!("{strat} ({})", parts.join(", "))))
}

/// `RelationGetReplicaIndex`: the primary key for DEFAULT identity, the flagged index for USING INDEX.
pub(super) fn replica_identity_index(env: &CatalogEnv, rel: Oid) -> Option<Oid> {
    let snap = env.snapshot();
    let r = snap.relation(rel)?;
    let indexes = snap.indexes_of(rel);
    match r.replica_identity {
        ReplicaIdentity::Default => indexes.iter().find(|i| i.primary && i.valid).map(|i| i.oid),
        ReplicaIdentity::Index => indexes.iter().find(|i| i.replident).map(|i| i.oid),
        ReplicaIdentity::Nothing | ReplicaIdentity::Full => None,
    }
}
