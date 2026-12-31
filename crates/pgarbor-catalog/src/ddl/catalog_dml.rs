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
        "relhastriggers", "relrowsecurity", "relforcerowsecurity", "relispopulated",
    ]),
    (relid::PG_ATTRIBUTE, &["attoptions", "attstattarget", "attislocal", "attinhcount", "attnotnull", "attacl"]),
    (relid::PG_PROC, &[
        "provolatile", "proisstrict", "prosecdef", "proleakproof", "proparallel", "procost", "prorows", "prosrc",
        "proacl",
    ]),
    (relid::PG_TYPE, &["typacl"]),
    (relid::PG_INDEX, &["indisvalid", "indisclustered", "indisreplident"]),
    (relid::PG_CONSTRAINT, &["convalidated", "condeferrable", "condeferred", "conislocal", "coninhcount", "connoinherit"]),
    (relid::PG_OPERATOR, &["oprcanmerge", "oprcanhash", "oprcom", "oprnegate"]),
    (relid::PG_OPCLASS, &["opcdefault"]),
    (relid::PG_DATABASE, &["datacl", "datconnlimit", "datallowconn", "datistemplate"]),
    (relid::PG_AUTHID, &[
        "rolsuper", "rolinherit", "rolcreaterole", "rolcreatedb", "rolcanlogin", "rolreplication", "rolbypassrls",
        "rolconnlimit", "rolvaliduntil",
    ]),
    (relid::PG_NAMESPACE, &["nspacl"]),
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
    matches!(catalog, relid::PG_CLASS | relid::PG_DEPEND | relid::PG_SHDEPEND)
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
        Datum::Text(s) => Ok(s.clone()),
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

    fn acl_value(&mut self, value: &Datum) -> Result<Option<Acl>> {
        acl_from_datum(&self.env()?, value)
    }

    fn delete_class_row(&mut self, oid: Oid) -> Result<bool> {
        if builtin::builtin_relation(oid).is_some() || oid < pgarbor_common::FIRST_NORMAL_OID {
            return Err(refused("deleting a built-in relation from pg_class"));
        }
        let kind = if self.data().relations.contains_key(&oid) {
            ObjKind::Relation
        } else if self.data().indexes.contains_key(&oid) {
            ObjKind::Index
        } else if self.data().sequences.contains_key(&oid) {
            ObjKind::Sequence
        } else {
            return Ok(false);
        };
        // PG: `DELETE FROM pg_class` removes only the catalog tuple; storage and other catalog objects stay.
        // Refuse cleanly with 0A000 if indexes, triggers, or constraints still reference this OID so snapshot
        // validation never fails with XX001 corruption.
        let data = self.data();
        if data.indexes.values().any(|i| i.table == oid)
            || data.triggers.values().any(|t| t.relation == oid)
            || data.constraints.values().any(|c| c.table == oid)
        {
            return Err(refused("deleting a relation from pg_class that still has dependent objects"));
        }
        self.remove(kind, oid)?;
        Ok(true)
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
                    s.counted_at = None;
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
}

#[path = "catalog_dml_objects.rs"]
mod catalog_dml_objects;
