//! `pg_depend`, `pg_description`, `pg_shdescription`, `pg_shdepend`. Lease CAT-32.
//!
//! ## pg_depend
//! One row per `DepEntry` of `DepGraph::build(snapshot)` (`depend.rs` edge table): `classid` =
//! `ObjClass::classid()` of the dependent, `objid`, `objsubid` (= `sub_id`), `refclassid`,
//! `refobjid`, `refobjsubid`, `deptype` = `Char(DepType::as_char)`. Ordered by (classid, objid,
//! objsubid, refclassid, refobjid, refobjsubid). Builtin (pinned) referenced objects never appear
//! (PG shows `deptype` 'p' rows with refobjid 0; PGArbor omits them - documented). Fast paths:
//! eq on `objid` (col 1) and `refobjid` (col 4) (psql `\d` and ORMs filter by them).
//! `ObjClass::AttrDefault` rows use classid 2604 (pg_attrdef), `Rewrite` 2618.
//!
//! ## pg_description
//! One row per description: persisted `snapshot.data().descriptions` UNION builtin descriptions of
//! `builtin::BUILTIN_DESCRIPTIONS` (objsubid 0) minus builtin entries overridden by a persisted
//! description of the same key, EXCLUDING classoid 1260 (pg_authid) and 1262 (pg_database), which
//! belong to `pg_shdescription`. Columns `objoid, classoid, objsubid, description`. Ordered by
//! (objoid, classoid, objsubid). Fast path: eq on `objoid` (col 0).
//!
//! ## pg_shdescription
//! The classoid 1260/1262 descriptions (roles and databases; `COMMENT ON DATABASE postgres` is shown
//! with the bootstrap text `default administrative connection database`): columns `objoid, classoid,
//! description`.
//!
//! ## pg_shdepend
//! `depend::role_dependencies` for every role with at least one dependency: `dbid` = the database
//! OID (5), `classid` = class of the dependent object, `objid`, `objsubid` (column ACLs: attnum, else
//! 0), `refclassid` 1260 (pg_authid), `refobjid` = role OID, `deptype` 'o' (owner) or 'a' (ACL).
//! Default ACLs (`pg_default_acl`) add 'o' and 'a' rows too. Owner rows for pinned/builtin roles of builtin objects are omitted. Ordered by
//! (classid, objid, objsubid, refobjid). Partitioned tables and indexes with a tablespace of their own have a
//! 't' row for it.
use super::rowbuild::{d, RowBuilder};
use super::{Row, ScanContext, ScanRequest, VirtualRelation};
use crate::builtin::{self, relid, SystemRel, POSTGRES_DATABASE};
use std::sync::OnceLock;
use crate::depend::{self, DepEntry, DepGraph, SharedDepKind};
use crate::env::CatalogEnv;
use crate::model::{class_oid, DependRow, SharedDependRow, DescriptionKey, DepType, ObjClass, ObjectAddress, RelKind};
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, Result, FIRST_NORMAL_OID};
use std::collections::BTreeSet;

/// Producer for `pg_depend`.
#[derive(Clone, Copy, Debug)]
pub struct PgDepend;

impl VirtualRelation for PgDepend {
    fn oid(&self) -> Oid {
        relid::PG_DEPEND
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        depend_rows(ctx.env.snapshot(), req, self.schema()?)
    }
}

/// Producer for `pg_description`.
#[derive(Clone, Copy, Debug)]
pub struct PgDescription;

impl VirtualRelation for PgDescription {
    fn oid(&self) -> Oid {
        relid::PG_DESCRIPTION
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        description_rows(ctx.env.snapshot(), req, self.schema()?)
    }
}

/// Producer for `pg_shdescription`.
#[derive(Clone, Copy, Debug)]
pub struct PgShdescription;

impl VirtualRelation for PgShdescription {
    fn oid(&self) -> Oid {
        relid::PG_SHDESCRIPTION
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        shared_description_rows(ctx.env.snapshot(), req, self.schema()?)
    }
}

