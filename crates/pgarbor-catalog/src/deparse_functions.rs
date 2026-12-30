use crate::builtin;
use crate::builtin::proc_support;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::printer::{PrintStyle, TextOwner};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::{
    builtin_aggregate, builtin_cost, builtin_leakproof, builtin_parallel, builtin_proc,
    builtin_rows, builtin_sql_body, builtin_sql_source, AggKind, BuiltinProc, ProcKind,
};
use pgarbor_types::names::display_name;
use pgarbor_types::text::format::quote_identifier;

use super::{fmt_g, function_name, namespace_name, quote_qualified, simple_quote_literal, split_top_level};

// ---------------------------------------------------------------- functions

struct ArgView {
    name: String,
    ty: Oid,
    mode: ArgMode,
    default: Option<String>,
}

struct ProcView {
    kind: FuncKind,
    args: Vec<ArgView>,
    /// For an ordered-set or hypothetical-set aggregate, the number of direct arguments: the ones printed
    /// before `ORDER BY`.
    order_by_at: Option<usize>,
    ret: Oid,
    retset: bool,
}

/// `defaults`: whether the caller prints them. A default is bound again to be printed, which can fail.
fn proc_view(env: &CatalogEnv, func: Oid, defaults: bool) -> Result<Option<ProcView>> {
    if let Some(f) = env.snapshot().function(func) {
        let default = |a: &FuncArg| -> Result<Option<String>> {
            let shown = a.default.as_ref().filter(|_| defaults).map(|d| env.print_stored(TextOwner::Argument(a.type_oid), d, PrintStyle::default()));
            Ok(shown.transpose()?.map(|text| text.into_owned()))
        };
        return Ok(Some(ProcView {
            kind: f.kind,
            args: f
                .args
                .iter()
                .map(|a| Ok(ArgView { name: a.name.clone(), ty: a.type_oid, mode: a.mode, default: default(a)? }))
                .collect::<Result<_>>()?,
            order_by_at: env
                .snapshot()
                .aggregate_def(func)
                .filter(|a| a.kind != b'n')
                .map(|a| usize::try_from(a.num_direct_args).unwrap_or(0)),
            ret: f.ret,
            retset: f.retset,
        }));
    }
    let Some(p) = builtin_proc(func) else { return Ok(None) };
    let types = if p.all_arg_types.is_empty() { p.arg_types } else { p.all_arg_types };
    let mut args: Vec<ArgView> = types
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let mode = if p.arg_modes.is_empty() {
                ArgMode::In
            } else {
                match p.arg_modes.get(i).copied().unwrap_or(b'i') {
                    b'o' => ArgMode::Out,
                    b'b' => ArgMode::InOut,
                    b'v' => ArgMode::Variadic,
                    b't' => ArgMode::Table,
                    _ => ArgMode::In,
                }
            };
            ArgView { name: p.arg_names.get(i).copied().unwrap_or("").to_string(), ty: *t, mode, default: None }
        })
        .collect();
    let defaults = split_top_level(p.arg_defaults);
    if !defaults.is_empty() {
        let input_idx: Vec<usize> = args
            .iter()
            .enumerate()
            .filter(|(_, a)| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic))
            .map(|(i, _)| i)
            .collect();
        let skip = input_idx.len().saturating_sub(defaults.len());
        for (slot, d) in input_idx.iter().skip(skip).zip(defaults) {
            args[*slot].default = Some(d);
        }
    }
    let kind = match p.kind {
        ProcKind::Function => FuncKind::Function,
        ProcKind::Aggregate => FuncKind::Aggregate,
        ProcKind::Window => FuncKind::Window,
        ProcKind::Procedure => FuncKind::Procedure,
    };
    let order_by_at = builtin_aggregate(func)
        .filter(|a| a.kind != AggKind::Normal)
        .map(|a| usize::try_from(pgarbor_types::catalog_data::aggregate_num_direct_args(a)).unwrap_or(0));
    Ok(Some(ProcView { kind, args, order_by_at, ret: p.ret, retset: p.retset }))
}

