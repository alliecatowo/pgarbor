//! A superuser's INSERT, UPDATE and DELETE on system catalogs (PG: ordinary heap writes, `catalog/indexing.c`).
//! Catalog rows are made from catalog objects, so each row that is written is read back into the object it
//! came from, column by column. What cannot be read back is refused with 0A000 before anything is changed.
//! `pg_depend` and `pg_shdepend` are derived from all objects: their rows are kept as the difference from the
//! derived ones ([`DependEdits`]).

use crate::builtin::{self, relid};
use crate::model::*;
use crate::sysfuncs::introspect::acl_from_datum;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::Datum;

/// What happens to one row of a system catalog. Rows have the columns of the catalog, in order.
pub enum RowWrite<'a> {
    Insert(&'a [Datum]),
    /// `assigned`: the places of the columns that the statement sets.
    Update { old: &'a [Datum], new: &'a [Datum], assigned: &'a [usize] },
    Delete(&'a [Datum]),
}

/// The catalogs whose rows can be updated, with the columns that can be.
const UPDATABLE: &[(Oid, &[&str])] = &[
    (relid::PG_CLASS, &[
        "relacl", "reloptions", "relpages", "reltuples", "relallvisible", "relhasindex", "relhassubclass",
        "relhastriggers", "relrowsecurity", "relforcerowsecurity", "relowner", "relispopulated",
    ]),
    (relid::PG_ATTRIBUTE, &["attoptions", "attstattarget", "attislocal", "attinhcount", "attnotnull", "attacl"]),
    (relid::PG_PROC, &[
        "provolatile", "proisstrict", "prosecdef", "proleakproof", "proparallel", "procost", "prorows", "prosrc",
        "proowner", "proacl",
    ]),
    (relid::PG_TYPE, &["typowner", "typacl"]),
    (relid::PG_INDEX, &["indisvalid", "indisclustered", "indisreplident"]),
    (relid::PG_CONSTRAINT, &["convalidated", "condeferrable", "condeferred", "conislocal", "coninhcount", "connoinherit"]),
    (relid::PG_OPERATOR, &["oprowner", "oprcanmerge", "oprcanhash", "oprcom", "oprnegate"]),
    (relid::PG_OPCLASS, &["opcowner", "opcdefault"]),
    (relid::PG_DATABASE, &["datacl", "datconnlimit", "datallowconn", "datistemplate", "datdba"]),
    (relid::PG_AUTHID, &[
        "rolsuper", "rolinherit", "rolcreaterole", "rolcreatedb", "rolcanlogin", "rolreplication", "rolbypassrls",
        "rolconnlimit", "rolvaliduntil",
    ]),
    (relid::PG_NAMESPACE, &["nspowner", "nspacl"]),
    (relid::PG_COLLATION, &["collversion"]),
    (relid::PG_DEPEND, &["classid", "objid", "objsubid", "refclassid", "refobjid", "refobjsubid", "deptype"]),
    (relid::PG_SHDEPEND, &["dbid", "classid", "objid", "objsubid", "refclassid", "refobjid", "deptype"]),
];

/// The columns that may be NULL.
const NULLABLE: &[&str] = &[
    "relacl", "reloptions", "attoptions", "attstattarget", "attacl", "proacl", "typacl", "datacl", "rolvaliduntil",
    "nspacl", "collversion",
];

/// Whether the column `column` of `catalog` can be updated.
pub fn can_update(catalog: Oid, column: &str) -> bool {
    UPDATABLE.iter().any(|(oid, columns)| *oid == catalog && columns.contains(&column))
}

/// Whether rows can be inserted into `catalog`.
pub fn can_insert(catalog: Oid) -> bool {
    matches!(catalog, relid::PG_DEPEND | relid::PG_SHDEPEND)
}

/// Whether rows of `catalog` can be deleted.
pub fn can_delete(catalog: Oid) -> bool {
    matches!(catalog, relid::PG_DEPEND | relid::PG_SHDEPEND | relid::PG_CLASS)
}

fn refused(what: impl std::fmt::Display) -> PgError {
    PgError::unimplemented("CAT-35", what.to_string())
}

fn bad_row() -> PgError {
    PgError::internal("a system catalog row of an unexpected shape")
}

fn column_name(catalog: Oid, place: usize) -> Result<&'static str> {
    builtin::system_rel(catalog).and_then(|r| r.columns.get(place)).map(|c| c.name).ok_or_else(bad_row)
}

fn value_of<'d>(catalog: Oid, row: &'d [Datum], name: &str) -> Result<&'d Datum> {
    let place = builtin::system_rel(catalog).and_then(|r| r.columns.iter().position(|c| c.name == name));
    place.and_then(|i| row.get(i)).ok_or_else(bad_row)
}

