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
use crate::builtin::SYSTEM_RELS;
use crate::system_objects;
use crate::builtin::proc_support;
use pgarbor_types::catalog_data::{
    builtin_cost, builtin_leakproof, builtin_parallel, builtin_rows, builtin_sql_body, builtin_sql_source, BuiltinProc,
};
use crate::builtin;
use crate::env::CatalogEnv;
use crate::errors;
use crate::index_am;
use crate::model::*;
use crate::printer::{PrintStyle, TextOwner};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::{builtin_aggregate, builtin_proc, AggKind, ProcKind};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::names::display_name;
use pgarbor_types::text::format::quote_identifier;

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
        format!("{m}e{sign}{:02}", exp.abs())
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

// ---------------------------------------------------------------- indexes

/// Name of the access method as `USING` spells it.
fn index_am_name(env: &CatalogEnv, idx: &Index) -> Result<String> {
    env.access_method_display_name(idx.am_oid()).ok_or_else(|| errors::cache_lookup_failed("access method", idx.am_oid()))
}

/// PG `appendContextKeyword`: end the line and indent, wrapping the indentation past 40.
fn case_line(out: &mut String, level: usize) {
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('\n');
    let amount = if level < 40 { level } else { (40 + (level - 40) / 4) % 40 };
    out.extend(std::iter::repeat_n(' ', amount));
}

/// Stored expression text with its `CASE`s laid out as PG's deparser prints them outside error
/// messages (`PRETTYFLAG_INDENT`, which every `pg_get_*def` and `pg_get_expr` sets): each `CASE`,
/// `WHEN`, `ELSE` and `END` starts a line, one step of four further for each enclosing `CASE`.
pub(crate) fn case_layout(sql: &str) -> String {
    // The definition printer lays `CASE` out itself; a keyword alone on its line is its work.
    if sql.lines().any(|line| line.trim() == "CASE") {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len());
    let mut level = 0usize;
    let mut chars = sql.char_indices().peekable();
    let word_char = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    while let Some((start, c)) = chars.next() {
        if c == '\'' || c == '"' {
            // In `E'...'` a backslash also escapes the next character.
            let escapes = c == '\'' && out.ends_with('E');
            out.push(c);
            while let Some((_, q)) = chars.next() {
                out.push(q);
                if escapes && q == '\\' {
                    out.extend(chars.next().map(|(_, next)| next));
                } else if q == c {
                    // A doubled quote reopens the literal on the next turn.
                    break;
                }
            }
        } else if word_char(c) {
            let mut end = start + c.len_utf8();
            while let Some(&(at, next)) = chars.peek() {
                if !word_char(next) {
                    break;
                }
                end = at + next.len_utf8();
                chars.next();
            }
            let word = &sql[start..end];
            match word {
                "CASE" => {
                    case_line(&mut out, level);
                    level += 4;
                }
                "WHEN" | "ELSE" if level > 0 => case_line(&mut out, level),
                "END" if level > 0 => {
                    level -= 4;
                    case_line(&mut out, level);
                }
                _ => {}
            }
            out.push_str(word);
        } else {
            out.push(c);
        }
    }
    out
}