/// PG `print_function_arguments`; returns the number of arguments printed.
fn print_function_arguments(
    env: &CatalogEnv,
    pv: &ProcView,
    print_table_args: bool,
    print_defaults: bool,
    buf: &mut String,
) -> Result<usize> {
    let mut printed = 0usize;
    let order_by_at = if print_table_args { None } else { pv.order_by_at };
    // A variadic hypothetical-set aggregate has one stored argument that stands for both its direct and its
    // aggregated ones, so that argument is printed on both sides of ORDER BY.
    let repeated = match order_by_at {
        Some(n) if n > 0 && n == pv.args.len() => pv.args.last(),
        _ => None,
    };
    for a in pv.args.iter().chain(repeated) {
        let (modename, isinput) = match a.mode {
            ArgMode::In => (if pv.kind == FuncKind::Procedure { "IN " } else { "" }, true),
            ArgMode::InOut => ("INOUT ", true),
            ArgMode::Out => ("OUT ", false),
            ArgMode::Variadic => ("VARIADIC ", true),
            ArgMode::Table => ("", false),
        };
        if print_table_args != (a.mode == ArgMode::Table) {
            continue;
        }
        if order_by_at == Some(printed) {
            buf.push_str(if printed > 0 { " ORDER BY " } else { "ORDER BY " });
        } else if printed > 0 {
            buf.push_str(", ");
        }
        buf.push_str(modename);
        if !a.name.is_empty() {
            buf.push_str(&quote_identifier(&a.name)?);
            buf.push(' ');
        }
        buf.push_str(&display_name(env, a.ty));
        if print_defaults && isinput
            && let Some(d) = &a.default {
                buf.push_str(" DEFAULT ");
                buf.push_str(d);
            }
        printed += 1;
    }
    Ok(printed)
}

/// PG `print_function_rettype`.
fn print_function_rettype(env: &CatalogEnv, pv: &ProcView) -> Result<String> {
    let mut r = String::new();
    let mut ntab = 0;
    if pv.retset {
        r.push_str("TABLE(");
        ntab = print_function_arguments(env, pv, true, false, &mut r)?;
        if ntab > 0 {
            r.push(')');
        } else {
            r.clear();
        }
    }
    if ntab == 0 {
        if pv.retset {
            r.push_str("SETOF ");
        }
        r.push_str(&display_name(env, pv.ret));
    }
    Ok(r)
}

/// `pg_get_function_arguments` for a user or builtin function OID.
// CONTRACT
pub fn function_arguments(env: &CatalogEnv, func: Oid) -> Result<Option<String>> {
    let Some(pv) = proc_view(env, func, true)? else {
        return Ok(None);
    };
    let mut buf = String::new();
    print_function_arguments(env, &pv, false, true, &mut buf)?;
    Ok(Some(buf))
}

/// `pg_get_function_identity_arguments`.
// CONTRACT
pub fn function_identity_arguments(env: &CatalogEnv, func: Oid) -> Result<Option<String>> {
    let Some(pv) = proc_view(env, func, false)? else {
        return Ok(None);
    };
    let mut buf = String::new();
    print_function_arguments(env, &pv, false, false, &mut buf)?;
    Ok(Some(buf))
}

/// `pg_get_function_result` (None for procedures and unknown OIDs).
// CONTRACT
pub fn function_result(env: &CatalogEnv, func: Oid) -> Result<Option<String>> {
    let Some(pv) = proc_view(env, func, false)? else {
        return Ok(None);
    };
    if pv.kind == FuncKind::Procedure {
        return Ok(None);
    }
    print_function_rettype(env, &pv).map(Some)
}

/// GUCs flagged `GUC_LIST_QUOTE` (their proconfig value is a list of identifiers/strings).
fn guc_is_list_quote(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "search_path",
        "temp_tablespaces",
        "local_preload_libraries",
        "session_preload_libraries",
        "shared_preload_libraries",
        "unix_socket_directories",
    ];
    NAMES.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// PG `SplitGUCList` (comma separated, optional double-quoted elements, whitespace trimmed).