fn oid_of(d: &Datum) -> Result<Oid> {
    match d {
        Datum::Oid(o) => Ok(*o),
        _ => Err(bad_row()),
    }
}

fn boolean(d: &Datum) -> Result<bool> {
    match d {
        Datum::Bool(b) => Ok(*b),
        _ => Err(bad_row()),
    }
}

fn int2(d: &Datum) -> Result<i16> {
    match d {
        Datum::Int2(n) => Ok(*n),
        _ => Err(bad_row()),
    }
}

fn int4(d: &Datum) -> Result<i32> {
    match d {
        Datum::Int4(n) => Ok(*n),
        _ => Err(bad_row()),
    }
}

fn float4(d: &Datum) -> Result<f32> {
    match d {
        Datum::Float4(n) => Ok(*n),
        _ => Err(bad_row()),
    }
}

/// A `"char"` column.
fn character(d: &Datum) -> Result<u8> {
    match d {
        Datum::Char(c) => Ok(*c),
        Datum::Text(s) => s.bytes().next().ok_or_else(bad_row),
        _ => Err(bad_row()),
    }
}

fn text(d: &Datum) -> Result<String> {
    match d {
        Datum::Text(s) => Ok(s.to_string()),
        _ => Err(bad_row()),
    }
}

fn texts(d: &Datum) -> Result<Vec<String>> {
    match d {
        Datum::Null => Ok(Vec::new()),
        Datum::Array(a) => a.items.iter().map(text).collect(),
        _ => Err(bad_row()),
    }
}

/// The object `oid` of one map of the catalog: `None` when it is gone, 0A000 when it is compiled in.
fn stored<T: Clone>(map: &std::collections::BTreeMap<Oid, T>, oid: Oid, what: &str) -> Result<Option<T>> {
    match map.get(&oid) {
        Some(object) => Ok(Some(object.clone())),
        None if oid < pgarbor_common::FIRST_NORMAL_OID => Err(refused(format_args!("updating a built-in {what}"))),
        None => Ok(None),
    }
}

impl<'a> CatalogTxn<'a> {
    /// Column `attnum` of `table` is about to be dropped or retyped: the views that still read it keep what
    /// it was.
    pub(crate) fn record_lost_column(&mut self, table: Oid, attnum: i16) -> Result<()> {
        let snap = self.snapshot()?;
        let Some(rel) = snap.relation(table) else { return Ok(()) };
        let Some(column) = rel.column(attnum).filter(|c| !c.dropped) else { return Ok(()) };
        let lost = LostColumn { attnum, name: column.name.clone(), type_id: column.type_id.oid };
        let address = ObjectAddress::column(table, attnum);
        let readers = snap.data().relations.values().filter(|r| r.view.as_ref().is_some_and(|v| v.query.depends_on.contains(&address)));
        for mut view in readers.cloned().collect::<Vec<_>>() {
            let Some(query) = view.view.as_mut().map(|v| &mut v.query) else { continue };
            if !query.shapes.iter().any(|s| s.rel == table) {
                query.shapes.push(RelShape {
                    rel: table,
                    natts: rel.columns.iter().map(|c| c.attnum).max().unwrap_or(0),
                    dropped: rel.columns.iter().filter(|c| c.dropped).map(|c| c.attnum).collect(),
                    function_natts: None,
                    lost: Vec::new(),
                });
            }
            for shape in query.shapes.iter_mut().filter(|s| s.rel == table) {
                if !shape.lost.iter().any(|l| l.attnum == attnum) {
                    shape.lost.push(lost.clone());
                }
            }
            self.put(CatalogObject::Relation(view))?;
        }
        Ok(())
    }

