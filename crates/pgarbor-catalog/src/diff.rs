//! Schema diff between two catalog snapshots (branch compare / merge preview). Lease CAT-27.
//! This is a PGArbor feature, not a PG one: `pgarbor branch diff` and the embedded
//! `Database::diff_branch` call it with a base state (fork point, branch or snapshot) and a head.
//!
//! Matching is by NAME, not OID (OIDs are per-branch counters): objects are identified by
//! `(kind, schema name, object name[, parent])`:
//! schemas by name; relations/sequences/indexes by `(schema, name)`; columns by `(relation, name)`;
//! constraints by `(table, name)`; types by `(schema, name)`; functions by `(schema, name,
//! IN-arg types as type NAMES)`; roles by name.
//!
//! The result is a flat, deterministic list ordered by (kind rank, qualified name) where kind rank
//! follows creation order (schema, type, sequence, table, column, index, constraint, view, function,
//! role) so a consumer can print or replay it:
//! - `Added` / `Removed`: the object exists only in `b` / only in `a`;
//! - `Modified`: same identity in both with differences; `details` lists them in a stable order, e.g.
//!   `type integer -> bigint`, `NOT NULL added`, `default (none) -> 0`, `owner postgres -> app`,
//!   `renamed`-style changes are NOT detected (a rename is Removed + Added).
//!
//! Comparison inputs per kind: Relation (kind, persistence, owner, options, tablespace, view query text,
//! columns via the column rules, `acl`), Column (type + typmod via `format_type`, not-null, default
//! text, identity/generated kind, collation name), Constraint (kind, columns by NAME, check text,
//! fk target by name and actions, deferrability), Index (method, uniqueness, key texts, predicate,
//! options, tablespace), Sequence (all parameters), Type (enum labels in order / domain base+checks), Function
//! (everything but the OID), Role (attributes except password hash: only whether a password is set),
//! Schema (owner). Descriptions (comments) are compared as `comment` details.
//!
//! Implementation notes (CAT-27):
//! - Objects that exist only on one side are reported once. Their children (columns, indexes,
//!   constraints) are NOT listed separately when the parent table exists on one side only: replaying
//!   the parent's Added/Removed entry (CREATE/DROP TABLE) already creates or drops them.
//! - Column `NOT NULL` lives on the column (`attnotnull`); the implicit `pg_constraint` rows of kind
//!   'n' are therefore not reported as constraints.
//! - Expression texts (defaults, checks, predicates, view queries) are compared as stored; they are
//!   not re-deparsed here.
//! - Builtin objects are never part of `CatalogData`, so they are ignored by construction.
use crate::env::CatalogEnv;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, Result};
use pgarbor_types::names::format_type;
use std::collections::BTreeMap;

/// Kind of difference.
// CONTRACT
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Removed,
    Modified,
}

/// One difference.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SchemaChange {
    pub kind: ChangeKind,
    /// `schema`, `table`, `view`, `materialized view`, `sequence`, `index`, `column`, `constraint`,
    /// `type`, `domain`, `function`, `procedure`, `role` (words as `describe::type_description`).
    pub object_type: &'static str,
    /// Qualified identity: `public.t`, `public.t.col`, `public.t.t_pkey`, `public.f(integer)`.
    pub name: String,
    /// Human-readable details (module docs); empty for Added/Removed.
    pub details: Vec<String>,
    /// The address in snapshot `b` (Added/Modified) or `a` (Removed).
    pub address: ObjectAddress,
}