/// Producer for `pg_seclabel`: the labels of objects other than shared ones (amendment
/// pgarbor-catalog-seclabel).
#[derive(Clone, Copy, Debug)]
pub struct PgSeclabel;

impl VirtualRelation for PgSeclabel {
    fn oid(&self) -> Oid {
        relid::PG_SECLABEL
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        seclabel_rows(ctx.env.snapshot(), req, self.schema()?, false)
    }
}

/// Producer for `pg_shseclabel`: the labels of roles, databases and tablespaces.
#[derive(Clone, Copy, Debug)]
pub struct PgShseclabel;

impl VirtualRelation for PgShseclabel {
    fn oid(&self) -> Oid {
        relid::PG_SHSECLABEL
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        seclabel_rows(ctx.env.snapshot(), req, self.schema()?, true)
    }
}

/// Producer for the view `pg_seclabels` (PG: the labels of `pg_seclabel` and `pg_shseclabel` with
/// the object's kind, namespace and name). Covers tables, views, materialized views, sequences,
/// foreign tables and schemas; the other kinds have no labels in PGArbor yet.
#[derive(Clone, Copy, Debug)]
pub struct PgSeclabels;

impl VirtualRelation for PgSeclabels {
    fn oid(&self) -> Oid {
        relid::PG_SECLABELS
    }
    fn scan(&self, ctx: &ScanContext, req: &ScanRequest) -> Result<Vec<Row>> {
        seclabels_view_rows(&ctx.env, req, self.schema()?)
    }
}

/// Producer for `pg_shdepend`.
#[derive(Clone, Copy, Debug)]
pub struct PgShdepend;

impl VirtualRelation for PgShdepend {
    fn oid(&self) -> Oid {
        relid::PG_SHDEPEND
    }
    fn scan(&self, ctx: &ScanContext, _req: &ScanRequest) -> Result<Vec<Row>> {
        shdepend_rows(ctx.env.snapshot(), self.schema()?)
    }
}

/// Equality filter check for an OID column. A filter that is not an OID is ignored (the executor
/// re-applies the WHERE clause, so ignoring a filter is always correct).
fn keep(req: &ScanRequest, idx: usize, value: Oid) -> bool {
    req.oid_eq_on(idx).map_or(true, |want| want == value)
}

/// `pg_shdescription` classes: roles, databases and tablespaces.
fn is_shared_class(classoid: Oid) -> bool {
    [class_oid::PG_AUTHID, class_oid::PG_DATABASE, class_oid::PG_TABLESPACE].contains(&classoid)
}

/// Persisted descriptions plus the builtin ones not overridden by a persisted key, sorted by
/// (objoid, classoid, objsubid): all of them, or those of the object `object`, which are found without
/// looking at the others.
fn merged_descriptions(snapshot: &CatalogSnapshot, object: Option<Oid>) -> Vec<(DescriptionKey, &str)> {
    let persisted = &snapshot.data().descriptions;
    let first = DescriptionKey { objoid: object.unwrap_or(0), classoid: 0, objsubid: i32::MIN };
    let asked = |objoid: Oid| object.map_or(true, |o| o == objoid);
    let builtins = builtins_by_object();
    let from = builtins.partition_point(|(k, _)| k.objoid < first.objoid);
    let mut out: Vec<(DescriptionKey, &str)> =
        persisted.range(first..).take_while(|(k, _)| asked(k.objoid)).map(|(k, v)| (*k, v.as_str())).collect();
    let stored = out.len();
    out.extend(builtins[from..].iter().take_while(|(k, _)| asked(k.objoid)).filter(|(k, _)| !persisted.contains_key(k)));
    // Both halves are in order; only a mix of them is not.
    if stored > 0 && stored < out.len() {
        out.sort_by_key(|(k, _)| (k.objoid, k.classoid, k.objsubid));
    }
    out
}

