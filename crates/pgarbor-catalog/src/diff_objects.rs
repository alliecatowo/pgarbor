//! Split from `diff.rs`.

use super::*;

// ----------------------------------------------------------------------------- types

fn type_word(t: &TypeObj) -> &'static str {
    if t.is_domain() {
        "domain"
    } else {
        "type"
    }
}

fn type_kind_word(t: &TypeObj) -> &'static str {
    if t.is_domain() {
        "domain"
    } else {
        "enum"
    }
}

/// Domain CHECK constraints by name (NOT NULL is the domain's `not_null` flag).
fn named_checks(list: Vec<&Constraint>) -> BTreeMap<&str, &Constraint> {
    list.into_iter().filter(|c| c.kind != ConstraintKind::NotNull).map(|c| (c.name.as_str(), c)).collect()
}

fn domain_check_changes(sa: Side, da: Oid, sb: Side, db: Oid, d: &mut Vec<String>) {
    let ca = named_checks(sa.snap.domain_constraints(da));
    let cb = named_checks(sb.snap.domain_constraints(db));
    for (name, x) in &ca {
        match cb.get(name) {
            None => d.push(format!("check {name} removed")),
            Some(y) => change(d, &format!("check {name}"), expr_text(x.check.as_ref()), expr_text(y.check.as_ref())),
        }
    }
    for name in cb.keys() {
        if !ca.contains_key(name) {
            d.push(format!("check {name} added"));
        }
    }
}

