//! Definition text of catalog objects as PostgreSQL prints it: `pg_get_indexdef`,
//! `pg_get_constraintdef`, `pg_get_viewdef`, function signatures/results/definitions, sequence and
//! default helpers. Lease CAT-26. PG sources: `utils/adt/ruleutils.c` (`pg_get_indexdef_worker`,
//! `pg_get_constraintdef_worker`, `pg_get_functiondef`, `print_function_arguments`,
//! `print_function_rettype`, `pg_get_function_arguments`, `pg_get_function_identity_arguments`,
//! `pg_get_function_result`, `pg_get_serial_sequence` is `utils/adt/misc.c`).
//!
//! These are pure functions of the model (expression TEXT is stored; only structure is formatted
//! here), used by the `sysfuncs::info` SQL functions, `pg_indexes`, `pg_views`,
//! information_schema and `\d` output. All object/column names go through
//! `pgarbor_types::text::format::quote_identifier` (quotes when not `[a-z_][a-z0-9_$]*` or a
//! reserved keyword per `pg_keywords`). Table references in definitions are schema-qualified exactly
//! as PG's `generate_relation_name`/`generate_qualified_relation_name` decide (documented per
//! function).
//!
//! ## `indexdef` (oracle-verified)
//! `CREATE [UNIQUE ]INDEX <name> ON <schema>.<table> USING <am> (<keys>)[ INCLUDE (<cols>)]
//! [ NULLS NOT DISTINCT][ WITH (<opts>)][ WHERE <predicate>]` - the table is ALWAYS schema-qualified
//! (`ON zz_cat.t`), the index name never. Examples:
//! - `CREATE UNIQUE INDEX t_pk2 ON zz_cat.t USING btree (a) WITH (fillfactor='50')` (option VALUES are
//!   single-quoted in indexdef; reloptions array shows `fillfactor=50`)
//! - `CREATE INDEX i1 ON zz_cat.t USING btree (((a + 1)))` (expression keys that are not plain function
//!   calls get an extra pair of parentheses), `... (lower(b))`, `... (a DESC NULLS LAST, b)`,
//!   `... (a) INCLUDE (a)`.
//!
//! Key rendering: plain column -> quoted CURRENT column name (looked up by attnum, so a renamed
//! column prints its new name even though `IndexKey::name` keeps the old one); expression -> the
//! stored text; then ` <opclass>` only when the opclass is not the default for the type, then
//! ` COLLATE "<name>"` only when the collation differs from the column/type default (`COLLATE "C"`),
//! then ` DESC`, then ` NULLS FIRST|LAST` only when different from the default (ASC -> NULLS LAST,
//! DESC -> NULLS FIRST). `pretty` changes nothing here but spacing after commas is `, `.
//! With `column = Some(n)` (1-based) only that key's text is returned (`pg_get_indexdef(oid, n, pretty)`),
//! `column = Some(0)` is the full definition.
//!
//! ## `constraintdef` (oracle-verified for 18.6)
//! - PK: `PRIMARY KEY (id)`; UNIQUE: `UNIQUE (b)` / `UNIQUE NULLS NOT DISTINCT (b)`; with INCLUDE:
//!   `PRIMARY KEY (id) INCLUDE (x)`; backing-index options: ` WITH (fillfactor='70')`.
//! - CHECK: `CHECK ((c > 0))` = `CHECK (` + stored text + `)`; stored text already has its own
//!   parentheses as `pg_get_expr` prints them.
//! - NOT NULL: `NOT NULL a`; domain: `NOT NULL`, `CHECK ((VALUE > 0))`.
//! - FK: `FOREIGN KEY (f) REFERENCES t(id)` + ` MATCH FULL` (simple prints nothing) + ` ON UPDATE
//!   <action>` only if not NO ACTION + ` ON DELETE <action>` (with `SET NULL (a, b)` /
//!   `SET DEFAULT (a)` column lists when `delete_set_columns` is non-empty); the referenced table
//!   name is schema-qualified only when not visible in the search path (`env`).
//! - Trailing modifiers in this order: ` DEFERRABLE`, ` INITIALLY DEFERRED` (only when
//!   deferrable), ` NOT VALID` (when `!validated`), ` NOT ENFORCED` (when `!enforced`).
//! - EXCLUDE is unsupported (0A000 is never reached: such constraints cannot exist).
//!
//! ## Functions
//! - `function_arguments`: `pg_get_function_arguments`: every parameter with mode words:
//!   `a integer, b text DEFAULT 'x'::text, OUT o1 integer, VARIADIC v integer[]`; IN mode is implicit
//!   (no word), `INOUT`, `OUT`, `VARIADIC`; TABLE columns are NOT listed (they appear in the result);
//!   unnamed parameters print only the type; defaults print ` DEFAULT <expr>` (stored text).
//! - `function_identity_arguments`: same but without defaults and without OUT/TABLE params
//!   (`integer, integer[]`; mode words kept for INOUT/VARIADIC).
//! - `function_result`: `integer`, `SETOF integer`, `TABLE(a integer, b text)` (for TABLE params),
//!   `record`; procedures -> None (NULL).
//! - `functiondef`: `pg_get_functiondef` full statement:
//!   `CREATE OR REPLACE FUNCTION zz_cat.f(a integer)\n RETURNS integer\n LANGUAGE sql\nAS $function$select a$function$\n`
//!   with clauses in PG order (RETURNS, LANGUAGE, WINDOW (no), IMMUTABLE|STABLE (VOLATILE omitted),
//!   STRICT, SECURITY DEFINER, LEAKPROOF, PARALLEL SAFE|RESTRICTED (UNSAFE omitted), COST n (when
//!   not default 100/1), ROWS n (SRFs when not 1000), `SET name TO 'value'` lines), body dollar-quoted
//!   with the tag `$function$` (if the body itself contains that tag PG tries `$function$` then appends
//!   a digit suffix tag: `$function1$`...). Procedures (oracle): `CREATE OR REPLACE PROCEDURE
//!   zz_cat.pr(IN x integer)\n LANGUAGE sql\nAS $procedure$select 1$procedure$\n` - no RETURNS, the IN
//!   mode word IS printed for procedure parameters, body tag `$procedure$`. The name is always
//!   schema-qualified. Output ends with a newline; plpgsql/stable example: `CREATE OR REPLACE
//!   FUNCTION zz_cat.g(a integer)\n RETURNS TABLE(x integer, y text)\n LANGUAGE plpgsql\n STABLE\nAS
//!   $function$begin ... end$function$\n`.
//!
//! ## Misc
//! - `serial_sequence(table, column)`: `pg_get_serial_sequence`: the sequence OWNED BY (table, column)
//!   (serial or identity) as `schema.seq` text quoted per `quote_qualified_identifier`; NULL if none.
//! - `viewdef`: `ViewDef::query.sql` verbatim for user views/matviews; system views: the stored
//!   `builtin::system_view_def`. Non-views -> None (`pg_get_viewdef` returns NULL? PG raises
//!   `"t" is not a view` 42809 for tables: return `Err(errors::not_a(name, "view"))`).
use crate::builtin;
use crate::builtin::SYSTEM_RELS;
use crate::env::CatalogEnv;
use crate::errors;
use crate::index_am;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::catalog_data::builtin_proc;
use pgarbor_types::text::format::quote_identifier;