/// The descriptions of the builtin objects in the order of their keys.
fn builtins_by_object() -> &'static [(DescriptionKey, &'static str)] {
    static SORTED: OnceLock<Vec<(DescriptionKey, &'static str)>> = OnceLock::new();
    SORTED.get_or_init(|| {
        let mut all: Vec<_> = builtin::BUILTIN_DESCRIPTIONS
            .iter()
            .chain(builtin::OBJECT_DESCRIPTIONS)
            .map(|&(classoid, objoid, text)| (DescriptionKey { objoid, classoid, objsubid: 0 }, text))
            .collect();
        all.sort_by_key(|(k, _)| (k.objoid, k.classoid, k.objsubid));
        all
    })
}

fn depend_rows(snapshot: &CatalogSnapshot, req: &ScanRequest, schema: &'static SystemRel) -> Result<Vec<Row>> {
    let graph = DepGraph::derived(snapshot)?;
    // A TOAST table goes with its relation, and its index with the columns it is on.
    let mut toast = Vec::new();
    for owner in snapshot.user_relations() {
        let Some(t) = &owner.toast else { continue };
        let mut edge = |dependent, referenced, deptype| toast.push(DepEntry { dependent, referenced, deptype });
        edge(ObjectAddress::relation(t.table), ObjectAddress::relation(owner.oid), DepType::Internal);
        for attnum in [1, 2] {
            edge(ObjectAddress::relation(t.index), ObjectAddress::column(t.table, attnum), DepType::Auto);
        }
    }
    let edges: Vec<_> = graph
        .entries()
        .iter()
        .chain(&toast)
        .filter(|e| !e.referenced.is_pinned() || e.deptype == DepType::AutoExtension)
        .filter(|e| keep(req, 1, e.dependent.oid) && keep(req, 4, e.referenced.oid))
        .collect();
    let mut found: Vec<DependRow> = edges.into_iter().map(|e| depend::shown_row(snapshot, e)).collect();
    for view in snapshot.user_relations().into_iter().filter(|r| r.view.is_some()) {
        if keep(req, 1, view.oid) && keep(req, 4, view.oid) {
            found.push(DependRow {
                classid: class_oid::PG_REWRITE,
                objid: view.oid,
                objsubid: 0,
                refclassid: class_oid::PG_CLASS,
                refobjid: view.oid,
                refobjsubid: 0,
                deptype: DepType::Internal.as_char(),
            });
        }
    }
    if let Some(edits) = snapshot.depend_edits() {
        found.retain(|row| !edits.removed.contains(row));
        found.extend(edits.added.iter().filter(|row| keep(req, 1, row.objid) && keep(req, 4, row.refobjid)).copied());
    }
    found.sort();
    let mut rows = Vec::with_capacity(found.len());
    for DependRow { classid, objid, objsubid, refclassid, refobjid, refobjsubid, deptype } in found {
        let mut b = RowBuilder::new(schema);
        b.set("classid", d::oid(classid))
            .set("objid", d::oid(objid))
            .set("objsubid", d::int4(objsubid))
            .set("refclassid", d::oid(refclassid))
            .set("refobjid", d::oid(refobjid))
            .set("refobjsubid", d::int4(refobjsubid))
            .set("deptype", d::char_(deptype));
        rows.push(b.finish()?);
    }
    Ok(rows)
}

fn description_rows(snapshot: &CatalogSnapshot, req: &ScanRequest, schema: &'static SystemRel) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    for (key, text) in merged_descriptions(snapshot, req.oid_eq_on(0)) {
        if is_shared_class(key.classoid) || !keep(req, 0, key.objoid) {
            continue;
        }
        let mut b = RowBuilder::new(schema);
        b.set("objoid", d::oid(key.objoid))
            .set("classoid", d::oid(key.classoid))
            .set("objsubid", d::int4(key.objsubid))
            .set("description", d::text(text));
        rows.push(b.finish()?);
    }
    Ok(rows)
}