/// Differences turning snapshot `a` into snapshot `b` (module docs). Builtin objects are ignored.
// CONTRACT
pub fn diff_schemas(a: &CatalogSnapshot, b: &CatalogSnapshot) -> Result<Vec<SchemaChange>> {
    let env_a = CatalogEnv::with_default_path(a.clone());
    let env_b = CatalogEnv::with_default_path(b.clone());
    let sa = Side { snap: a, env: &env_a };
    let sb = Side { snap: b, env: &env_b };
    let mut out: Vec<Entry> = Vec::new();

    diff_namespaces(sa, sb, &mut out);
    diff_roles(sa, sb, &mut out);
    diff_types(sa, sb, &mut out)?;
    diff_sequences(sa, sb, &mut out)?;
    diff_relations(sa, sb, &mut out)?;
    diff_indexes(sa, sb, &mut out);
    diff_constraints(sa, sb, &mut out);
    diff_functions(sa, sb, &mut out)?;

    out.sort_by(|x, y| x.rank.cmp(&y.rank).then_with(|| x.change.name.cmp(&y.change.name)));
    Ok(out.into_iter().map(|e| e.change).collect())
}

/// One line per change (`+ table public.t`, `- column public.t.x`, `~ column public.t.y: type integer
/// -> bigint`) joined with `\n`; empty string when identical.
pub fn render_diff(changes: &[SchemaChange]) -> String {
    let mut out = Vec::with_capacity(changes.len());
    for c in changes {
        let sigil = match c.kind {
            ChangeKind::Added => '+',
            ChangeKind::Removed => '-',
            ChangeKind::Modified => '~',
        };
        let mut line = format!("{sigil} {} {}", c.object_type, c.name);
        if !c.details.is_empty() {
            line.push_str(": ");
            line.push_str(&c.details.join("; "));
        }
        out.push(line);
    }
    out.join("\n")
}

// ----------------------------------------------------------------------------- plumbing

/// One side of the comparison: the snapshot plus an environment for `format_type`.
#[derive(Clone, Copy)]
struct Side<'a> {
    snap: &'a CatalogSnapshot,
    env: &'a CatalogEnv,
}

/// A pending output entry; `rank` is the kind rank used for the final sort.
struct Entry {
    rank: u8,
    change: SchemaChange,
}

/// Relation identity: (schema name, relation name).
type RelKey = (String, String);

fn emit(
    out: &mut Vec<Entry>,
    kind: ChangeKind,
    object_type: &'static str,
    name: String,
    details: Vec<String>,
    address: ObjectAddress,
) {
    out.push(Entry { rank: rank_of(object_type), change: SchemaChange { kind, object_type, name, details, address } });
}

/// Emit a `Modified` entry only when there is at least one detail.
fn emit_modified(
    out: &mut Vec<Entry>,
    object_type: &'static str,
    name: String,
    details: Vec<String>,
    address: ObjectAddress,
) {
    if !details.is_empty() {
        emit(out, ChangeKind::Modified, object_type, name, details, address);
    }
}

/// Kind rank (creation order) used for the output sort.
fn rank_of(object_type: &str) -> u8 {
    match object_type {
        "schema" => 0,
        "type" | "domain" => 1,
        "sequence" => 2,
        "table" => 3,
        "column" => 4,
        "index" => 5,
        "constraint" => 6,
        "view" | "materialized view" => 7,
        "function" | "procedure" => 8,
        "role" => 9,
        _ => 10,
    }
}

fn qualify(schema: &str, name: &str) -> String {
    format!("{schema}.{name}")
}

fn ns_name(snap: &CatalogSnapshot, oid: Oid) -> String {
    match snap.namespace(oid) {
        Some(n) => n.name.clone(),
        None => format!("schema {oid}"),
    }
}

/// Role name, or PG's `unknown (OID=n)` for a missing role.
fn role_label(snap: &CatalogSnapshot, oid: Oid) -> String {
    match snap.role_name(oid) {
        Some(n) => n.to_string(),
        None => format!("unknown (OID={oid})"),
    }
}

/// Qualified relation name (`schema.name`), or `<oid n>` for an unknown relation.
fn rel_qname(s: Side, oid: Oid) -> String {
    match s.snap.relation(oid) {
        Some(r) => qualify(&ns_name(s.snap, r.namespace), &r.name),
        None => format!("<oid {oid}>"),
    }
}