#[path = "deparse_functions.rs"]
mod deparse_functions;
#[path = "deparse_objects.rs"]
mod deparse_objects;
pub(crate) use self::deparse_objects::{case_layout, trigger_action_statement};
pub use self::deparse_functions::{
    function_arguments, function_identity_arguments, function_result, functiondef, routine_body,
    routine_body_display,
};
pub use self::deparse_objects::{constraintdef, indexdef, indexdef_for, triggerdef, viewdef};

// ---------------------------------------------------------------- small text helpers

/// PG `simple_quote_literal` with `standard_conforming_strings` on: only `'` is doubled.
fn simple_quote_literal(out: &mut String, s: &str) {
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push(ch);
        }
        out.push(ch);
    }
    out.push('\'');
}

/// PG `quote_qualified_identifier`.
fn quote_qualified(nsp: &str, name: &str) -> Result<String> {
    Ok(format!("{}.{}", quote_identifier(nsp)?, quote_identifier(name)?))
}

/// PG `flatten_reloptions` over `name=value` strings.
fn flatten_reloptions(opts: &[String]) -> Result<Option<String>> {
    if opts.is_empty() {
        return Ok(None);
    }
    let mut s = String::new();
    for (i, o) in opts.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        let (name, value) = o.split_once('=').unwrap_or((o.as_str(), ""));
        s.push_str(&quote_identifier(name)?);
        s.push('=');
        simple_quote_literal(&mut s, value);
    }
    Ok(Some(s))
}

/// How an index expression key is printed by `pg_get_indexdef` (ruleutils.c): bare when it looks like a function call, otherwise wrapped in parentheses.
pub fn index_expr_key_text(sql: &str) -> String {
    if looks_like_function(sql) {
        sql.to_string()
    } else {
        format!("({sql})")
    }
}