    /// Write one row of `catalog`. `false` when the row is not there any more.
    pub fn write_catalog_row(&mut self, catalog: Oid, write: RowWrite<'_>) -> Result<bool> {
        match (catalog, write) {
            (relid::PG_DEPEND | relid::PG_SHDEPEND, write) => self.write_depend_row(catalog, write),
            (relid::PG_CLASS, RowWrite::Delete(old)) => self.delete_class_row(oid_of(value_of(catalog, old, "oid")?)?),
            (_, RowWrite::Update { old, new, assigned }) => {
                let mut there = true;
                for &place in assigned {
                    let name = column_name(catalog, place)?;
                    let value = new.get(place).ok_or_else(bad_row)?;
                    if value.is_null() && !NULLABLE.contains(&name) {
                        let table = builtin::system_rel(catalog).map_or("", |r| r.name);
                        return Err(PgError::new(
                            SqlState::NOT_NULL_VIOLATION,
                            format!("null value in column \"{name}\" of relation \"{table}\" violates not-null constraint"),
                        ));
                    }
                    there &= self.update_catalog_column(catalog, old, name, value)?;
                }
                Ok(there)
            }
            _ => Err(refused("writing this system catalog")),
        }
    }

    fn update_catalog_column(&mut self, catalog: Oid, old: &[Datum], name: &str, value: &Datum) -> Result<bool> {
        match catalog {
            relid::PG_ATTRIBUTE => {
                let table = oid_of(value_of(catalog, old, "attrelid")?)?;
                let attnum = int2(value_of(catalog, old, "attnum")?)?;
                self.update_attribute_column(table, attnum, name, value)
            }
            relid::PG_INDEX => self.update_index_column(oid_of(value_of(catalog, old, "indexrelid")?)?, name, value),
            _ => {
                let oid = oid_of(value_of(catalog, old, "oid")?)?;
                match catalog {
                    relid::PG_CLASS => self.update_class_column(oid, name, value),
                    relid::PG_PROC => self.update_proc_column(oid, name, value),
                    relid::PG_TYPE => self.update_type_column(oid, name, value),
                    relid::PG_CONSTRAINT => self.update_constraint_column(oid, name, value),
                    relid::PG_OPERATOR => self.update_operator_column(oid, name, value),
                    relid::PG_OPCLASS => self.update_opclass_column(oid, name, value),
                    relid::PG_DATABASE => self.update_database_column(oid, name, value),
                    relid::PG_AUTHID => self.update_authid_column(oid, name, value),
                    relid::PG_NAMESPACE => self.update_namespace_column(oid, name, value),
                    relid::PG_COLLATION if value.is_null() => self.set_collation_version(oid, None),
                    relid::PG_COLLATION => self.set_collation_version(oid, Some(text(value)?)),
                    _ => Err(refused("updating this system catalog")),
                }
            }
        }
    }

    /// The role an owner column names. PG takes any OID; an object here must have an owner that is there.
    fn owner_value(&mut self, value: &Datum) -> Result<Oid> {
        let oid = oid_of(value)?;
        match self.snapshot()?.role(oid) {
            Some(_) => Ok(oid),
            None => Err(refused(format_args!("an owner that is no role (OID {oid})"))),
        }
    }

    fn acl_value(&mut self, value: &Datum) -> Result<Option<Acl>> {
        acl_from_datum(&self.env()?, value)
    }