/// Key of the relation `oid` in its own snapshot, if it is a user relation.
fn rel_key_of(s: Side, oid: Oid) -> Option<RelKey> {
    s.snap.relation(oid).map(|r| (ns_name(s.snap, r.namespace), r.name.clone()))
}

fn comment_at(s: Side, classoid: Oid, objoid: Oid, objsubid: i32) -> Option<String> {
    s.snap.description(&DescriptionKey { objoid, classoid, objsubid }).map(str::to_string)
}

/// Name of a column by attnum (the attnum itself when unknown).
fn column_name(s: Side, table: Oid, attnum: i16) -> String {
    match s.snap.relation(table).and_then(|r| r.column(attnum)) {
        Some(c) => c.name.clone(),
        None => attnum.to_string(),
    }
}

/// `(a, b)` list of column names for attnums of `table`.
fn column_names(s: Side, table: Oid, attnums: &[i16]) -> String {
    let names: Vec<String> = attnums.iter().map(|n| column_name(s, table, *n)).collect();
    paren_text(&names)
}

/// Generic change detail `what old -> new`, only when the values differ.
fn change<T: PartialEq + std::fmt::Display>(d: &mut Vec<String>, what: &str, a: T, b: T) {
    if a != b {
        d.push(format!("{what} {a} -> {b}"));
    }
}

/// `what added` / `what removed` for a flag, only when it differs.
fn flag(d: &mut Vec<String>, what: &str, a: bool, b: bool) {
    if a != b {
        d.push(if b { format!("{what} added") } else { format!("{what} removed") });
    }
}

/// Comment detail, only when the comment differs.
fn comment_change(d: &mut Vec<String>, a: Option<&str>, b: Option<&str>) {
    if a != b {
        d.push(format!("comment {} -> {}", quote_comment(a), quote_comment(b)));
    }
}

fn quote_comment(c: Option<&str>) -> String {
    match c {
        Some(s) => format!("'{}'", s.replace('\'', "''")),
        None => "(none)".to_string(),
    }
}

fn owner_change(d: &mut Vec<String>, sa: Side, oa: Oid, sb: Side, ob: Oid) {
    change(d, "owner", role_label(sa.snap, oa), role_label(sb.snap, ob));
}

/// `(none)` for an empty list, else `(a, b)`.
fn paren_text(items: &[String]) -> String {
    if items.is_empty() {
        "(none)".to_string()
    } else {
        format!("({})", items.join(", "))
    }
}

/// `(none)` for an empty list, else `a, b`.
fn list_text(items: &[String]) -> String {
    if items.is_empty() {
        "(none)".to_string()
    } else {
        items.join(", ")
    }
}

fn expr_text(e: Option<&StoredExpr>) -> String {
    match e {
        Some(e) => e.sql.clone(),
        None => "(none)".to_string(),
    }
}