/// An index expression key as the `Key (...)=(...)` error detail prints it. PG deparses it in pretty
/// mode, without the parentheses the stored text of an operator expression already has, and then wraps
/// it: text that one pair already encloses is therefore not wrapped again.
pub fn index_expr_detail_text(sql: &str) -> String {
    // `f(...)` looks like a function exactly when one pair of parentheses encloses all of `(...)`.
    if sql.starts_with('(') && looks_like_function(&format!("f{sql}")) {
        sql.to_string()
    } else {
        index_expr_key_text(sql)
    }
}

/// Text-level `looks_like_function`: `name(...)` where the first `(` is closed by the final `)`.
fn looks_like_function(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'.') {
        i += 1;
    }
    if i == 0 || i >= b.len() || b[i] != b'(' || !(b[0].is_ascii_alphabetic() || b[0] == b'_') {
        return false;
    }
    let mut depth = 0i32;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut j = i;
    while j < b.len() {
        let c = b[j];
        if in_sq {
            if c == b'\'' {
                if b.get(j + 1) == Some(&b'\'') {
                    j += 1;
                } else {
                    in_sq = false;
                }
            }
        } else if in_dq {
            if c == b'"' {
                if b.get(j + 1) == Some(&b'"') {
                    j += 1;
                } else {
                    in_dq = false;
                }
            }
        } else {
            match c {
                b'\'' => in_sq = true,
                b'"' => in_dq = true,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return j == b.len() - 1;
                    }
                }
                _ => {}
            }
        }
        j += 1;
    }
    false
}

/// Split a comma-separated expression list at top level (outside quotes, parentheses, brackets).
fn split_top_level(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    if s.trim().is_empty() {
        return out;
    }
    let b = s.as_bytes();
    let mut depth = 0i32;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut start = 0usize;
    let mut j = 0usize;
    while j < b.len() {
        let c = b[j];
        if in_sq {
            if c == b'\'' {
                if b.get(j + 1) == Some(&b'\'') {
                    j += 1;
                } else {
                    in_sq = false;
                }
            }
        } else if in_dq {
            if c == b'"' {
                if b.get(j + 1) == Some(&b'"') {
                    j += 1;
                } else {
                    in_dq = false;
                }
            }
        } else {
            match c {
                b'\'' => in_sq = true,
                b'"' => in_dq = true,
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b',' if depth == 0 => {
                    out.push(s[start..j].trim().to_string());
                    start = j + 1;
                }
                _ => {}
            }
        }
        j += 1;
    }
    out.push(s[start..].trim().to_string());
    out
}