fn shared_description_rows(snapshot: &CatalogSnapshot, req: &ScanRequest, schema: &'static SystemRel) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    for (key, text) in merged_descriptions(snapshot, req.oid_eq_on(0)) {
        if !is_shared_class(key.classoid) || !keep(req, 0, key.objoid) {
            continue;
        }
        let mut b = RowBuilder::new(schema);
        b.set("objoid", d::oid(key.objoid))
            .set("classoid", d::oid(key.classoid))
            .set("description", d::text(text));
        rows.push(b.finish()?);
    }
    Ok(rows)
}

/// The security label rows of the shared (`shared` true, pg_shseclabel) or the other catalog. Columns
/// are `objoid, classoid, objsubid, provider, label`; pg_shseclabel has no `objsubid`.
fn seclabel_rows(snapshot: &CatalogSnapshot, req: &ScanRequest, schema: &'static SystemRel, shared: bool) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    for (key, label) in &snapshot.data().seclabels {
        if is_shared_class(key.target.classoid) != shared || !keep(req, 0, key.target.objoid) {
            continue;
        }
        let mut b = RowBuilder::new(schema);
        b.set("objoid", d::oid(key.target.objoid)).set("classoid", d::oid(key.target.classoid));
        if !shared {
            b.set("objsubid", d::int4(key.target.objsubid));
        }
        b.set("provider", d::text(&key.provider)).set("label", d::text(label));
        rows.push(b.finish()?);
    }
    Ok(rows)
}

/// The rows of the `pg_seclabels` view (objoid, classoid, objsubid, objtype, objnamespace, objname,
/// provider, label). The name is qualified unless the object is visible (PG `pg_table_is_visible`).
fn seclabels_view_rows(env: &CatalogEnv, req: &ScanRequest, schema: &'static SystemRel) -> Result<Vec<Row>> {
    let snapshot = env.snapshot();
    let mut rows = Vec::new();
    for (key, label) in &snapshot.data().seclabels {
        let t = &key.target;
        if !keep(req, 0, t.objoid) {
            continue;
        }
        let (objtype, objnamespace, objname): (&str, Option<Oid>, String) = if t.classoid == class_oid::PG_CLASS
            && t.objsubid != 0
        {
            let Some((ns, _, _)) = snapshot.class_identity(t.objoid) else { continue };
            let attnum = t.objsubid as i16;
            let column = match snapshot.relation(t.objoid) {
                Some(r) => r.column(attnum).map(|c| c.name.clone()),
                None => crate::ddl::seclabel::SEQUENCE_COLUMNS.get(usize::try_from(attnum - 1).unwrap_or(usize::MAX)).map(|c| c.to_string()),
            };
            let Some(column) = column else { continue };
            let qualified = env.qualified_class_name(t.objoid)?;
            ("column", Some(ns), format!("{qualified}.{}", pgarbor_types::text::format::quote_identifier(&column)?))
        } else if t.classoid == class_oid::PG_CLASS {
            let Some((ns, _, kind)) = snapshot.class_identity(t.objoid) else { continue };
            let objtype = match kind {
                RelKind::Table | RelKind::PartitionedTable => "table",
                RelKind::View => "view",
                RelKind::MatView => "materialized view",
                RelKind::Sequence => "sequence",
                RelKind::ForeignTable => "foreign table",
                _ => continue,
            };
            (objtype, Some(ns), env.qualified_class_name(t.objoid)?)
        } else if t.classoid == class_oid::PG_NAMESPACE {
            let Some(namespace) = snapshot.namespace(t.objoid) else { continue };
            ("schema", Some(t.objoid), pgarbor_types::text::format::quote_identifier(&namespace.name)?)
        } else if t.classoid == class_oid::PG_AUTHID {
            let Some(role) = snapshot.data().roles.get(&t.objoid) else { continue };
            ("role", None, pgarbor_types::text::format::quote_identifier(&role.name)?)
        } else if t.classoid == class_oid::PG_DATABASE {
            let Some(database) = snapshot.data().databases.get(&t.objoid) else { continue };
            ("database", None, pgarbor_types::text::format::quote_identifier(&database.name)?)
        } else if t.classoid == class_oid::PG_TABLESPACE {
            let Some(space) = snapshot.data().tablespaces.get(&t.objoid) else { continue };
            ("tablespace", None, pgarbor_types::text::format::quote_identifier(&space.name)?)
        } else if t.classoid == class_oid::PG_TYPE {
            let Some(ty) = snapshot.type_obj(t.objoid) else { continue };
            let name = pgarbor_types::text::format::quote_identifier(&ty.name)?;
            let objname = if env.type_is_visible(t.objoid)? {
                name
            } else {
                let Some(namespace) = snapshot.namespace(ty.namespace) else { continue };
                format!("{}.{name}", pgarbor_types::text::format::quote_identifier(&namespace.name)?)
            };
            (if ty.is_domain() { "domain" } else { "type" }, Some(ty.namespace), objname)
        } else {
            continue;
        };
        let mut b = RowBuilder::new(schema);
        b.set("objoid", d::oid(t.objoid))
            .set("classoid", d::oid(t.classoid))
            .set("objsubid", d::int4(t.objsubid))
            .set("objtype", d::text(objtype));
        if let Some(namespace) = objnamespace {
            b.set("objnamespace", d::oid(namespace));
        }
        b.set("objname", d::text(&objname))
            .set("provider", d::text(&key.provider))
            .set("label", d::text(label));
        rows.push(b.finish()?);
    }
    Ok(rows)
}