/// PG `aclitem` role name quoting (`putid`): quoted unless all `[A-Za-z0-9_]`.
fn acl_role_text(name: &str) -> String {
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// ACL as text: `(default)` for NULL, `(none)` for an empty ACL, else `{grantee=privs/grantor,...}`.
fn acl_text(snap: &CatalogSnapshot, acl: Option<&Acl>) -> String {
    match acl {
        None => "(default)".to_string(),
        Some(items) if items.is_empty() => "(none)".to_string(),
        Some(items) => {
            let parts: Vec<String> = items
                .iter()
                .map(|i| i.to_text(&|o: Oid| acl_role_text(&role_label(snap, o))))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

/// The name of a relation's tablespace; `(default)` without one of its own.
fn tablespace_text(side: Side, oid: Oid) -> String {
    side.snap.tablespace(oid).map_or_else(|| "(default)".to_string(), |t| t.name.clone())
}

fn persistence_word(p: Persistence) -> &'static str {
    match p {
        Persistence::Permanent => "permanent",
        Persistence::Unlogged => "unlogged",
        Persistence::Temp => "temporary",
    }
}

fn relation_word(kind: RelKind) -> &'static str {
    match kind {
        RelKind::View => "view",
        RelKind::MatView => "materialized view",
        RelKind::ForeignTable => "foreign table",
        RelKind::CompositeType => "type",
        RelKind::Sequence => "sequence",
        RelKind::Index | RelKind::PartitionedIndex => "index",
        _ => "table",
    }
}

fn collation_name(env: &CatalogEnv, oid: Oid) -> String {
    match env.collation_info(oid) {
        Some(c) => c.name,
        None => oid.to_string(),
    }
}

fn language_name(snap: &CatalogSnapshot, oid: Oid) -> String {
    snap.language(oid).map_or_else(|| oid.to_string(), |l| l.name)
}

// ----------------------------------------------------------------------------- maps

fn ns_map(s: Side<'_>) -> BTreeMap<&str, &Namespace> {
    s.snap.data().namespaces.values().map(|n| (n.name.as_str(), n)).collect()
}

fn role_map(s: Side<'_>) -> BTreeMap<&str, &Role> {
    s.snap.data().roles.values().map(|r| (r.name.as_str(), r)).collect()
}

fn type_map(s: Side<'_>) -> BTreeMap<RelKey, &TypeObj> {
    s.snap
        .data()
        .types
        .values()
        .map(|t| ((ns_name(s.snap, t.namespace), t.name.clone()), t))
        .collect()
}

fn seq_map(s: Side<'_>) -> BTreeMap<RelKey, &Sequence> {
    s.snap
        .data()
        .sequences
        .values()
        .map(|q| ((ns_name(s.snap, q.namespace), q.name.clone()), q))
        .collect()
}

fn rel_map(s: Side<'_>) -> BTreeMap<RelKey, &Relation> {
    s.snap
        .data()
        .relations
        .values()
        .map(|r| ((ns_name(s.snap, r.namespace), r.name.clone()), r))
        .collect()
}

fn idx_map(s: Side<'_>) -> BTreeMap<RelKey, &Index> {
    s.snap
        .data()
        .indexes
        .values()
        .map(|i| ((ns_name(s.snap, i.namespace), i.name.clone()), i))
        .collect()
}

/// Table constraints (not NOT NULL, not domain constraints) keyed by (schema, table, name).
type ConKey = (String, String, String);

fn con_map(s: Side<'_>) -> BTreeMap<ConKey, &Constraint> {
    let mut m = BTreeMap::new();
    for c in s.snap.data().constraints.values() {
        if c.kind == ConstraintKind::NotNull || c.table == 0 {
            continue;
        }
        if let Some(r) = s.snap.relation(c.table) {
            m.insert((ns_name(s.snap, r.namespace), r.name.clone(), c.name.clone()), c);
        }
    }
    m
}

/// Function identity: (schema, `name(in-arg type names)`).
type FnKey = (String, String);

fn fn_map(s: Side<'_>) -> Result<BTreeMap<FnKey, &Function>> {
    let mut m = BTreeMap::new();
    for f in s.snap.data().functions.values() {
        let mut types: Vec<String> = Vec::new();
        for t in f.in_arg_types() {
            types.push(format_type(s.env, t, -1)?);
        }
        let sig = format!("{}({})", f.name, types.join(", "));
        m.entry((ns_name(s.snap, f.namespace), sig)).or_insert(f);
    }
    Ok(m)
}

// ----------------------------------------------------------------------------- schemas

fn diff_namespaces(sa: Side, sb: Side, out: &mut Vec<Entry>) {
    let ma = ns_map(sa);
    let mb = ns_map(sb);
    for (name, na) in &ma {
        let nb = match mb.get(name) {
            Some(n) => *n,
            None => {
                emit(out, ChangeKind::Removed, "schema", name.to_string(), Vec::new(), ObjectAddress::namespace(na.oid));
                continue;
            }
        };
        let mut d = Vec::new();
        owner_change(&mut d, sa, na.owner, sb, nb.owner);
        change(&mut d, "acl", acl_text(sa.snap, na.acl.as_ref()), acl_text(sb.snap, nb.acl.as_ref()));
        let ca = comment_at(sa, class_oid::PG_NAMESPACE, na.oid, 0);
        let cb = comment_at(sb, class_oid::PG_NAMESPACE, nb.oid, 0);
        comment_change(&mut d, ca.as_deref(), cb.as_deref());
        emit_modified(out, "schema", name.to_string(), d, ObjectAddress::namespace(nb.oid));
    }
    for (name, nb) in &mb {
        if !ma.contains_key(name) {
            emit(out, ChangeKind::Added, "schema", name.to_string(), Vec::new(), ObjectAddress::namespace(nb.oid));
        }
    }
}

// ----------------------------------------------------------------------------- roles

fn diff_roles(sa: Side, sb: Side, out: &mut Vec<Entry>) {
    let ma = role_map(sa);
    let mb = role_map(sb);
    for (name, ra) in &ma {
        let rb = match mb.get(name) {
            Some(r) => *r,
            None => {
                emit(out, ChangeKind::Removed, "role", name.to_string(), Vec::new(), ObjectAddress::new(ObjClass::Role, ra.oid));
                continue;
            }
        };
        let mut d = Vec::new();
        flag(&mut d, "SUPERUSER", ra.superuser, rb.superuser);
        flag(&mut d, "INHERIT", ra.inherit, rb.inherit);
        flag(&mut d, "CREATEROLE", ra.create_role, rb.create_role);
        flag(&mut d, "CREATEDB", ra.create_db, rb.create_db);
        flag(&mut d, "LOGIN", ra.can_login, rb.can_login);
        flag(&mut d, "REPLICATION", ra.replication, rb.replication);
        flag(&mut d, "BYPASSRLS", ra.bypass_rls, rb.bypass_rls);
        change(&mut d, "connection limit", ra.conn_limit, rb.conn_limit);
        // Only whether a password is set is compared, never the hash.
        flag(&mut d, "password", ra.password.is_some(), rb.password.is_some());
        if ra.valid_until != rb.valid_until {
            d.push("valid until changed".to_string());
        }
        change(&mut d, "settings", list_text(&ra.config), list_text(&rb.config));
        let ca = comment_at(sa, class_oid::PG_AUTHID, ra.oid, 0);
        let cb = comment_at(sb, class_oid::PG_AUTHID, rb.oid, 0);
        comment_change(&mut d, ca.as_deref(), cb.as_deref());
        emit_modified(out, "role", name.to_string(), d, ObjectAddress::new(ObjClass::Role, rb.oid));
    }
    for (name, rb) in &mb {
        if !ma.contains_key(name) {
            emit(out, ChangeKind::Added, "role", name.to_string(), Vec::new(), ObjectAddress::new(ObjClass::Role, rb.oid));
        }
    }
}

#[path = "diff_objects.rs"]
mod diff_objects;
use diff_objects::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::CatalogData;
    use crate::persist::CatalogVersion;
    use pgarbor_types::TypeId;

    const PUBLIC: Oid = 2200;

    fn snapshot(rels: Vec<Relation>) -> CatalogSnapshot {
        let mut data = CatalogData::default();
        data.insert(CatalogObject::Namespace(Namespace { oid: PUBLIC, name: "public".to_string(), owner: 6171, acl: None }));
        for r in rels {
            data.insert(CatalogObject::Relation(r));
        }
        CatalogSnapshot::build(CatalogVersion::ZERO, data).expect("build test snapshot")
    }

    fn col(attnum: i16, name: &str, t: TypeId) -> Column {
        Column::new(attnum, name, t, 100)
    }

    fn table(oid: Oid, name: &str, columns: Vec<Column>) -> Relation {
        Relation { filenode: 0,
            tablespace: 0,
            detach_pending: false, had_subclass: false, had_index: false, had_trigger: false, system_acls: Vec::new(),
            oid,
            name: name.to_string(),
            namespace: PUBLIC,
            kind: RelKind::Table,
            owner: 10,
            persistence: Persistence::Permanent,
            on_commit: Default::default(),
            columns,
            rowtype: oid + 1,
            array_type: oid + 2,
            array_type_name: None,
            options: Vec::new(),
            acl: None,
            replica_identity: ReplicaIdentity::Default,
            row_security: false,
            force_row_security: false,
            toast: None,
            policies: Vec::new(),
            rules: Vec::new(),
            foreign: None,
            view: None,
            partition_key: None,
            partition_of: None,
            of_type: None,
            access_method: 0,
            inherits: Vec::new(),
        }
    }

    #[test]
    fn identical_snapshots_have_no_changes() {
        let a = snapshot(vec![table(16384, "t", vec![col(1, "id", TypeId::INT4)])]);
        let b = snapshot(vec![table(16384, "t", vec![col(1, "id", TypeId::INT4)])]);
        assert!(diff_schemas(&a, &b).expect("diff").is_empty());
    }

    #[test]
    fn column_added_reports_table_and_column() {
        let a = snapshot(vec![table(16384, "t", vec![col(1, "id", TypeId::INT4)])]);
        let b = snapshot(vec![table(16384, "t", vec![col(1, "id", TypeId::INT4), col(2, "x", TypeId::INT4)])]);
        let changes = diff_schemas(&a, &b).expect("diff");
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].kind, ChangeKind::Modified);
        assert_eq!(changes[0].object_type, "table");
        assert_eq!(changes[0].name, "public.t");
        assert_eq!(changes[0].details, vec!["column x added".to_string()]);
        assert_eq!(changes[1].kind, ChangeKind::Added);
        assert_eq!(changes[1].object_type, "column");
        assert_eq!(changes[1].name, "public.t.x");
        assert!(changes[1].details.is_empty());
        assert_eq!(changes[1].address, ObjectAddress::column(16384, 2));
    }

    #[test]
    fn removed_table_and_type_change_render() {
        let a = snapshot(vec![
            table(16384, "t", vec![col(1, "c", TypeId::INT4)]),
            table(16390, "u", vec![col(1, "c", TypeId::INT4)]),
        ]);
        let b = snapshot(vec![table(16384, "t", vec![col(1, "c", TypeId::INT8)])]);
        let changes = diff_schemas(&a, &b).expect("diff");
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].kind, ChangeKind::Removed);
        assert_eq!(changes[0].object_type, "table");
        assert_eq!(changes[0].name, "public.u");
        assert_eq!(changes[1].kind, ChangeKind::Modified);
        assert_eq!(changes[1].object_type, "column");
        assert_eq!(changes[1].name, "public.t.c");
        assert_eq!(changes[1].details, vec!["type integer -> bigint".to_string()]);
        assert_eq!(render_diff(&changes), "- table public.u\n~ column public.t.c: type integer -> bigint");
    }

    #[test]
    fn not_null_added_is_a_column_detail() {
        let a = snapshot(vec![table(16384, "t", vec![col(1, "c", TypeId::INT4)])]);
        let mut nn = col(1, "c", TypeId::INT4);
        nn.not_null = true;
        let b = snapshot(vec![table(16384, "t", vec![nn])]);
        let changes = diff_schemas(&a, &b).expect("diff");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].object_type, "column");
        assert_eq!(changes[0].details, vec!["NOT NULL added".to_string()]);
    }

    #[test]
    fn added_tables_are_sorted_by_name() {
        let a = snapshot(Vec::new());
        let b = snapshot(vec![
            table(16390, "b", vec![col(1, "c", TypeId::INT4)]),
            table(16384, "a", vec![col(1, "c", TypeId::INT4)]),
        ]);
        let changes = diff_schemas(&a, &b).expect("diff");
        assert_eq!(render_diff(&changes), "+ table public.a\n+ table public.b");
    }
}