    fn update_class_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let snap = self.snapshot()?;
        if snap.class_identity(oid).is_none() {
            return Ok(false);
        }
        let system = builtin::builtin_relation(oid).is_some();
        let stored = snap.relation(oid).filter(|_| !system).cloned();
        match name {
            "relpages" | "reltuples" | "relallvisible" => {
                let plain = stored.as_ref().is_some_and(|r| matches!(r.kind, RelKind::Table | RelKind::MatView));
                if !plain && !system {
                    return Err(refused("updating the size of anything but a table"));
                }
                // The statistics of a system catalog start as `initdb` left them.
                let initial = builtin::system_statistics::system_size(oid)
                    .filter(|_| snap.relation_stats(oid).is_none());
                let (pages, tuples, visible) = match name {
                    "relpages" => (Some(int4(value)?), None, None),
                    "reltuples" => (None, Some(float4(value)?), None),
                    _ => (None, None, Some(int4(value)?)),
                };
                self.update_stats(oid, |s| {
                    if let Some(initial) = initial {
                        (s.pages, s.tuples, s.all_visible) = initial;
                    }
                    s.pages = pages.unwrap_or(s.pages);
                    s.tuples = tuples.unwrap_or(s.tuples);
                    s.all_visible = visible.unwrap_or(s.all_visible);
                })?;
                return Ok(true);
            }
            "relacl" if system || stored.is_some() => {
                let acl = self.acl_value(value)?;
                self.update_relation_acl(oid, |r| {
                    r.acl = acl;
                    Ok(())
                })?;
                return Ok(true);
            }
            "reloptions" if stored.is_some() => return self.replace_relation_options(oid, texts(value)?),
            _ => {}
        }
        let Some(rel) = stored else {
            return Err(refused(format_args!("updating \"{name}\" in the pg_class row of this relation")));
        };
        let mut new = rel.clone();
        match name {
            "relhasindex" => {
                let set = boolean(value)?;
                if !set && !snap.indexes_of(oid).is_empty() {
                    return Err(refused("hiding the indexes of a table that has them"));
                }
                new.had_index = set;
            }
            "relhastriggers" => {
                let set = boolean(value)?;
                if !set && snap.has_triggers(oid) {
                    return Err(refused("hiding the triggers of a table that has them"));
                }
                new.had_trigger = set;
            }
            "relhassubclass" => {
                let set = boolean(value)?;
                let has = snap.data().relations.values().any(|r| crate::txn::parents(r).contains(&oid));
                if !set && has {
                    return Err(refused("hiding the children of a table that has them"));
                }
                new.had_subclass = set;
            }
            "relrowsecurity" => new.row_security = boolean(value)?,
            "relforcerowsecurity" => new.force_row_security = boolean(value)?,
            "relowner" => new.owner = self.owner_value(value)?,
            "relispopulated" => match new.view.as_mut().filter(|_| rel.kind == RelKind::MatView) {
                Some(view) => view.populated = boolean(value)?,
                None => return Err(refused("updating relispopulated of anything but a materialized view")),
            },
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_class"))),
        }
        self.put(CatalogObject::Relation(new))?;
        Ok(true)
    }

    fn update_attribute_column(&mut self, table: Oid, attnum: i16, name: &str, value: &Datum) -> Result<bool> {
        let snap = self.snapshot()?;
        if builtin::builtin_relation(table).is_some() {
            return Err(refused("updating the pg_attribute rows of a system catalog"));
        }
        let Some(rel) = snap.relation(table) else {
            return match snap.class_identity(table) {
                None => Ok(false),
                Some(_) => Err(refused("updating the pg_attribute rows of an index or sequence")),
            };
        };
        if rel.column(attnum).is_none_or(|c| c.dropped) {
            return match attnum {
                ..=0 => Err(refused("updating the pg_attribute row of a system column")),
                _ => Ok(false),
            };
        }
        if name == "attoptions" {
            return self.replace_column_options(table, attnum, texts(value)?);
        }
        let acl = if name == "attacl" { self.acl_value(value)? } else { None };
        let mut new = rel.clone();
        let Some(column) = new.columns.iter_mut().find(|c| c.attnum == attnum) else { return Ok(false) };
        match name {
            "attstattarget" => column.stat_target = if value.is_null() { None } else { Some(int2(value)?) },
            "attislocal" => column.is_local = boolean(value)?,
            "attinhcount" => column.inh_count = int2(value)?,
            "attnotnull" => column.not_null = boolean(value)?,
            "attacl" => column.acl = acl,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_attribute"))),
        }
        self.put(CatalogObject::Relation(new))?;
        Ok(true)
    }

    fn update_proc_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut f) = stored(&self.data().functions, oid, "function")? else { return Ok(false) };
        match name {
            "provolatile" => {
                f.volatility = match character(value)? {
                    b'i' => FuncVolatility::Immutable,
                    b's' => FuncVolatility::Stable,
                    b'v' => FuncVolatility::Volatile,
                    _ => return Err(refused("a volatility that is none of i, s and v")),
                }
            }
            "proisstrict" => f.strict = boolean(value)?,
            "prosecdef" => f.security_definer = boolean(value)?,
            "proleakproof" => f.leakproof = boolean(value)?,
            "proparallel" => match character(value)? {
                c @ (b's' | b'r' | b'u') => f.parallel = c,
                _ => return Err(refused("a parallel marking that is none of s, r and u")),
            },
            "procost" => f.cost = float4(value)?,
            "prorows" => f.rows = float4(value)?,
            "prosrc" if f.sql_body.is_none() => f.body = text(value)?,
            "proowner" => f.owner = self.owner_value(value)?,
            "proacl" => f.acl = self.acl_value(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_proc"))),
        }
        self.put(CatalogObject::Function(f))?;
        Ok(true)
    }

    fn update_type_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut t) = stored(&self.data().types, oid, "type")? else {
            let data = self.data();
            let derived = data.relations.values().any(|r| r.rowtype == oid || r.array_type == oid)
                || data.types.values().any(|t| t.array_type == oid);
            return match derived {
                true => Err(refused("updating the pg_type row of a row type or array type")),
                false => Ok(false),
            };
        };
        match name {
            "typowner" => t.owner = self.owner_value(value)?,
            "typacl" => t.acl = self.acl_value(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_type"))),
        }
        self.put(CatalogObject::Type(t))?;
        Ok(true)
    }

    fn update_index_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut i) = stored(&self.data().indexes, oid, "index")? else { return Ok(false) };
        match name {
            "indisvalid" => i.valid = boolean(value)?,
            "indisclustered" => i.clustered = boolean(value)?,
            "indisreplident" => i.replident = boolean(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_index"))),
        }
        self.put(CatalogObject::Index(i))?;
        Ok(true)
    }

    fn update_constraint_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut c) = stored(&self.data().constraints, oid, "constraint")? else { return Ok(false) };
        match name {
            "convalidated" => c.validated = boolean(value)?,
            "condeferrable" => c.deferrable = boolean(value)?,
            "condeferred" => c.initially_deferred = boolean(value)?,
            "conislocal" => c.is_local = boolean(value)?,
            "coninhcount" => c.inh_count = int2(value)?,
            "connoinherit" => c.no_inherit = boolean(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_constraint"))),
        }
        self.put(CatalogObject::Constraint(c))?;
        Ok(true)
    }

    fn update_operator_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(ExtObject::Operator(mut o)) = self.ext_object(oid) else {
            return match oid < pgarbor_common::FIRST_NORMAL_OID {
                true => Err(refused("updating a built-in operator")),
                false => Ok(false),
            };
        };
        match name {
            "oprowner" => o.owner = self.owner_value(value)?,
            "oprcanmerge" => o.can_merge = boolean(value)?,
            "oprcanhash" => o.can_hash = boolean(value)?,
            "oprcom" | "oprnegate" => {
                let other = oid_of(value)?;
                if other != 0 && !matches!(self.ext_object(other), Some(ExtObject::Operator(_))) {
                    return Err(refused("a commutator or negator that is no user operator"));
                }
                match name {
                    "oprcom" => o.commutator = other,
                    _ => o.negator = other,
                }
            }
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_operator"))),
        }
        self.put_ext(ExtObject::Operator(o))?;
        Ok(true)
    }

    fn update_opclass_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(ExtObject::OpClass(mut c)) = self.ext_object(oid) else {
            return match oid < pgarbor_common::FIRST_NORMAL_OID {
                true => Err(refused("updating a built-in operator class")),
                false => Ok(false),
            };
        };
        match name {
            "opcowner" => c.owner = self.owner_value(value)?,
            "opcdefault" => c.is_default = boolean(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_opclass"))),
        }
        self.put_ext(ExtObject::OpClass(c))?;
        Ok(true)
    }

    fn update_database_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        if name == "datacl" {
            return self.set_database_acl(oid, value);
        }
        let Some(mut db) = stored(&self.data().databases, oid, "database")? else { return Ok(false) };
        match name {
            "datconnlimit" => db.conn_limit = int4(value)?,
            "datallowconn" => db.allow_conn = boolean(value)?,
            "datistemplate" => db.is_template = boolean(value)?,
            "datdba" => db.owner = self.owner_value(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_database"))),
        }
        self.put(CatalogObject::Database(db))?;
        Ok(true)
    }

    fn update_authid_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut r) = stored(&self.data().roles, oid, "role")? else { return Ok(false) };
        match name {
            "rolsuper" => r.superuser = boolean(value)?,
            "rolinherit" => r.inherit = boolean(value)?,
            "rolcreaterole" => r.create_role = boolean(value)?,
            "rolcreatedb" => r.create_db = boolean(value)?,
            "rolcanlogin" => r.can_login = boolean(value)?,
            "rolreplication" => r.replication = boolean(value)?,
            "rolbypassrls" => r.bypass_rls = boolean(value)?,
            "rolconnlimit" => r.conn_limit = int4(value)?,
            "rolvaliduntil" => {
                r.valid_until = match value {
                    Datum::Null => None,
                    Datum::TimestampTz(t) => Some(*t),
                    _ => return Err(bad_row()),
                }
            }
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_authid"))),
        }
        self.put(CatalogObject::Role(r))?;
        Ok(true)
    }

    fn update_namespace_column(&mut self, oid: Oid, name: &str, value: &Datum) -> Result<bool> {
        let Some(mut n) = stored(&self.data().namespaces, oid, "schema")? else { return Ok(false) };
        match name {
            "nspowner" => n.owner = self.owner_value(value)?,
            "nspacl" => n.acl = self.acl_value(value)?,
            _ => return Err(refused(format_args!("updating \"{name}\" in pg_namespace"))),
        }
        self.put(CatalogObject::Namespace(n))?;
        Ok(true)
    }

    /// `DELETE FROM pg_class`: the relation is no longer found by name or OID. PG leaves the rows of its
    /// attributes, types and indexes behind; here they are part of the relation and go with it, so it is
    /// only done for a table that nothing else needs.
    fn delete_class_row(&mut self, oid: Oid) -> Result<bool> {
        let snap = self.snapshot()?;
        if snap.class_identity(oid).is_none() {
            return Ok(false);
        }
        let plain = snap.data().relations.get(&oid).is_some_and(|r| {
            r.kind == RelKind::Table && r.inherits.is_empty() && r.partition_of.is_none() && r.toast.is_none()
        });
        let alone = plain
            && snap.indexes_of(oid).is_empty()
            && snap.constraints_of(oid).is_empty()
            && !snap.has_triggers(oid)
            && !snap.data().relations.values().any(|r| crate::txn::parents(r).contains(&oid))
            && !crate::depend::DepGraph::build(&snap)?
                .dependents_of_object_and_columns(&snap, &ObjectAddress::relation(oid))
                .iter()
                .any(|e| e.dependent.oid != oid && e.dependent.class != ObjClass::Type);
        if !alone {
            return Err(refused("deleting the pg_class row of anything but a table with nothing that depends on it"));
        }
        self.forget_relation_stats(oid)?;
        self.remove(ObjKind::Relation, oid)?;
        Ok(true)
    }

    fn write_depend_row(&mut self, catalog: Oid, write: RowWrite<'_>) -> Result<bool> {
        let mut edits = self.snapshot()?.depend_edits().cloned().unwrap_or_default();
        if edits.oid == 0 {
            edits.oid = self.new_oid()?;
        }
        let (old, new) = match write {
            RowWrite::Insert(new) => (None, Some(new)),
            RowWrite::Update { old, new, .. } => (Some(old), Some(new)),
            RowWrite::Delete(old) => (Some(old), None),
        };
        for row in old.iter().chain(&new) {
            if row.iter().any(Datum::is_null) {
                return Err(refused("a NULL in pg_depend or pg_shdepend"));
            }
        }
        if catalog == relid::PG_DEPEND {
            let read = |row: &[Datum]| -> Result<DependRow> {
                let v = |name| value_of(catalog, row, name);
                Ok(DependRow {
                    classid: oid_of(v("classid")?)?,
                    objid: oid_of(v("objid")?)?,
                    objsubid: int4(v("objsubid")?)?,
                    refclassid: oid_of(v("refclassid")?)?,
                    refobjid: oid_of(v("refobjid")?)?,
                    refobjsubid: int4(v("refobjsubid")?)?,
                    deptype: character(v("deptype")?)?,
                })
            };
            if let Some(row) = old {
                let row = read(row)?;
                edits.added.retain(|r| *r != row);
                edits.removed.insert(row);
            }
            if let Some(row) = new {
                let row = read(row)?;
                self.check_depend_end(row.classid, row.objid)?;
                self.check_depend_end(row.refclassid, row.refobjid)?;
                if crate::depend::dep_type(row.deptype).is_none() {
                    return Err(refused("a deptype that PostgreSQL does not have"));
                }
                edits.added.push(row);
            }
        } else {
            let read = |row: &[Datum]| -> Result<SharedDependRow> {
                let v = |name| value_of(catalog, row, name);
                Ok(SharedDependRow {
                    dbid: oid_of(v("dbid")?)?,
                    classid: oid_of(v("classid")?)?,
                    objid: oid_of(v("objid")?)?,
                    objsubid: int4(v("objsubid")?)?,
                    refclassid: oid_of(v("refclassid")?)?,
                    refobjid: oid_of(v("refobjid")?)?,
                    deptype: character(v("deptype")?)?,
                })
            };
            if let Some(row) = old {
                let row = read(row)?;
                edits.shared_added.retain(|r| *r != row);
                edits.shared_removed.insert(row);
            }
            if let Some(row) = new {
                let row = read(row)?;
                self.check_depend_end(row.classid, row.objid)?;
                self.check_depend_end(row.refclassid, row.refobjid)?;
                if !matches!(row.deptype, b'o' | b'a' | b'r' | b't' | b'i') {
                    return Err(refused("a deptype that PostgreSQL does not have"));
                }
                edits.shared_added.push(row);
            }
        }
        self.put_ext(ExtObject::DependEdits(edits))?;
        Ok(true)
    }

    /// One end of an inserted dependency must be an object that is there, so that DROP can name it.
    fn check_depend_end(&mut self, classid: Oid, objid: Oid) -> Result<()> {
        let env = self.env()?;
        let class = match classid {
            class_oid::PG_REWRITE if env.snapshot().relation(objid).is_some_and(|r| r.view.is_some()) => {
                Some(ObjClass::Relation)
            }
            other => ObjClass::from_classid(other),
        };
        let found = match class {
            Some(class) => crate::describe::describe(&env, &ObjectAddress::new(class, objid))?.is_some(),
            None => false,
        };
        if found {
            Ok(())
        } else {
            Err(refused(format_args!("a dependency on or of an object that does not exist (class {classid}, OID {objid})")))
        }
    }

    /// The object `oid` is dropped, or its dependencies are recorded anew: what was written about them goes.
    pub(crate) fn forget_dependency_edits(&mut self, oid: Oid, referenced_too: bool) -> Result<()> {
        let Some(edits) = self.data().ext.values().find_map(|o| match o {
            ExtObject::DependEdits(e) => Some(e),
            _ => None,
        }) else {
            return Ok(());
        };
        let gone = |objid: Oid, refobjid: Oid| objid == oid || referenced_too && refobjid == oid;
        let mut new = edits.clone();
        new.removed.retain(|r| !gone(r.objid, r.refobjid));
        new.added.retain(|r| !gone(r.objid, r.refobjid));
        new.shared_removed.retain(|r| !gone(r.objid, r.refobjid));
        new.shared_added.retain(|r| !gone(r.objid, r.refobjid));
        if new != *edits {
            self.put_ext(ExtObject::DependEdits(new))?;
        }
        Ok(())
    }
}