fn shdepend_rows(snapshot: &CatalogSnapshot, schema: &'static SystemRel) -> Result<Vec<Row>> {
    // Persisted roles plus every builtin role (a builtin role can be a grantee in a user ACL).
    let mut roles: BTreeSet<Oid> = snapshot.data().roles.keys().copied().collect();
    roles.extend(builtin::ROLES.iter().map(|r| r.oid));

    // (classid, objid, objsubid, refclassid, refobjid, deptype)
    let mut found: Vec<(Oid, Oid, i32, Oid, Oid, u8)> = Vec::new();
    for role in roles {
        // PostgreSQL records no dependency on the pinned roles that initdb creates.
        if role < FIRST_NORMAL_OID {
            continue;
        }
        for dep in depend::role_dependencies(snapshot, role)? {
            let (objsubid, deptype) = match dep.kind {
                SharedDepKind::Owner => (0, b'o'),
                SharedDepKind::Acl => (dep.object.sub_id, b'a'),
            };
            found.push((dep.object.class.classid(), dep.object.oid, objsubid, class_oid::PG_AUTHID, role, deptype));
        }
    }
    // A partitioned relation has no file that would keep its tablespace from being dropped.
    for space in snapshot.data().tablespaces.keys().filter(|oid| **oid >= FIRST_NORMAL_OID) {
        for relation in crate::ddl::tablespace::partitioned_relations_in(snapshot.data(), *space) {
            found.push((class_oid::PG_CLASS, relation.oid, 0, class_oid::PG_TABLESPACE, *space, b't'));
        }
    }
    // `SHARED_DEPENDENCY_POLICY`: the roles of a policy's TO list.
    for policy in snapshot.user_relations().flat_map(|r| &r.policies) {
        for role in policy.roles.iter().filter(|role| **role >= FIRST_NORMAL_OID) {
            found.push((class_oid::PG_POLICY, policy.oid, 0, class_oid::PG_AUTHID, *role, b'r'));
        }
    }
    // PG `SetDefaultACL`: a default ACL depends on its owner ('o') and on each other role its ACL
    // names ('a'), like any other object (`recordDependencyOnOwner`, `updateAclDependencies`).
    for default in snapshot.default_acls() {
        if default.role >= FIRST_NORMAL_OID {
            found.push((relid::PG_DEFAULT_ACL, default.oid, 0, class_oid::PG_AUTHID, default.role, b'o'));
        }
        let grantees: BTreeSet<Oid> = default
            .acl
            .iter()
            .flat_map(|a| [a.grantee, a.grantor])
            .filter(|role| *role >= FIRST_NORMAL_OID && *role != default.role)
            .collect();
        for role in grantees {
            found.push((relid::PG_DEFAULT_ACL, default.oid, 0, class_oid::PG_AUTHID, role, b'a'));
        }
    }
    found.sort();
    found.dedup();

    // Objects of the shared catalogs belong to no database.
    let dbid = |classid| if pgarbor_common::shared_keys::SHARED_CLASSES.contains(&classid) { 0 } else { POSTGRES_DATABASE };
    let mut found: Vec<SharedDependRow> = found
        .into_iter()
        .map(|(classid, objid, objsubid, refclassid, refobjid, deptype)| {
            SharedDependRow { dbid: dbid(classid), classid, objid, objsubid, refclassid, refobjid, deptype }
        })
        .collect();
    if let Some(edits) = snapshot.depend_edits() {
        found.retain(|row| !edits.shared_removed.contains(row));
        found.extend(edits.shared_added.iter().copied());
        found.sort_by_key(|r| (r.classid, r.objid, r.objsubid, r.refclassid, r.refobjid, r.deptype));
        found.dedup();
    }
    let mut rows = Vec::with_capacity(found.len());
    for SharedDependRow { dbid, classid, objid, objsubid, refclassid, refobjid, deptype } in found {
        let mut b = RowBuilder::new(schema);
        b.set("dbid", d::oid(dbid))
            .set("classid", d::oid(classid))
            .set("objid", d::oid(objid))
            .set("objsubid", d::int4(objsubid))
            .set("refclassid", d::oid(refclassid))
            .set("refobjid", d::oid(refobjid))
            .set("deptype", d::char_(deptype));
        rows.push(b.finish()?);
    }
    Ok(rows)
}