fn build_indexdef(
    env: &CatalogEnv,
    idx: &Index,
    colno: usize,
    pretty: bool,
    exclusion_ops: Option<&[Oid]>,
) -> Result<String> {
    let snap = env.snapshot();
    let rel = snap.relation(idx.table);
    let attrs_only = colno != 0;
    let nkey = idx.n_key_columns as usize;
    let mut buf = String::new();

    if let Some(_) = exclusion_ops {
        buf.push_str("EXCLUDE USING ");
        buf.push_str(&quote_identifier(&index_am_name(env, idx)?)?);
        buf.push_str(" (");
    } else if !attrs_only {
        let tbl = if pretty {
            env.qualified_class_name(idx.table)?
        } else {
            qualified_relation_name(env, idx.table)?
        };
        buf.push_str("CREATE ");
        if idx.unique {
            buf.push_str("UNIQUE ");
        }
        buf.push_str("INDEX ");
        buf.push_str(&quote_identifier(&idx.name)?);
        buf.push_str(" ON ");
        // The partitions have indexes of their own.
        if rel.is_some_and(|r| r.kind == RelKind::PartitionedTable) {
            buf.push_str("ONLY ");
        }
        buf.push_str(&tbl);
        buf.push_str(" USING ");
        buf.push_str(&quote_identifier(&index_am_name(env, idx)?)?);
        buf.push_str(" (");
    }

    let mut sep = "";
    for (keyno, key) in idx.keys.iter().enumerate() {
        if colno == 0 && keyno == nkey {
            buf.push_str(") INCLUDE (");
            sep = "";
        }
        if colno == 0 {
            buf.push_str(sep);
        }
        sep = ", ";
        let wanted = colno == 0 || colno == keyno + 1;

        let keycoltype: Oid;
        let keycolcollation: Oid;
        match key.column {
            Some(attnum) if attnum != 0 => {
                let col = rel.and_then(|r| r.column(attnum)).filter(|c| !c.dropped);
                let name = match col {
                    Some(c) => c.name.as_str(),
                    None => key.name.as_str(),
                };
                if wanted {
                    buf.push_str(&quote_identifier(name)?);
                }
                match col {
                    Some(c) => {
                        keycoltype = c.type_id.oid;
                        keycolcollation = c.collation;
                    }
                    None => {
                        keycoltype = key.type_id.oid;
                        keycolcollation = key.collation;
                    }
                }
            }
            _ => {
                let e = key
                    .expr
                    .as_ref()
                    .ok_or_else(|| PgError::internal("too few entries in indexprs list"))?;
                if wanted {
                    buf.push_str(&index_expr_key_text(&case_layout(&env.print_stored(TextOwner::Relation(idx.table), e, PrintStyle::new(pretty))?)));
                }
                keycoltype = key.type_id.oid;
                keycolcollation = match key.expr_collation {
                    0 => env.type_info(keycoltype).map(|i| i.collation).unwrap_or(0),
                    derived => derived,
                };
            }
        }

        if !attrs_only && keyno < nkey && wanted {
            if key.collation != 0 && key.collation != keycolcollation {
                buf.push_str(" COLLATE ");
                buf.push_str(&collation_name(env, key.collation)?);
            }
            // PG passes InvalidOid as the key type when the key has options, so the opclass is always named.
            let has_options = !key.opclass_options.is_empty();
            append_opclass(env, key.opclass, if has_options { 0 } else { keycoltype }, idx.am_oid(), &mut buf)?;
            if has_options {
                append_opclass_options(&key.opclass_options, &mut buf)?;
            }
            if idx.method == IndexMethod::Btree {
                if key.descending {
                    buf.push_str(" DESC");
                    if !key.nulls_first {
                        buf.push_str(" NULLS LAST");
                    }
                } else if key.nulls_first {
                    buf.push_str(" NULLS FIRST");
                }
            }
            if let Some(op) = exclusion_ops.and_then(|ops| ops.get(keyno)) {
                let info = env.operator_info(*op).ok_or_else(|| errors::cache_lookup_failed("operator", *op))?;
                buf.push_str(" WITH ");
                // Resolve against the actual key type: even a concrete overload of a polymorphic
                // builtin can shadow the stored operator at replay.
                let visible = env.operator_candidates(None, &info.name).and_then(|cands| {
                    pgarbor_types::ops::resolve_operator(env, &info.name, Some(keycoltype), keycoltype, &cands)
                }).is_ok_and(|resolved| resolved.oid == *op);
                if visible {
                    buf.push_str(&info.name);
                } else {
                    let ns = quote_identifier(&namespace_name(env, info.namespace)?)?;
                    buf.push_str(&format!("OPERATOR({ns}.{})", info.name));
                }
            }
        }
    }

    if !attrs_only {
        buf.push(')');
        if idx.nulls_not_distinct {
            buf.push_str(" NULLS NOT DISTINCT");
        }
        if let Some(o) = flatten_reloptions(&idx.options)? {
            buf.push_str(" WITH (");
            buf.push_str(&o);
            buf.push(')');
        }
        if let Some(p) = &idx.predicate {
            let text = case_layout(&env.print_stored(TextOwner::Relation(idx.table), p, PrintStyle::new(pretty))?);
            if exclusion_ops.is_some() {
                buf.push_str(&format!(" WHERE ({text})"));
            } else {
                buf.push_str(&format!(" WHERE {text}"));
            }
        }
    }
    Ok(buf)
}