/// C `printf("%g")` of a double (6 significant digits).
fn fmt_g(v: f64) -> String {
    if v.is_nan() {
        return "NaN".to_string();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Infinity".to_string() } else { "-Infinity".to_string() };
    }
    if v == 0.0 {
        return "0".to_string();
    }
    let sci = format!("{:.5e}", v);
    let (mant, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if !(-4..6).contains(&exp) {
        let mut m = mant.to_string();
        if m.contains('.') {
            while m.ends_with('0') {
                m.pop();
            }
            if m.ends_with('.') {
                m.pop();
            }
        }
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{m}e{sign}{:02}", exp.unsigned_abs())
    } else {
        let decimals = (5 - exp).max(0) as usize;
        let mut f = format!("{:.*}", decimals, v);
        if f.contains('.') {
            while f.ends_with('0') {
                f.pop();
            }
            if f.ends_with('.') {
                f.pop();
            }
        }
        f
    }
}

// ---------------------------------------------------------------- catalog lookups

fn namespace_name(env: &CatalogEnv, oid: Oid) -> Result<String> {
    if let Some(n) = env.snapshot().namespace(oid) {
        return Ok(env.namespace_name_or_temp(oid, &n.name));
    }
    if let Some(n) = builtin::builtin_namespace(oid) {
        return Ok(n.name.to_string());
    }
    Err(errors::cache_lookup_failed("schema", oid))
}

/// PG `generate_qualified_relation_name`: always schema-qualified.
fn qualified_relation_name(env: &CatalogEnv, oid: Oid) -> Result<String> {
    match env.snapshot().class_identity(oid) {
        Some((ns, name, _)) => quote_qualified(&namespace_name(env, ns)?, name),
        None => Err(errors::cache_lookup_failed("relation", oid)),
    }
}

/// Current name of column `attnum` of `table` (PG `get_attname`).
fn column_name(env: &CatalogEnv, table: Oid, attnum: i16) -> Result<String> {
    let system = SYSTEM_RELS.iter().find(|r| r.oid == table);
    if let Some(column) = system.and_then(|r| r.columns.iter().find(|c| c.attnum == attnum)) {
        return Ok(column.name.to_string());
    }
    env.snapshot()
        .relation(table)
        .and_then(|r| r.column(attnum))
        .filter(|c| !c.dropped)
        .map(|c| c.name.clone())
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for attribute {attnum} of relation {table}")))
}

/// PG `decompile_column_index_array`.
fn decompile_columns(env: &CatalogEnv, table: Oid, cols: &[i16], with_period: bool, out: &mut String) -> Result<()> {
    for (j, a) in cols.iter().enumerate() {
        let name = quote_identifier(&column_name(env, table, *a)?)?;
        if j == 0 {
            out.push_str(&name);
        } else {
            out.push_str(", ");
            if with_period && j == cols.len() - 1 {
                out.push_str("PERIOD ");
            }
            out.push_str(&name);
        }
    }
    Ok(())
}

/// PG `get_reloptions` for an index key's operator class options: ` (name=value, ...)`. A value is left bare
/// when it is a plain identifier, and quoted as a literal otherwise (`siglen='1'`).
fn append_opclass_options(options: &[(String, String)], buf: &mut String) -> Result<()> {
    buf.push_str(" (");
    for (i, (name, value)) in options.iter().enumerate() {
        if i > 0 {
            buf.push_str(", ");
        }
        buf.push_str(&quote_identifier(name)?);
        buf.push('=');
        if quote_identifier(value)? == *value {
            buf.push_str(value);
        } else {
            simple_quote_literal(buf, value);
        }
    }
    buf.push(')');
    Ok(())
}

/// PG `get_opclass_name`: ` <opclass>` only when not the default for `keytype`.
pub fn append_opclass(env: &CatalogEnv, opclass: Oid, keytype: Oid, am: Oid, buf: &mut String) -> Result<()> {
    let class = env
        .all_opclasses()
        .into_iter()
        .find(|c| c.oid == opclass)
        .ok_or_else(|| errors::cache_lookup_failed("opclass", opclass))?;
    if index_am::default_opclass_of(env, keytype, am) == Some(opclass) {
        return Ok(());
    }
    buf.push(' ');
    // Being on the search path is not enough: an earlier schema may hold the same name.
    if env.lookup_opclass(am, None, &class.name)? != Some(opclass) {
        buf.push_str(&quote_identifier(&namespace_name(env, class.namespace)?)?);
        buf.push('.');
    }
    buf.push_str(&quote_identifier(&class.name)?);
    Ok(())
}

/// PG `generate_collation_name`.
pub(crate) fn collation_name(env: &CatalogEnv, oid: Oid) -> Result<String> {
    env.format_collation(oid).ok_or_else(|| errors::cache_lookup_failed("collation", oid))
}


/// PG `generate_function_name` for a function called without declared arguments.
fn function_name(env: &CatalogEnv, func: Oid) -> Result<String> {
    let (namespace, name) = match env.snapshot().function(func) {
        Some(f) => (f.namespace, f.name.as_str()),
        None => match builtin_proc(func) {
            Some(p) => (p.namespace, p.name),
            None => return Err(errors::cache_lookup_failed("function", func)),
        },
    };
    if env.function_is_visible(func)? {
        quote_identifier(name)
    } else {
        quote_qualified(&namespace_name(env, namespace)?, name)
    }
}

// ---------------------------------------------------------------- misc

/// `pg_get_serial_sequence`: the sequence owned by `table.column`.
// CONTRACT
pub fn serial_sequence(env: &CatalogEnv, table: Oid, column: &str) -> Result<Option<String>> {
    let snap = env.snapshot();
    let rel = snap.relation(table).ok_or_else(|| errors::cache_lookup_failed("relation", table))?;
    let col = rel
        .column_by_name(column)
        .ok_or_else(|| errors::column_of_relation_does_not_exist(column, &rel.name))?;
    match snap.sequences_owned_by(table, col.attnum).first() {
        Some(seq) => Ok(Some(quote_qualified(&namespace_name(env, seq.namespace)?, &seq.name)?)),
        None => Ok(None),
    }
}

#[cfg(test)]
#[path = "deparse_tests.rs"]
mod tests;

#[cfg(test)]
mod case_layout_tests {
    use super::case_layout;

    #[test]
    fn each_case_keyword_starts_a_line_outside_literals() {
        assert_eq!(
            case_layout("((x > 0) AND CASE WHEN (x = 1) THEN CASE y WHEN 'CASE END'::text THEN 2 END ELSE 3 END)"),
            "((x > 0) AND\nCASE\n    WHEN (x = 1) THEN\n    CASE y\n        WHEN 'CASE END'::text THEN 2\n    END\n    ELSE 3\nEND)"
        );
        assert_eq!(case_layout("(\"CASE\" = E'\\' END')"), "(\"CASE\" = E'\\' END')");
    }
}