/// Registry slice.
pub static RELATIONS: &[&dyn VirtualRelation] =
    &[&PgDepend, &PgDescription, &PgShdescription, &PgShdepend, &PgSeclabel, &PgShseclabel, &PgSeclabels];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::PUBLIC_NAMESPACE;
    use crate::data::CatalogData;
    use crate::ddl::spec::{ColumnSpec, CreateTableSpec, SerialKind};
    use crate::model::{Persistence, RelKind};
    use crate::persist::CatalogVersion;
    use crate::testing;
    use pgarbor_types::datum::{Datum, TypeId};

    fn oid_at(row: &Row, i: usize) -> Oid {
        match &row[i] {
            Datum::Oid(o) => *o,
            _ => panic!("expected an oid column"),
        }
    }

    fn int4_at(row: &Row, i: usize) -> i32 {
        match &row[i] {
            Datum::Int4(v) => *v,
            _ => panic!("expected an int4 column"),
        }
    }

    fn char_at(row: &Row, i: usize) -> u8 {
        match &row[i] {
            Datum::Char(c) => *c,
            _ => panic!("expected a char column"),
        }
    }

    fn text_at(row: &Row, i: usize) -> String {
        match &row[i] {
            Datum::Text(s) => s.clone(),
            _ => panic!("expected a text column"),
        }
    }

    #[test]
    fn serial_table_pg_depend_shape() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let spec = CreateTableSpec {
            namespace: PUBLIC_NAMESPACE,
            name: "t".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec { serial: Some(SerialKind::Int), ..ColumnSpec::new("id", TypeId::INT4) }],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_res, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
        let snap = env.snapshot();
        let table = snap.class_in_namespace(PUBLIC_NAMESPACE, "t").expect("table t").oid();
        let seq = *snap.data().sequences.keys().next().expect("serial sequence");

        let rows = depend_rows(snap, &ScanRequest::all(), PgDepend.schema()?)?;

        // Rows are ordered by (classid, objid, objsubid, refclassid, refobjid, refobjsubid).
        let keys: Vec<_> = rows
            .iter()
            .map(|r| (oid_at(r, 0), oid_at(r, 1), int4_at(r, 2), oid_at(r, 3), oid_at(r, 4), int4_at(r, 5)))
            .collect();
        assert!(keys.windows(2).all(|w| w[0] <= w[1]));

        // The serial sequence depends on column 1 of the table (Auto).
        let seq_row = rows
            .iter()
            .find(|r| oid_at(r, 0) == class_oid::PG_CLASS && oid_at(r, 1) == seq)
            .expect("sequence depend row");
        assert_eq!(oid_at(seq_row, 3), class_oid::PG_CLASS);
        assert_eq!(oid_at(seq_row, 4), table);
        assert_eq!(int4_at(seq_row, 5), 1);
        assert_eq!(char_at(seq_row, 6), b'a');

        // The table depends on its namespace (Normal).
        let ns_row = rows
            .iter()
            .find(|r| oid_at(r, 1) == table && oid_at(r, 3) == class_oid::PG_NAMESPACE)
            .expect("namespace depend row");
        assert_eq!(oid_at(ns_row, 4), PUBLIC_NAMESPACE);
        assert_eq!(char_at(ns_row, 6), b'n');

        // refobjid filter keeps only matching rows.
        let filtered = depend_rows(snap, &ScanRequest { eq: vec![(4, Datum::Oid(table))] }, PgDepend.schema()?)?;
        assert!(filtered.iter().all(|r| oid_at(r, 4) == table));
        assert!(filtered.len() < rows.len());
        Ok(())
    }

    #[test]
    fn description_persisted_overrides_builtin_and_shared_split() -> Result<()> {
        let (c1, o1, _s1) = builtin::BUILTIN_DESCRIPTIONS[0];
        let (c2, o2, s2) = builtin::BUILTIN_DESCRIPTIONS[1];
        let mut data = CatalogData::default();
        data.descriptions.insert(DescriptionKey { objoid: o1, classoid: c1, objsubid: 0 }, "custom".to_string());
        data.descriptions.insert(
            DescriptionKey { objoid: POSTGRES_DATABASE, classoid: class_oid::PG_DATABASE, objsubid: 0 },
            "my db".to_string(),
        );
        let snap = CatalogSnapshot::build(CatalogVersion::ZERO, data)?;

        let rows = description_rows(&snap, &ScanRequest::all(), PgDescription.schema()?)?;
        // The persisted text overrides the builtin one.
        let hits1: Vec<&Row> = rows.iter().filter(|r| oid_at(r, 0) == o1 && oid_at(r, 1) == c1).collect();
        assert_eq!(hits1.len(), 1);
        assert_eq!(text_at(hits1[0], 3), "custom");
        // Untouched builtin rows are still served.
        let hits2: Vec<&Row> = rows.iter().filter(|r| oid_at(r, 0) == o2 && oid_at(r, 1) == c2).collect();
        assert_eq!(hits2.len(), 1);
        assert_eq!(text_at(hits2[0], 3), s2);
        // Role and database comments belong to pg_shdescription only.
        assert!(rows.iter().all(|r| !is_shared_class(oid_at(r, 1))));

        let shared = shared_description_rows(&snap, &ScanRequest::all(), PgShdescription.schema()?)?;
        let own: Vec<&Row> = shared.iter().filter(|r| oid_at(r, 0) == POSTGRES_DATABASE).collect();
        assert_eq!(own.len(), 1);
        assert_eq!(oid_at(own[0], 1), class_oid::PG_DATABASE);
        assert_eq!(text_at(own[0], 2), "my db");
        Ok(())
    }
}