fn split_guc_list(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    loop {
        while i < n && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        let mut cur = String::new();
        if chars[i] == '"' {
            i += 1;
            loop {
                if i >= n {
                    return None;
                }
                if chars[i] == '"' {
                    if i + 1 < n && chars[i + 1] == '"' {
                        cur.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                cur.push(chars[i]);
                i += 1;
            }
            while i < n && chars[i].is_whitespace() {
                i += 1;
            }
        } else {
            while i < n && chars[i] != ',' {
                cur.push(chars[i]);
                i += 1;
            }
            cur = cur.trim_end().to_string();
        }
        out.push(cur);
        if i >= n {
            break;
        }
        if chars[i] != ',' {
            return None;
        }
        i += 1;
        if i >= n {
            return None;
        }
    }
    Some(out)
}

/// `pg_get_functiondef` of a built-in routine. The SQL-language ones are implemented natively and
/// have no body to print.
fn builtin_functiondef(env: &CatalogEnv, p: &BuiltinProc) -> Result<String> {
    let kind = p.kind.as_char();
    if kind == 'a' {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is an aggregate function", p.name)));
    }
    let pv = proc_view(env, p.oid, true)?.ok_or_else(|| errors::cache_lookup_failed("function", p.oid))?;
    let mut buf = String::from("CREATE OR REPLACE FUNCTION ");
    buf.push_str(&quote_qualified(&namespace_name(env, p.namespace)?, p.name)?);
    buf.push('(');
    print_function_arguments(env, &pv, false, true, &mut buf)?;
    buf.push_str(")\n RETURNS ");
    buf.push_str(&print_function_rettype(env, &pv)?);
    let lang = env.snapshot().language(p.lang).ok_or_else(|| errors::cache_lookup_failed("language", p.lang))?;
    buf.push_str("\n LANGUAGE ");
    buf.push_str(&quote_identifier(&lang.name)?);
    buf.push('\n');
    let oldlen = buf.len();
    if kind == 'w' {
        buf.push_str(" WINDOW");
    }
    match p.volatility.as_char() {
        'i' => buf.push_str(" IMMUTABLE"),
        's' => buf.push_str(" STABLE"),
        _ => {}
    }
    match builtin_parallel(p.oid) {
        b'r' => buf.push_str(" PARALLEL RESTRICTED"),
        b'u' => {}
        _ => buf.push_str(" PARALLEL SAFE"),
    }
    if p.strict {
        buf.push_str(" STRICT");
    }
    if builtin_leakproof(p.oid) {
        buf.push_str(" LEAKPROOF");
    }
    // The default cost follows the language, as functioncmds.c does.
    let cost = builtin_cost(p.oid);
    let default_cost: f32 = if p.lang == builtin::LANG_INTERNAL || p.lang == builtin::LANG_C { 1.0 } else { 100.0 };
    if cost != default_cost {
        buf.push_str(" COST ");
        buf.push_str(&fmt_g(f64::from(cost)));
    }
    let rows = builtin_rows(p.oid, p.retset);
    if rows > 0.0 && rows != 1000.0 {
        buf.push_str(" ROWS ");
        buf.push_str(&fmt_g(f64::from(rows)));
    }
    let support = proc_support::builtin(p.oid);
    if support != 0 {
        buf.push_str(" SUPPORT ");
        buf.push_str(&function_name(env, support)?);
    }
    if buf.len() != oldlen {
        buf.push('\n');
    }
    // The SQL-standard bodies are kept as the text PostgreSQL prints; the others quote `prosrc`.
    if let Some(body) = builtin_sql_body(p.oid) {
        buf.push_str(body);
        return Ok(buf);
    }
    buf.push_str("AS ");
    if builtin::PLPGSQL_HANDLERS.contains(&p.oid) {
        buf.push_str("'$libdir/plpgsql', ");
    }
    let source = builtin_sql_source(p.oid).unwrap_or(p.prosrc);
    buf.push_str(&format!("$function${}$function$\n", source));
    Ok(buf)
}

/// `pg_get_functiondef` (user functions; builtin -> 42809 `"x" is an aggregate function`-style
/// errors are `internal`: builtin functions have no source: `Err(errors::cache_lookup_failed)`).
// CONTRACT
pub fn functiondef(env: &CatalogEnv, func: Oid) -> Result<Option<String>> {
    let snap = env.snapshot();
    let Some(f) = snap.function(func) else {
        return builtin_proc(func).map(|p| builtin_functiondef(env, p)).transpose();
    };
    if f.kind == FuncKind::Aggregate {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is an aggregate function", f.name)));
    }
    let pv = proc_view(env, func, true)?.ok_or_else(|| errors::cache_lookup_failed("function", func))?;
    let isfunction = f.kind != FuncKind::Procedure;
    let mut buf = String::new();

    buf.push_str("CREATE OR REPLACE ");
    buf.push_str(if isfunction { "FUNCTION " } else { "PROCEDURE " });
    buf.push_str(&quote_qualified(&namespace_name(env, f.namespace)?, &f.name)?);
    buf.push('(');
    print_function_arguments(env, &pv, false, true, &mut buf)?;
    buf.push_str(")\n");
    if isfunction {
        buf.push_str(" RETURNS ");
        buf.push_str(&print_function_rettype(env, &pv)?);
        buf.push('\n');
    }

    let lang = env
        .snapshot()
        .language(f.language)
        .ok_or_else(|| errors::cache_lookup_failed("language", f.language))?;
    buf.push_str(" LANGUAGE ");
    buf.push_str(&quote_identifier(&lang.name)?);
    buf.push('\n');

    // `protrftypes` is what the function depends on the transforms of.
    let transforms: Vec<String> = f
        .depends_on
        .iter()
        .filter(|d| d.class == ObjClass::Transform)
        .filter_map(|d| env.snapshot().transforms().find(|t| t.oid == d.oid))
        .map(|t| format!("FOR TYPE {}", display_name(env, t.type_oid)))
        .collect();
    if !transforms.is_empty() {
        buf.push_str(&format!(" TRANSFORM {}\n", transforms.join(", ")));
    }

    let oldlen = buf.len();
    if f.kind == FuncKind::Window {
        buf.push_str(" WINDOW");
    }
    match f.volatility {
        FuncVolatility::Immutable => buf.push_str(" IMMUTABLE"),
        FuncVolatility::Stable => buf.push_str(" STABLE"),
        FuncVolatility::Volatile => {}
    }
    match f.parallel {
        b's' => buf.push_str(" PARALLEL SAFE"),
        b'r' => buf.push_str(" PARALLEL RESTRICTED"),
        _ => {}
    }
    if f.strict {
        buf.push_str(" STRICT");
    }
    if f.security_definer {
        buf.push_str(" SECURITY DEFINER");
    }
    if f.leakproof {
        buf.push_str(" LEAKPROOF");
    }
    let default_cost: f32 = if f.language == builtin::LANG_INTERNAL || f.language == builtin::LANG_C { 1.0 } else { 100.0 };
    if f.cost != default_cost {
        buf.push_str(" COST ");
        buf.push_str(&fmt_g(f.cost as f64));
    }
    if f.retset && f.rows > 0.0 && f.rows != 1000.0 {
        buf.push_str(" ROWS ");
        buf.push_str(&fmt_g(f.rows as f64));
    }
    if f.support != 0 {
        buf.push_str(" SUPPORT ");
        buf.push_str(&function_name(env, f.support)?);
    }
    if buf.len() != oldlen {
        buf.push('\n');
    }

    for item in &f.config {
        let Some((name, value)) = item.split_once('=') else {
            continue;
        };
        buf.push_str(" SET ");
        buf.push_str(&quote_identifier(name)?);
        buf.push_str(" TO ");
        if guc_is_list_quote(name) {
            let list = split_guc_list(value)
                .ok_or_else(|| PgError::internal("invalid list syntax in proconfig item"))?;
            for (i, el) in list.iter().enumerate() {
                if i > 0 {
                    buf.push_str(", ");
                }
                simple_quote_literal(&mut buf, el);
            }
        } else {
            simple_quote_literal(&mut buf, value);
        }
        buf.push('\n');
    }

    match (&f.sql_body, f.language == builtin::LANG_SQL) {
        (Some(b), true) => buf.push_str(&routine_body(env, f, b)?),
        _ => {
            buf.push_str("AS ");
            if f.language == builtin::LANG_C
                && let Some(module) = f.probin.clone().or_else(|| crate::ddl::contrib::module_of(&f.body)) {
                    buf.push_str(&format!("'{}', ", module.replace('\'', "''")));
                }
            let mut dq = String::from(if isfunction { "$function" } else { "$procedure" });
            while f.body.contains(dq.as_str()) {
                dq.push('x');
            }
            dq.push('$');
            buf.push_str(&dq);
            buf.push_str(&f.body);
            buf.push_str(&dq);
        }
    }
    buf.push('\n');
    Ok(Some(buf))
}

/// The SQL-standard body `body` of `f` as `pg_get_function_sqlbody` prints it.
pub fn routine_body(env: &CatalogEnv, f: &Function, body: &StoredExpr) -> Result<String> {
    routine_body_display(f, &env.print_stored(TextOwner::Routine(f), body, PrintStyle::default())?)
}

/// A stored SQL-standard routine body with parameter names put back: the body keeps parameter `n` as `$n`
/// where PostgreSQL prints the bare name and `$0n` where it prints `routine.name`, so renaming the routine
/// does not touch it. A parameter without a name stays `$n`.
pub fn routine_body_display(f: &Function, sql: &str) -> Result<String> {
    let params: Vec<&str> = f
        .args
        .iter()
        .filter(|a| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic))
        .map(|a| a.name.as_str())
        .collect();
    restore_param_names(&f.name, &params, sql)
}

fn restore_param_names(routine: &str, params: &[&str], sql: &str) -> Result<String> {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    // Inside a literal or quoted identifier: the quote, and whether backslash escapes (E'...').
    let mut quoted: Option<(char, bool)> = None;
    let mut previous = ' ';
    while let Some(c) = chars.next() {
        if let Some((quote, escapes)) = quoted {
            out.push(c);
            if escapes && c == '\\' {
                out.extend(chars.next());
            } else if c == quote {
                // A doubled quote reopens the string at once.
                quoted = None;
                if chars.peek() == Some(&quote) {
                    out.extend(chars.next());
                    quoted = Some((quote, escapes));
                }
            }
        } else if c == '\'' || c == '"' {
            quoted = Some((c, c == '\'' && previous == 'E'));
            out.push(c);
        } else if c == '$' && !(previous.is_alphanumeric() || previous == '_') {
            let mut digits = String::new();
            while let Some(d) = chars.next_if(char::is_ascii_digit) {
                digits.push(d);
            }
            let name = digits.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).and_then(|i| params.get(i));
            match name {
                Some(name) if !name.is_empty() => {
                    if digits.starts_with('0') {
                        out.push_str(&quote_identifier(routine)?);
                        out.push('.');
                    }
                    out.push_str(&quote_identifier(name)?);
                }
                _ => {
                    out.push('$');
                    out.push_str(digits.trim_start_matches('0'));
                }
            }
        } else {
            out.push(c);
        }
        previous = c;
    }
    Ok(out)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routine_body_parameter_names() -> Result<()> {
        let shown = restore_param_names("fn", &["a", ""], "SELECT $1, $01, $2, '$1''$1', E'\\'$1', \"$1\"")?;
        assert_eq!(shown, "SELECT a, fn.a, $2, '$1''$1', E'\\'$1', \"$1\"");
        Ok(())
    }

    #[test]
    fn guc_list_splitting() {
        assert_eq!(split_guc_list("public, \"My Schema\"").unwrap(), vec!["public", "My Schema"]);
        assert_eq!(split_guc_list("a").unwrap(), vec!["a"]);
        assert!(split_guc_list("\"a").is_none());
    }
}