/// `pg_get_indexdef` (module docs). `Ok(None)` for an unknown OID.
// CONTRACT
pub fn indexdef(env: &CatalogEnv, index: Oid, column: Option<usize>, pretty: bool) -> Result<Option<String>> {
    match env.snapshot().index(index).or_else(|| system_objects::index(index)) {
        Some(idx) => build_indexdef(env, idx, column.unwrap_or(0), pretty, None).map(Some),
        None => Ok(None),
    }
}

// ---------------------------------------------------------------- constraints

/// `pg_get_constraintdef`. `Ok(None)` for an unknown OID.
// CONTRACT
#[allow(unused_variables)]
pub fn constraintdef(env: &CatalogEnv, constraint: Oid, pretty: bool) -> Result<Option<String>> {
    let snap = env.snapshot();
    let Some(c) = snap.constraint(constraint).or_else(|| system_objects::system_constraint(constraint)) else {
        return Ok(None);
    };
    let mut buf = String::new();
    match c.kind {
        ConstraintKind::ForeignKey => {
            let fk = c
                .fk
                .as_ref()
                .ok_or_else(|| errors::cache_lookup_failed("foreign key constraint", c.oid))?;
            buf.push_str("FOREIGN KEY (");
            decompile_columns(env, c.table, &c.columns, c.period, &mut buf)?;
            buf.push_str(") REFERENCES ");
            buf.push_str(&env.qualified_class_name(fk.ref_table)?);
            buf.push('(');
            decompile_columns(env, fk.ref_table, &fk.ref_columns, c.period, &mut buf)?;
            buf.push(')');
            match fk.match_type {
                FkMatch::Full => buf.push_str(" MATCH FULL"),
                FkMatch::Partial => buf.push_str(" MATCH PARTIAL"),
                FkMatch::Simple => {}
            }
            if fk.on_update != FkAction::NoAction {
                buf.push_str(" ON UPDATE ");
                buf.push_str(fk.on_update.sql());
            }
            if fk.on_delete != FkAction::NoAction {
                buf.push_str(" ON DELETE ");
                buf.push_str(fk.on_delete.sql());
            }
            if !fk.delete_set_columns.is_empty() {
                buf.push_str(" (");
                decompile_columns(env, c.table, &fk.delete_set_columns, false, &mut buf)?;
                buf.push(')');
            }
        }
        ConstraintKind::PrimaryKey | ConstraintKind::Unique => {
            buf.push_str(if c.kind == ConstraintKind::PrimaryKey { "PRIMARY KEY " } else { "UNIQUE " });
            let idx = snap.index(c.index).or_else(|| system_objects::index(c.index)).ok_or_else(|| errors::cache_lookup_failed("index", c.index))?;
            if c.kind == ConstraintKind::Unique && idx.nulls_not_distinct {
                buf.push_str("NULLS NOT DISTINCT ");
            }
            buf.push('(');
            decompile_columns(env, c.table, &c.columns, false, &mut buf)?;
            if c.period {
                buf.push_str(" WITHOUT OVERLAPS");
            }
            buf.push(')');
            let keyatts = c.columns.len();
            if idx.keys.len() > keyatts {
                buf.push_str(" INCLUDE (");
                for (j, k) in idx.keys.iter().enumerate().skip(keyatts) {
                    let attnum = k.column.unwrap_or(0);
                    if j > keyatts {
                        buf.push_str(", ");
                    }
                    buf.push_str(&quote_identifier(&column_name(env, c.table, attnum)?)?);
                }
                buf.push(')');
            }
            // pg_get_constraintdef (fullCommand = false) never prints the index options/tablespace.
        }
        ConstraintKind::Check => {
            let e = c
                .check
                .as_ref()
                .ok_or_else(|| errors::cache_lookup_failed("check constraint", c.oid))?;
            buf.push_str("CHECK (");
            buf.push_str(&case_layout(&env.print_stored(c.text_owner(), e, PrintStyle::new(pretty))?));
            buf.push(')');
            if c.no_inherit {
                buf.push_str(" NO INHERIT");
            }
        }
        ConstraintKind::NotNull => {
            if c.table != 0 {
                let attnum = c
                    .columns
                    .first()
                    .copied()
                    .ok_or_else(|| errors::cache_lookup_failed("not-null constraint", c.oid))?;
                buf.push_str("NOT NULL ");
                buf.push_str(&quote_identifier(&column_name(env, c.table, attnum)?)?);
                if c.no_inherit {
                    buf.push_str(" NO INHERIT");
                }
            } else if c.domain != 0 {
                buf.push_str("NOT NULL");
            }
        }
        ConstraintKind::Trigger => buf.push_str("TRIGGER"),
        ConstraintKind::Exclusion => {
            let idx = snap.index(c.index).or_else(|| system_objects::index(c.index)).ok_or_else(|| errors::cache_lookup_failed("index", c.index))?;
            buf.push_str(&build_indexdef(env, idx, 0, pretty, Some(&c.exclusion_ops))?);
        }
    }
    if c.deferrable {
        buf.push_str(" DEFERRABLE");
    }
    if c.initially_deferred {
        buf.push_str(" INITIALLY DEFERRED");
    }
    if !c.enforced {
        buf.push_str(" NOT ENFORCED");
    } else if !c.validated {
        buf.push_str(" NOT VALID");
    }
    Ok(Some(buf))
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

/// `pg_get_triggerdef(oid)`.
pub fn triggerdef(env: &CatalogEnv, trigger: Oid, pretty: bool) -> Result<Option<String>> {
    let Some(t) = crate::ri_rows::any_trigger(env.snapshot(), trigger) else { return Ok(None) };
    let t = &t;
    let constraint = t.constraint != 0;
    let mut buf = format!(
        "CREATE {}TRIGGER {} {}",
        if constraint { "CONSTRAINT " } else { "" },
        quote_identifier(&t.name)?,
        t.timing.sql()
    );
    let mut events = t.events.clone();
    events.sort();
    for (i, e) in events.iter().enumerate() {
        buf.push_str(if i == 0 { " " } else { " OR " });
        buf.push_str(e.sql());
        if *e == TriggerEvent::Update && !t.columns.is_empty() {
            buf.push_str(" OF ");
            decompile_columns(env, t.relation, &t.columns, false, &mut buf)?;
        }
    }
    let on = if pretty { env.qualified_class_name(t.relation)? } else { qualified_relation_name(env, t.relation)? };
    buf.push_str(&format!(" ON {on} "));
    if constraint {
        if t.constraint_relation != 0 {
            buf.push_str(&format!("FROM {} ", env.qualified_class_name(t.constraint_relation)?));
        }
        buf.push_str(if t.deferrable { "DEFERRABLE INITIALLY " } else { "NOT DEFERRABLE INITIALLY " });
        buf.push_str(if t.initially_deferred { "DEFERRED " } else { "IMMEDIATE " });
    }
    if t.old_table.is_some() || t.new_table.is_some() {
        buf.push_str("REFERENCING ");
        for (what, name) in [("OLD", &t.old_table), ("NEW", &t.new_table)] {
            if let Some(name) = name {
                buf.push_str(&format!("{what} TABLE AS {} ", quote_identifier(name)?));
            }
        }
    }
    buf.push_str(if t.row { "FOR EACH ROW " } else { "FOR EACH STATEMENT " });
    if let Some(w) = &t.when {
        let text = env.print_stored(TextOwner::Trigger(t.relation), w, PrintStyle::new(pretty))?;
        buf.push_str(&format!("WHEN ({text}) "));
    }
    buf.push_str(&trigger_action_statement(env, t)?);
    Ok(Some(buf))
}

/// The execution clause of a trigger definition, also exposed by information_schema.triggers.
pub(crate) fn trigger_action_statement(env: &CatalogEnv, t: &crate::model::object::Trigger) -> Result<String> {
    let mut buf = format!("EXECUTE FUNCTION {}(", function_name(env, t.function)?);
    for (i, a) in t.args.iter().enumerate() {
        if i > 0 {
            buf.push_str(", ");
        }
        simple_quote_literal(&mut buf, a);
    }
    buf.push(')');
    Ok(buf)
}

/// `pg_get_viewdef(oid)`.
// CONTRACT
#[allow(unused_variables)]
pub fn viewdef(env: &CatalogEnv, rel: Oid, style: PrintStyle) -> Result<Option<String>> {
    let snap = env.snapshot();
    if let Some(r) = snap.relation(rel) {
        if let Some(v) = &r.view {
            return env.print_stored(TextOwner::View(rel), &v.query, style).map(|text| Some(text.into_owned()));
        }
        if let Some(def) = builtin::system_view_def(rel) {
            return Ok(Some(def.to_string()));
        }
        return Err(errors::not_a(&r.name, "view"));
    }
    match snap.class_identity(rel) {
        Some((_, name, _)) => Err(errors::not_a(name, "view")),
        None => Ok(None),
    }
}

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
        if print_defaults && isinput {
            if let Some(d) = &a.default {
                buf.push_str(" DEFAULT ");
                buf.push_str(d);
            }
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
            if f.language == builtin::LANG_C {
                if let Some(module) = f.probin.clone().or_else(|| crate::ddl::contrib::module_of(&f.body)) {
                    buf.push_str(&format!("'{}', ", module.replace('\'', "''")));
                }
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

/// Index access method name (`btree`) and key/option text helpers are shared with the virtual
/// `pg_indexes` view: the `indexdef` text for an `Index` value that is not (yet) in the snapshot
/// (used by `diff.rs` and tests).
// CONTRACT
pub fn indexdef_for(env: &CatalogEnv, index: &Index) -> Result<String> {
    build_indexdef(env, index, 0, false, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A printer of a session that cannot bind what is stored.
    #[derive(Debug)]
    struct Unbound;

    impl crate::printer::DefinitionPrinter for Unbound {
        fn print(&self, _: &CatalogEnv, _: TextOwner<'_>, _: &StoredExpr, _: PrintStyle) -> Result<String> {
            Err(PgError::internal("does not bind"))
        }
        fn restyle(&self, _: &CatalogEnv, _: Oid, _: &str, _: PrintStyle) -> Result<String> {
            Err(PgError::internal("does not bind"))
        }
        fn print_rule(&self, _: &CatalogEnv, _: Oid, _: &crate::model::Rule, _: PrintStyle) -> Result<crate::model::Rule> {
            Err(PgError::internal("does not bind"))
        }
    }

    /// PG: f(x integer DEFAULT 1) has identity arguments `x integer` and result `integer`.
    #[test]
    fn signatures_without_defaults_do_not_print_them() -> Result<()> {
        let oid: Oid = 16384;
        let function: Function = serde_json::from_value(serde_json::json!({
            "oid": oid, "name": "f", "namespace": 2200, "owner": 10, "kind": FuncKind::Function, "language": 14,
            "args": [FuncArg { name: "x".into(), type_oid: 23, mode: ArgMode::In,
                default: Some(StoredExpr { sql: "pg_catalog.abs(1)".into(), ..StoredExpr::default() }) }],
            "ret": 23, "retset": false, "volatility": crate::model::FuncVolatility::Volatile, "strict": false,
            "cost": 100.0, "rows": 0.0, "body": "SELECT x",
        }))
        .map_err(|e| PgError::internal(e.to_string()))?;
        let mut data = crate::data::CatalogData::default();
        data.functions.insert(oid, function.into());
        let snap = crate::snapshot::CatalogSnapshot::from_parts(Default::default(), data, Default::default());
        let env = CatalogEnv::new(snap, &Default::default(), 10)?.with_printer(Arc::new(Unbound));
        assert_eq!(function_identity_arguments(&env, oid)?.as_deref(), Some("x integer"));
        assert_eq!(function_result(&env, oid)?.as_deref(), Some("integer"));
        assert!(function_arguments(&env, oid).is_err());
        Ok(())
    }

    #[test]
    fn index_expr_key_text_wraps_non_function_expressions() {
        assert_eq!(index_expr_key_text("lower(name)"), "lower(name)");
        assert_eq!(index_expr_key_text("1"), "(1)");
        assert_eq!(index_expr_key_text("f1 || f2"), "(f1 || f2)");
        assert_eq!(index_expr_key_text("now()::text"), "(now()::text)");
        assert_eq!(index_expr_detail_text("(f1 || f2)"), "(f1 || f2)");
        assert_eq!(index_expr_detail_text("(a) || (b)"), "((a) || (b))");
        // The pretty text of a cast of a column has no parentheses around the column (PG regress constraints).
        assert_eq!(index_expr_detail_text("c2::circle"), "(c2::circle)");
    }

    #[test]
    fn routine_body_parameter_names() -> Result<()> {
        let shown = restore_param_names("fn", &["a", ""], "SELECT $1, $01, $2, '$1''$1', E'\\'$1', \"$1\"")?;
        assert_eq!(shown, "SELECT a, fn.a, $2, '$1''$1', E'\\'$1', \"$1\"");
        Ok(())
    }

    #[test]
    fn function_detection() {
        assert!(looks_like_function("lower(b)"));
        assert!(looks_like_function("pg_catalog.lower(b)"));
        assert!(looks_like_function("coalesce(a, ')')"));
        assert!(!looks_like_function("(a + 1)"));
        assert!(!looks_like_function("lower(a) || lower(b)"));
        assert!(!looks_like_function("lower(a)::text"));
        assert!(!looks_like_function("a"));
    }

    #[test]
    fn printf_g() {
        assert_eq!(fmt_g(100.0), "100");
        assert_eq!(fmt_g(0.5), "0.5");
        assert_eq!(fmt_g(1000000.0), "1e+06");
        assert_eq!(fmt_g(123456.0), "123456");
        assert_eq!(fmt_g(0.0001), "0.0001");
        assert_eq!(fmt_g(0.00001), "1e-05");
        assert_eq!(fmt_g(2.5), "2.5");
    }

    #[test]
    fn reloptions_and_literals() {
        let o = vec!["fillfactor=50".to_string(), "deduplicate_items=off".to_string()];
        assert_eq!(flatten_reloptions(&o).unwrap().unwrap(), "fillfactor='50', deduplicate_items='off'");
        assert!(flatten_reloptions(&[]).unwrap().is_none());
        let mut s = String::new();
        simple_quote_literal(&mut s, "a'b\\c");
        assert_eq!(s, "'a''b\\c'");
    }

    #[test]
    fn splitting() {
        assert_eq!(split_top_level("1, 'a,b', f(1,2)"), vec!["1", "'a,b'", "f(1,2)"]);
        assert!(split_top_level("").is_empty());
        assert_eq!(split_guc_list("public, \"My Schema\"").unwrap(), vec!["public", "My Schema"]);
        assert_eq!(split_guc_list("a").unwrap(), vec!["a"]);
        assert!(split_guc_list("\"a").is_none());
    }

    #[test]
    fn default_opclasses() {
        let env = CatalogEnv::with_default_path(crate::snapshot::CatalogSnapshot::builtin_only().unwrap());
        // int4_ops (1978) is the default btree class for integer; text_pattern_ops is not for text.
        assert_eq!(index_am::default_opclass(&env, 23, IndexMethod::Btree), Some(1978));
        assert_eq!(
            index_am::default_opclass(&env, 1043, IndexMethod::Btree),
            index_am::default_opclass(&env, 25, IndexMethod::Btree)
        );
        let mut s = String::new();
        append_opclass(&env, 1978, 23, IndexMethod::Btree.am_oid(), &mut s).unwrap();
        assert_eq!(s, "");
    }

    #[test]
    fn function_definition_text() {
        let mut data = crate::data::CatalogData::default();
        data.insert(CatalogObject::Namespace(Namespace { oid: 50000, name: "zz_cat".into(), owner: 10, acl: None }));
        data.insert(CatalogObject::Function(Function {
            probin: None,
            oid: 50001,
            name: "f".into(),
            namespace: 50000,
            owner: 10,
            kind: FuncKind::Function,
            language: builtin::LANG_SQL,
            args: vec![FuncArg { name: "a".into(), type_oid: 23, mode: ArgMode::In, default: None }],
            ret: 23,
            retset: false,
            volatility: FuncVolatility::Volatile,
            strict: false,
            security_definer: false,
            leakproof: false,
            parallel: b'u',
            cost: 100.0,
            rows: 0.0,
            body: "select a".into(),
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
            support: 0,
        }));
        data.insert(CatalogObject::Function(Function {
            probin: None,
            oid: 50002,
            name: "pr".into(),
            namespace: 50000,
            owner: 10,
            kind: FuncKind::Procedure,
            language: builtin::LANG_SQL,
            args: vec![FuncArg { name: "x".into(), type_oid: 23, mode: ArgMode::In, default: None }],
            ret: 2278,
            retset: false,
            volatility: FuncVolatility::Volatile,
            strict: false,
            security_definer: false,
            leakproof: false,
            parallel: b'u',
            cost: 100.0,
            rows: 0.0,
            body: "select 1".into(),
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
            support: 0,
        }));
        let snap = crate::snapshot::CatalogSnapshot::build(crate::persist::CatalogVersion::ZERO, data).unwrap();
        let env = CatalogEnv::with_default_path(snap);
        assert_eq!(
            functiondef(&env, 50001).unwrap().unwrap(),
            "CREATE OR REPLACE FUNCTION zz_cat.f(a integer)\n RETURNS integer\n LANGUAGE sql\nAS $function$select a$function$\n"
        );
        assert_eq!(
            functiondef(&env, 50002).unwrap().unwrap(),
            "CREATE OR REPLACE PROCEDURE zz_cat.pr(IN x integer)\n LANGUAGE sql\nAS $procedure$select 1$procedure$\n"
        );
        assert_eq!(function_result(&env, 50002).unwrap(), None);
        assert_eq!(function_result(&env, 50001).unwrap().as_deref(), Some("integer"));
        assert_eq!(function_arguments(&env, 50001).unwrap().as_deref(), Some("a integer"));
        assert_eq!(functiondef(&env, 99999999).unwrap(), None);
    }

    #[test]
    fn triggerdef_orders_events_and_qualifies_names_like_postgres() {
        use crate::model::object::{Trigger, TriggerEvent};
        let mut data = crate::data::CatalogData::default();
        data.insert(CatalogObject::Namespace(Namespace { oid: 2200, name: "public".into(), owner: 6171, acl: None }));
        data.insert(CatalogObject::Namespace(Namespace { oid: 50000, name: "zz_cat".into(), owner: 10, acl: None }));
        // Table `zz_cat.t` is outside the search path, so its name is qualified; trigger function `public.f`.
        data.insert(CatalogObject::Relation(relation_fixture(50010, "t", 50000)));
        data.insert(CatalogObject::Function(trigger_fn_fixture(50020)));
        let trigger = Trigger {
            oid: 50030,
            relation: 50010,
            function: 50020,
            name: "Tg 2".into(),
            events: vec![TriggerEvent::Update, TriggerEvent::Insert],
            timing: crate::model::object::TriggerTiming::Before,
            row: true,
            columns: Vec::new(),
            args: Vec::new(),
            when: None,
            old_table: None,
            new_table: None,
            constraint: 0,
            constraint_relation: 0,
            enabled: Default::default(),
            parent: 0,
            deferrable: false,
            initially_deferred: false,
        };
        data.insert(CatalogObject::Trigger(trigger.clone()));
        data.insert(CatalogObject::Relation(relation_fixture(50011, "visible", 2200)));
        data.insert(CatalogObject::Trigger(Trigger {
            oid: 50031,
            relation: 50011,
            name: "tg".into(),
            events: vec![TriggerEvent::Insert],
            ..trigger
        }));
        let snap = crate::snapshot::CatalogSnapshot::build(crate::persist::CatalogVersion::ZERO, data).unwrap();
        let env = CatalogEnv::with_default_path(snap);
        assert_eq!(
            triggerdef(&env, 50030, false).unwrap().as_deref(),
            Some("CREATE TRIGGER \"Tg 2\" BEFORE INSERT OR UPDATE ON zz_cat.t FOR EACH ROW EXECUTE FUNCTION f()")
        );
        assert_eq!(triggerdef(&env, 50030, true).unwrap(), triggerdef(&env, 50030, false).unwrap());
        assert_eq!(triggerdef(&env, 50031, true).unwrap().as_deref(),
            Some("CREATE TRIGGER tg BEFORE INSERT ON visible FOR EACH ROW EXECUTE FUNCTION f()"));
        assert_eq!(triggerdef(&env, 50031, false).unwrap().as_deref(),
            Some("CREATE TRIGGER tg BEFORE INSERT ON public.visible FOR EACH ROW EXECUTE FUNCTION f()"));
        assert_eq!(triggerdef(&env, 99999999, false).unwrap(), None);
    }

    fn relation_fixture(oid: Oid, name: &str, namespace: Oid) -> Relation {
        Relation { filenode: 0,
            tablespace: 0,
            detach_pending: false, had_subclass: false, had_index: false, had_trigger: false, system_acls: Vec::new(),
            oid,
            name: name.into(),
            namespace,
            kind: RelKind::Table,
            owner: 10,
            persistence: Persistence::Permanent,
            on_commit: Default::default(),
            columns: Vec::new(),
            rowtype: oid + 1,
            array_type: 0,
            array_type_name: None,
            options: vec![],
            acl: None,
            replica_identity: ReplicaIdentity::Default,
            of_type: None,
            access_method: 0,
            row_security: false,
            force_row_security: false,
            toast: None,
            policies: Vec::new(),
            rules: Vec::new(),
            foreign: None,
            view: None,
            partition_key: None,
            partition_of: None,
            inherits: vec![],
        }
    }

    fn trigger_fn_fixture(oid: Oid) -> Function {
        Function {
            probin: None,
            oid,
            name: "f".into(),
            namespace: 2200,
            owner: 10,
            kind: FuncKind::Function,
            language: builtin::LANG_SQL,
            args: Vec::new(),
            ret: pgarbor_types::oids::TRIGGER,
            retset: false,
            volatility: FuncVolatility::Volatile,
            strict: false,
            security_definer: false,
            leakproof: false,
            parallel: b'u',
            cost: 100.0,
            rows: 0.0,
            body: "begin return new; end".into(),
            sql_body: None,
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
            support: 0,
            extensions: Vec::new(),
        }
    }
}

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
