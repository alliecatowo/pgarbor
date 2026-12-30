use crate::builtin;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::printer::{PrintStyle, TextOwner};
use crate::system_objects;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::TypeEnv;

use super::{
    append_opclass, append_opclass_options, collation_name, column_name, decompile_columns,
    flatten_reloptions, function_name, index_expr_key_text, namespace_name,
    qualified_relation_name, simple_quote_literal,
};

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

    if exclusion_ops.is_some() {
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


/// Index access method name (`btree`) and key/option text helpers are shared with the virtual
/// `pg_indexes` view: the `indexdef` text for an `Index` value that is not (yet) in the snapshot
/// (used by `diff.rs` and tests).
// CONTRACT
pub fn indexdef_for(env: &CatalogEnv, index: &Index) -> Result<String> {
    build_indexdef(env, index, 0, false, None)
}