pub(super) fn diff_types(sa: Side, sb: Side, out: &mut Vec<Entry>) -> Result<()> {
    let ma = type_map(sa);
    let mb = type_map(sb);
    for (key, ta) in &ma {
        let tb = match mb.get(key) {
            Some(t) => *t,
            None => {
                emit(out, ChangeKind::Removed, type_word(ta), qualify(&key.0, &key.1), Vec::new(), ObjectAddress::type_(ta.oid));
                continue;
            }
        };
        let mut d = Vec::new();
        change(&mut d, "kind", type_kind_word(ta), type_kind_word(tb));
        owner_change(&mut d, sa, ta.owner, sb, tb.owner);
        change(&mut d, "acl", acl_text(sa.snap, ta.acl.as_ref()), acl_text(sb.snap, tb.acl.as_ref()));
        let ca = comment_at(sa, class_oid::PG_TYPE, ta.oid, 0);
        let cb = comment_at(sb, class_oid::PG_TYPE, tb.oid, 0);
        comment_change(&mut d, ca.as_deref(), cb.as_deref());
        match (&ta.def, &tb.def) {
            (TypeDef::Enum { labels: la }, TypeDef::Enum { labels: lb }) => {
                let na: Vec<String> = la.iter().map(|l| l.label.clone()).collect();
                let nb: Vec<String> = lb.iter().map(|l| l.label.clone()).collect();
                change(&mut d, "labels", paren_text(&na), paren_text(&nb));
            }
            (
                TypeDef::Domain { base: ba, not_null: nn_a, default: da, .. },
                TypeDef::Domain { base: bb, not_null: nn_b, default: db, .. },
            ) => {
                let xa = format_type(sa.env, ba.oid, ba.typmod)?;
                let xb = format_type(sb.env, bb.oid, bb.typmod)?;
                change(&mut d, "base type", xa, xb);
                flag(&mut d, "NOT NULL", *nn_a, *nn_b);
                change(&mut d, "default", expr_text(da.as_ref()), expr_text(db.as_ref()));
                domain_check_changes(sa, ta.oid, sb, tb.oid, &mut d);
            }
            _ => {}
        }
        emit_modified(out, type_word(tb), qualify(&key.0, &key.1), d, ObjectAddress::type_(tb.oid));
    }
    for (key, tb) in &mb {
        if !ma.contains_key(key) {
            emit(out, ChangeKind::Added, type_word(tb), qualify(&key.0, &key.1), Vec::new(), ObjectAddress::type_(tb.oid));
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------------- sequences

fn owned_by_text(s: Side, owned: Option<(Oid, i16)>) -> String {
    match owned {
        None => "(none)".to_string(),
        Some((table, attnum)) => format!("{}.{}", rel_qname(s, table), column_name(s, table, attnum)),
    }
}

pub(super) fn diff_sequences(sa: Side, sb: Side, out: &mut Vec<Entry>) -> Result<()> {
    let ma = seq_map(sa);
    let mb = seq_map(sb);
    for (key, x) in &ma {
        let y = match mb.get(key) {
            Some(q) => *q,
            None => {
                emit(out, ChangeKind::Removed, "sequence", qualify(&key.0, &key.1), Vec::new(), ObjectAddress::relation(x.oid));
                continue;
            }
        };
        let mut d = Vec::new();
        owner_change(&mut d, sa, x.owner, sb, y.owner);
        change(&mut d, "acl", acl_text(sa.snap, x.acl.as_ref()), acl_text(sb.snap, y.acl.as_ref()));
        change(&mut d, "persistence", persistence_word(x.persistence), persistence_word(y.persistence));
        let ta = format_type(sa.env, x.type_oid, -1)?;
        let tb = format_type(sb.env, y.type_oid, -1)?;
        change(&mut d, "data type", ta, tb);
        change(&mut d, "start", x.start, y.start);
        change(&mut d, "increment", x.increment, y.increment);
        change(&mut d, "minimum value", x.min, y.min);
        change(&mut d, "maximum value", x.max, y.max);
        change(&mut d, "cache", x.cache, y.cache);
        flag(&mut d, "CYCLE", x.cycle, y.cycle);
        flag(&mut d, "identity", x.identity, y.identity);
        change(&mut d, "owned by", owned_by_text(sa, x.owned_by), owned_by_text(sb, y.owned_by));
        let ca = comment_at(sa, class_oid::PG_CLASS, x.oid, 0);
        let cb = comment_at(sb, class_oid::PG_CLASS, y.oid, 0);
        comment_change(&mut d, ca.as_deref(), cb.as_deref());
        emit_modified(out, "sequence", qualify(&key.0, &key.1), d, ObjectAddress::relation(y.oid));
    }
    for (key, y) in &mb {
        if !ma.contains_key(key) {
            emit(out, ChangeKind::Added, "sequence", qualify(&key.0, &key.1), Vec::new(), ObjectAddress::relation(y.oid));
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------------- relations and columns

/// Comparison of one column present in both relations.
fn column_details(sa: Side, x: &Column, sb: Side, y: &Column) -> Result<Vec<String>> {
    let mut d = Vec::new();
    let tx = format_type(sa.env, x.type_id.oid, x.type_id.typmod)?;
    let ty = format_type(sb.env, y.type_id.oid, y.type_id.typmod)?;
    change(&mut d, "type", tx, ty);
    flag(&mut d, "NOT NULL", x.not_null, y.not_null);
    change(&mut d, "default", expr_text(x.default.as_ref().map(|c| &c.expr)), expr_text(y.default.as_ref().map(|c| &c.expr)));
    change(&mut d, "identity", identity_word(x.identity.as_ref().map(|i| i.kind)), identity_word(y.identity.as_ref().map(|i| i.kind)));
    change(&mut d, "generated", generated_word(x.generated), generated_word(y.generated));
    change(&mut d, "collation", collation_name(sa.env, x.collation), collation_name(sb.env, y.collation));
    Ok(d)
}

fn identity_word(kind: Option<IdentityKind>) -> &'static str {
    match kind {
        None => "(none)",
        Some(IdentityKind::Always) => "always",
        Some(IdentityKind::ByDefault) => "by default",
    }
}

fn generated_word(kind: Option<GeneratedKind>) -> &'static str {
    match kind {
        None => "(none)",
        Some(GeneratedKind::Stored) => "stored",
        Some(GeneratedKind::Virtual) => "virtual",
    }
}

pub(super) fn diff_relations(sa: Side, sb: Side, out: &mut Vec<Entry>) -> Result<()> {
    let ma = rel_map(sa);
    let mb = rel_map(sb);
    for (key, ra) in &ma {
        let rb = match mb.get(key) {
            Some(r) => *r,
            None => {
                emit(out, ChangeKind::Removed, relation_word(ra.kind), qualify(&key.0, &key.1), Vec::new(), ObjectAddress::relation(ra.oid));
                continue;
            }
        };
        let qname = qualify(&key.0, &key.1);
        let mut d = Vec::new();
        change(&mut d, "kind", ra.kind.description_word(), rb.kind.description_word());
        change(&mut d, "persistence", persistence_word(ra.persistence), persistence_word(rb.persistence));
        owner_change(&mut d, sa, ra.owner, sb, rb.owner);
        change(&mut d, "options", list_text(&ra.options), list_text(&rb.options));
        change(&mut d, "tablespace", tablespace_text(sa, ra.tablespace), tablespace_text(sb, rb.tablespace));
        if let (Some(fa), Some(fb)) = (&ra.foreign, &rb.foreign) {
            let server = |s: Side, f: &ForeignTable| s.snap.foreign_server(f.server).map(|x| x.name.clone()).unwrap_or_default();
            change(&mut d, "server", server(sa, fa), server(sb, fb));
            let texts = |options: &GenericOptions| list_text(&crate::ddl::foreign::option_texts(options));
            change(&mut d, "foreign options", texts(&fa.options), texts(&fb.options));
            let columns = |r: &Relation, f: &ForeignTable| -> BTreeMap<String, GenericOptions> {
                let live = r.columns.iter().filter(|c| !c.dropped);
                live.filter_map(|c| f.columns.get(&c.attnum).map(|o| (c.name.clone(), o.clone()))).collect()
            };
            if columns(ra, fa) != columns(rb, fb) {
                d.push("column options changed".to_string());
            }
        }
        if let (Some(va), Some(vb)) = (&ra.view, &rb.view)
            && va.query.sql != vb.query.sql {
                d.push("query changed".to_string());
            }
        change(&mut d, "acl", acl_text(sa.snap, ra.acl.as_ref()), acl_text(sb.snap, rb.acl.as_ref()));
        let ca = comment_at(sa, class_oid::PG_CLASS, ra.oid, 0);
        let cb = comment_at(sb, class_oid::PG_CLASS, rb.oid, 0);
        comment_change(&mut d, ca.as_deref(), cb.as_deref());

        let cols_a: BTreeMap<&str, &Column> = ra.columns.iter().filter(|c| !c.dropped).map(|c| (c.name.as_str(), c)).collect();
        let cols_b: BTreeMap<&str, &Column> = rb.columns.iter().filter(|c| !c.dropped).map(|c| (c.name.as_str(), c)).collect();
        for (name, x) in &cols_a {
            match cols_b.get(name) {
                None => {
                    d.push(format!("column {name} removed"));
                    emit(out, ChangeKind::Removed, "column", format!("{qname}.{name}"), Vec::new(), ObjectAddress::column(ra.oid, x.attnum));
                }
                Some(y) => {
                    let mut cd = column_details(sa, x, sb, y)?;
                    let cca = comment_at(sa, class_oid::PG_CLASS, ra.oid, x.attnum as i32);
                    let ccb = comment_at(sb, class_oid::PG_CLASS, rb.oid, y.attnum as i32);
                    comment_change(&mut cd, cca.as_deref(), ccb.as_deref());
                    emit_modified(out, "column", format!("{qname}.{name}"), cd, ObjectAddress::column(rb.oid, y.attnum));
                }
            }
        }
        for (name, y) in &cols_b {
            if !cols_a.contains_key(name) {
                d.push(format!("column {name} added"));
                emit(out, ChangeKind::Added, "column", format!("{qname}.{name}"), Vec::new(), ObjectAddress::column(rb.oid, y.attnum));
            }
        }
        emit_modified(out, relation_word(rb.kind), qname, d, ObjectAddress::relation(rb.oid));
    }
    for (key, rb) in &mb {
        if !ma.contains_key(key) {
            emit(out, ChangeKind::Added, relation_word(rb.kind), qualify(&key.0, &key.1), Vec::new(), ObjectAddress::relation(rb.oid));
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------------- indexes

fn parallel_word(p: u8) -> &'static str {
    match p {
        b's' => "safe",
        b'r' => "restricted",
        _ => "unsafe",
    }
}

/// One index key as text: expression text or column name, then DESC / NULLS per PG defaults.
fn index_key_text(s: Side, table: Oid, k: &IndexKey) -> String {
    let mut text = match (&k.expr, k.column) {
        (Some(e), _) => e.sql.clone(),
        (None, Some(col)) => column_name(s, table, col),
        (None, None) => k.name.clone(),
    };
    if k.descending {
        text.push_str(" DESC");
        if !k.nulls_first {
            text.push_str(" NULLS LAST");
        }
    } else if k.nulls_first {
        text.push_str(" NULLS FIRST");
    }
    text
}

/// `(key, key) INCLUDE (col)` text of an index.
fn index_keys_text(s: Side, idx: &Index) -> String {
    let texts: Vec<String> = idx.keys.iter().map(|k| index_key_text(s, idx.table, k)).collect();
    let n = (idx.n_key_columns as usize).min(texts.len());
    let (keys, include) = texts.split_at(n);
    let mut out = format!("({})", keys.join(", "));
    if !include.is_empty() {
        out.push_str(&format!(" INCLUDE ({})", include.join(", ")));
    }
    out
}

pub(super) fn diff_indexes(sa: Side, sb: Side, out: &mut Vec<Entry>) {
    let ia = idx_map(sa);
    let ib = idx_map(sb);
    let ra = rel_map(sa);
    let rb = rel_map(sb);
    for (key, x) in &ia {
        let qname = qualify(&key.0, &key.1);
        let y = match ib.get(key) {
            Some(i) => *i,
            None => {
                // Only report when the parent table exists on both sides (else it is a child of an
                // Added/Removed table).
                let parent_in_both = rel_key_of(sa, x.table).is_some_and(|k| rb.contains_key(&k));
                if parent_in_both {
                    emit(out, ChangeKind::Removed, "index", qname, Vec::new(), ObjectAddress::relation(x.oid));
                }
                continue;
            }
        };
        let mut d = Vec::new();
        change(&mut d, "table", rel_qname(sa, x.table), rel_qname(sb, y.table));
        change(&mut d, "method", x.method.name(), y.method.name());
        flag(&mut d, "UNIQUE", x.unique, y.unique);
        flag(&mut d, "NULLS NOT DISTINCT", x.nulls_not_distinct, y.nulls_not_distinct);
        change(&mut d, "keys", index_keys_text(sa, x), index_keys_text(sb, y));
        change(&mut d, "predicate", expr_text(x.predicate.as_ref()), expr_text(y.predicate.as_ref()));
        change(&mut d, "options", list_text(&x.options), list_text(&y.options));
        change(&mut d, "tablespace", tablespace_text(sa, x.tablespace), tablespace_text(sb, y.tablespace));
        let ca = comment_at(sa, class_oid::PG_CLASS, x.oid, 0);
        let cb = comment_at(sb, class_oid::PG_CLASS, y.oid, 0);
        comment_change(&mut d, ca.as_deref(), cb.as_deref());
        emit_modified(out, "index", qname, d, ObjectAddress::relation(y.oid));
    }
    for (key, y) in &ib {
        if !ia.contains_key(key) {
            let parent_in_both = rel_key_of(sb, y.table).is_some_and(|k| ra.contains_key(&k));
            if parent_in_both {
                emit(out, ChangeKind::Added, "index", qualify(&key.0, &key.1), Vec::new(), ObjectAddress::relation(y.oid));
            }
        }
    }
}

// ----------------------------------------------------------------------------- constraints

fn con_kind_word(kind: ConstraintKind) -> &'static str {
    match kind {
        ConstraintKind::Check => "check",
        ConstraintKind::ForeignKey => "foreign key",
        ConstraintKind::NotNull => "not null",
        ConstraintKind::PrimaryKey => "primary key",
        ConstraintKind::Unique => "unique",
        ConstraintKind::Trigger => "trigger",
        ConstraintKind::Exclusion => "exclusion",
    }
}

/// `table(col, ...)` text of a foreign key's referenced side, or `(none)`.
fn fk_target_text(s: Side, fk: Option<&ForeignKey>) -> String {
    match fk {
        None => "(none)".to_string(),
        Some(f) => format!("{}{}", rel_qname(s, f.ref_table), column_names(s, f.ref_table, &f.ref_columns)),
    }
}

fn fk_action_word(a: Option<FkAction>) -> &'static str {
    match a {
        None => "(none)",
        Some(a) => a.sql(),
    }
}

fn fk_match_word(m: Option<FkMatch>) -> &'static str {
    match m {
        None => "(none)",
        Some(m) => m.info_schema(),
    }
}

pub(super) fn diff_constraints(sa: Side, sb: Side, out: &mut Vec<Entry>) {
    let ca = con_map(sa);
    let cb = con_map(sb);
    let ra = rel_map(sa);
    let rb = rel_map(sb);
    for (key, x) in &ca {
        let qname = qualify3(key);
        let parent: RelKey = (key.0.clone(), key.1.clone());
        let y = match cb.get(key) {
            Some(c) => *c,
            None => {
                if rb.contains_key(&parent) {
                    emit(out, ChangeKind::Removed, "constraint", qname, Vec::new(), ObjectAddress::constraint(x.oid));
                }
                continue;
            }
        };
        let mut d = Vec::new();
        change(&mut d, "kind", con_kind_word(x.kind), con_kind_word(y.kind));
        change(&mut d, "columns", column_names(sa, x.table, &x.columns), column_names(sb, y.table, &y.columns));
        change(&mut d, "check", expr_text(x.check.as_ref()), expr_text(y.check.as_ref()));
        change(&mut d, "references", fk_target_text(sa, x.fk.as_ref()), fk_target_text(sb, y.fk.as_ref()));
        change(&mut d, "on update", fk_action_word(x.fk.as_ref().map(|f| f.on_update)), fk_action_word(y.fk.as_ref().map(|f| f.on_update)));
        change(&mut d, "on delete", fk_action_word(x.fk.as_ref().map(|f| f.on_delete)), fk_action_word(y.fk.as_ref().map(|f| f.on_delete)));
        change(&mut d, "match", fk_match_word(x.fk.as_ref().map(|f| f.match_type)), fk_match_word(y.fk.as_ref().map(|f| f.match_type)));
        flag(&mut d, "DEFERRABLE", x.deferrable, y.deferrable);
        flag(&mut d, "INITIALLY DEFERRED", x.initially_deferred, y.initially_deferred);
        let cmt_a = comment_at(sa, class_oid::PG_CONSTRAINT, x.oid, 0);
        let cmt_b = comment_at(sb, class_oid::PG_CONSTRAINT, y.oid, 0);
        comment_change(&mut d, cmt_a.as_deref(), cmt_b.as_deref());
        emit_modified(out, "constraint", qname, d, ObjectAddress::constraint(y.oid));
    }
    for (key, y) in &cb {
        if !ca.contains_key(key) {
            let parent: RelKey = (key.0.clone(), key.1.clone());
            if ra.contains_key(&parent) {
                emit(out, ChangeKind::Added, "constraint", qualify3(key), Vec::new(), ObjectAddress::constraint(y.oid));
            }
        }
    }
}

fn qualify3(key: &ConKey) -> String {
    format!("{}.{}.{}", key.0, key.1, key.2)
}

// ----------------------------------------------------------------------------- functions

fn func_kind_word(kind: FuncKind) -> &'static str {
    match kind {
        FuncKind::Function => "function",
        FuncKind::Aggregate => "aggregate",
        FuncKind::Window => "window",
        FuncKind::Procedure => "procedure",
    }
}

fn volatility_word(v: FuncVolatility) -> &'static str {
    match v {
        FuncVolatility::Immutable => "immutable",
        FuncVolatility::Stable => "stable",
        FuncVolatility::Volatile => "volatile",
    }
}

/// `(mode name type DEFAULT expr, ...)` of a function's full parameter list.
fn arg_list_text(s: Side, f: &Function) -> Result<String> {
    let mut parts: Vec<String> = Vec::with_capacity(f.args.len());
    for arg in &f.args {
        let mut p = String::new();
        p.push_str(match arg.mode {
            ArgMode::In => "",
            ArgMode::Out => "OUT ",
            ArgMode::InOut => "INOUT ",
            ArgMode::Variadic => "VARIADIC ",
            ArgMode::Table => "TABLE ",
        });
        if !arg.name.is_empty() {
            p.push_str(&arg.name);
            p.push(' ');
        }
        p.push_str(&format_type(s.env, arg.type_oid, -1)?);
        if let Some(def) = &arg.default {
            p.push_str(" DEFAULT ");
            p.push_str(&def.sql);
        }
        parts.push(p);
    }
    Ok(format!("({})", parts.join(", ")))
}

pub(super) fn diff_functions(sa: Side, sb: Side, out: &mut Vec<Entry>) -> Result<()> {
    let ma = fn_map(sa)?;
    let mb = fn_map(sb)?;
    for (key, x) in &ma {
        let qname = qualify(&key.0, &key.1);
        let y = match mb.get(key) {
            Some(f) => *f,
            None => {
                let word = if x.kind == FuncKind::Procedure { "procedure" } else { "function" };
                emit(out, ChangeKind::Removed, word, qname, Vec::new(), ObjectAddress::proc(x.oid));
                continue;
            }
        };
        let mut d = Vec::new();
        change(&mut d, "kind", func_kind_word(x.kind), func_kind_word(y.kind));
        owner_change(&mut d, sa, x.owner, sb, y.owner);
        change(&mut d, "language", language_name(sa.snap, x.language), language_name(sb.snap, y.language));
        change(&mut d, "arguments", arg_list_text(sa, x)?, arg_list_text(sb, y)?);
        change(&mut d, "returns", format_type(sa.env, x.ret, -1)?, format_type(sb.env, y.ret, -1)?);
        flag(&mut d, "SETOF", x.retset, y.retset);
        change(&mut d, "volatility", volatility_word(x.volatility), volatility_word(y.volatility));
        flag(&mut d, "STRICT", x.strict, y.strict);
        flag(&mut d, "SECURITY DEFINER", x.security_definer, y.security_definer);
        flag(&mut d, "LEAKPROOF", x.leakproof, y.leakproof);
        change(&mut d, "parallel", parallel_word(x.parallel), parallel_word(y.parallel));
        change(&mut d, "cost", x.cost, y.cost);
        change(&mut d, "rows", x.rows, y.rows);
        if x.body != y.body {
            d.push("body changed".to_string());
        }
        if expr_text(x.sql_body.as_ref()) != expr_text(y.sql_body.as_ref()) {
            d.push("sql body changed".to_string());
        }
        change(&mut d, "settings", list_text(&x.config), list_text(&y.config));
        change(&mut d, "acl", acl_text(sa.snap, x.acl.as_ref()), acl_text(sb.snap, y.acl.as_ref()));
        let ca = comment_at(sa, class_oid::PG_PROC, x.oid, 0);
        let cb = comment_at(sb, class_oid::PG_PROC, y.oid, 0);
        comment_change(&mut d, ca.as_deref(), cb.as_deref());
        let word = if y.kind == FuncKind::Procedure { "procedure" } else { "function" };
        emit_modified(out, word, qname, d, ObjectAddress::proc(y.oid));
    }
    for (key, y) in &mb {
        if !ma.contains_key(key) {
            let word = if y.kind == FuncKind::Procedure { "procedure" } else { "function" };
            emit(out, ChangeKind::Added, word, qualify(&key.0, &key.1), Vec::new(), ObjectAddress::proc(y.oid));
        }
    }
    Ok(())
}
