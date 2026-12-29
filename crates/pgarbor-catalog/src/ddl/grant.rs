//! GRANT / REVOKE privileges on objects. Lease CAT-21. PG sources: `catalog/aclchk.c`
//! (`ExecuteGrantStmt`, `ExecGrant_Relation`, `ExecGrant_Attribute`, `ExecGrant_common`,
//! `objectNamesToOids`, `objectsInSchemaToOids`, `string_to_privilege`, `privilege_to_string`),
//! `utils/adt/acl.c` (`aclupdate`).
//!
//! `CatalogTxn::grant_object_privileges(spec, revoke)` expands the target to its object list
//! (`GrantTarget::AllTablesInSchema(ns)` -> tables, views, matviews, foreign tables of the schema,
//! `AllSequencesInSchema`, `AllFunctionsInSchema`), then for each object:
//! 1. kind check: the privilege bits must be applicable to the kind (`AclObject::all_privileges`);
//!    otherwise 0LP01 `invalid privilege type SELECT for schema` (`errors`: build with
//!    `PgError::new(SqlState(*b"0LP01"), format!("invalid privilege type {PRIV} for {kind_word}"))`,
//!    PRIV upper-case word `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `REFERENCES`,
//!    `TRIGGER`, `MAINTAIN`, `EXECUTE`, `USAGE`, `CREATE`, `TEMP`, `CONNECT`, `SET`,
//!    `ALTER SYSTEM`). `ALL` expands per kind.
//! 2. sequences accept table-style `GRANT SELECT ON TABLE seq` (privilege set restricted to
//!    `ALL_SEQUENCE`: PG treats USAGE/SELECT/UPDATE; others -> 0LP01 `invalid privilege type INSERT for
//!    sequence`).
//! 3. the ACL change is computed by `acl::grant_privileges`/`revoke_privileges` with
//!    `AclRequest{caller = current_user, grantor = spec.grantor, ...}`; its WARNINGs go to the
//!    outcome notices; the new ACL is stored in the object (`Relation::acl`, `Sequence::acl`,
//!    `TypeObj::acl`, `Function::acl`, `Namespace::acl`, `Database::acl`) or, for column grants
//!    (`spec.columns` non-empty, tables/views only), in `Column::acl` per column. Column-level
//!    REVOKE of table-level privileges follows PG (`ExecGrant_Attribute`; `REVOKE SELECT ON t` also
//!    clears column-level SELECT grants).
//! 4. a GRANT to a non-existent role is the binder's 42704; granting to `0` (PUBLIC) is allowed.
//!
//! Ownership is not required: any role holding the privilege WITH GRANT OPTION may grant it
//! (the grantor-selection step inside `acl::grant_privileges` (PG `select_best_grantor`)); if neither -> 42501 `permission denied for table t` (or
//! `must be owner of`, PG `aclcheck_error` rules: owner-only kinds report `must be owner of`).
//! Built-in tables and views keep a changed ACL in `ExtObject::BuiltinRelationAcl`.
//! `GRANT role TO role` is `role::grant_role`.
//!
//! Implementation notes (this file):
//! - All targets are resolved BEFORE the first write, so a failing target leaves nothing behind
//!   (the caller rolls the statement back anyway).
//! - The catalog snapshot is taken once per statement; grants never change roles or memberships,
//!   so the role graph used inside `acl` stays valid for the whole statement.
//! - Relation names in messages are bare (PG `aclcheck_error` uses `relname`), as are column names.
//! - A relation-level REVOKE that carries table privileges also revokes the matching column
//!   privileges of every column that has a column ACL (PG implicit column revoke). The warnings of
//!   that implicit step are not emitted (PG's implicit step is silent for users).
use crate::large_object;
use super::spec::*;
use crate::acl::{self, AclChange, AclObject, AclRequest};
use crate::builtin;
use crate::errors;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::catalog_data::{BuiltinProc, ProcKind};

/// PG `privilege_to_string` names, indexed by bit position (`acl_mode` bit i).
pub(crate) const PRIV_NAMES: [&str; 15] = [
    "INSERT",
    "SELECT",
    "UPDATE",
    "DELETE",
    "TRUNCATE",
    "REFERENCES",
    "TRIGGER",
    "EXECUTE",
    "USAGE",
    "CREATE",
    "TEMP",
    "CONNECT",
    "SET",
    "ALTER SYSTEM",
    "MAINTAIN",
];

/// Name of the lowest privilege bit set in `bits` (PG reports the privilege it rejected).
fn priv_name(bits: u32) -> &'static str {
    let idx = bits.trailing_zeros() as usize;
    PRIV_NAMES.get(idx).copied().unwrap_or("UNKNOWN")
}

/// 0LP01 `invalid privilege type <PRIV> for <word>`; `bits` names the first rejected privilege.
fn invalid_privilege(bits: u32, word: &str) -> PgError {
    PgError::new(SqlState(*b"0LP01"), format!("invalid privilege type {} for {word}", priv_name(bits)))
}

/// The privilege bits requested for an object kind: `ALL` expands to `all`, explicit bits must be
/// within `allowed` (PG `ExecuteGrantStmt` kind check).
fn requested_bits(privs: PrivilegeSet, all: u32, allowed: u32, word: &str) -> Result<u32> {
    let bits = match privs {
        PrivilegeSet::All => all,
        PrivilegeSet::Bits(b) => b,
    };
    let bad = bits & !allowed;
    if bad != 0 {
        return Err(invalid_privilege(bad, word));
    }
    Ok(bits)
}

/// Privilege bits for a relation target (PG `ExecuteGrantStmt` + `ExecGrant_Relation`): table
/// syntax accepts the table and sequence privilege sets; a non-sequence rejects USAGE with
/// `for table`.
fn relation_bits(privs: PrivilegeSet) -> Result<u32> {
    let all_allowed = acl_mode::ALL_RELATION | acl_mode::ALL_SEQUENCE;
    let bits = match privs {
        PrivilegeSet::All => acl_mode::ALL_RELATION,
        PrivilegeSet::Bits(b) => b,
    };
    let outside = bits & !all_allowed;
    if outside != 0 {
        return Err(invalid_privilege(outside, "relation"));
    }
    if bits & !acl_mode::ALL_RELATION != 0 {
        return Err(invalid_privilege(acl_mode::USAGE, "table"));
    }
    Ok(bits)
}

/// 42809 `"name" is an index` / `"name" is a composite type` (PG `ExecGrant_Relation`).
fn not_grantable(name: &str, what: &str) -> PgError {
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{name}\" is {what}"))
}

/// 42703 for a column number that names no visible column of the relation.
fn missing_column(attnum: i16, rel: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_COLUMN, format!("column number {attnum} of relation \"{rel}\" does not exist"))
}

/// Column name for a 1-based sequence attribute (`last_value`, `log_cnt`, `is_called`).
fn sequence_column_name(attnum: i16) -> Option<&'static str> {
    let idx = usize::try_from(attnum.checked_sub(1)?).ok()?;
    crate::ddl::seclabel::SEQUENCE_COLUMNS.get(idx).copied()
}

/// A target object resolved for a privilege change (owned copy of the stored object).
enum Found {
    Relation(Box<Relation>),
    Sequence(Sequence),
    /// OID, name, owner and current ACL.
    Type(Oid, String, Oid, Option<Acl>),
    Namespace(Namespace),
    BuiltinSchema(Namespace),
    Function(Box<Function>),
    BuiltinRoutine(&'static BuiltinProc),
    BuiltinLanguage(Language),
    Database(Database),
    Tablespace(Tablespace),
    Language(Language),
    ForeignDataWrapper(ForeignDataWrapper),
    ForeignServer(ForeignServer),
    LargeObject(Oid, Oid),
    /// A configuration parameter and its `pg_parameter_acl` row, if it has one.
    Parameter(String, Option<ParameterAcl>),
}

impl<'a> CatalogTxn<'a> {
    /// GRANT (`revoke = false`) or REVOKE (`revoke = true`) privileges (module docs).
    // CONTRACT
    pub fn grant_object_privileges(&mut self, spec: &GrantSpec, revoke: bool) -> Result<()> {
        let snap = self.snapshot()?;
        if let GrantTarget::Parameter(name) = &spec.target {
            let row = snap.parameter_acl(name).cloned();
            // PostgreSQL finds nothing to revoke from a parameter that has no pg_parameter_acl row.
            if revoke && row.is_none() {
                return Ok(());
            }
            return self.grant_one(&snap, Found::Parameter(name.clone(), row), spec, revoke);
        }
        let targets = self.grant_targets(&snap, &spec.target)?;
        for found in targets {
            self.grant_one(&snap, found, spec, revoke)?;
        }
        Ok(())
    }

    /// Expand the target into concrete objects (no writes).
    fn grant_targets(&self, snap: &CatalogSnapshot, target: &GrantTarget) -> Result<Vec<Found>> {
        let data = self.data();
        match target {
            GrantTarget::Parameter(name) => {
                Ok(vec![Found::Parameter(name.clone(), snap.parameter_acl(name).cloned())])
            }
            GrantTarget::Object(addr) => Ok(vec![self.grant_resolve(snap, addr)?]),
            GrantTarget::LargeObject(oid) => {
                let meta = large_object::get(&*self.store, *oid)?.ok_or_else(|| large_object::does_not_exist(*oid))?;
                Ok(vec![Found::LargeObject(*oid, meta.owner)])
            }
            GrantTarget::AllTablesInSchema(ns) => {
                if !data.namespaces.contains_key(ns) {
                    let system = builtin::builtin_relations().iter().filter(|r| r.namespace == *ns);
                    return Ok(system.filter_map(|r| snap.relation(r.oid)).map(|r| Found::Relation(Box::new(r.clone()))).collect());
                }
                // PG `objectsInSchemaToOids` lists one relation kind after the other.
                let kinds =
                    [RelKind::Table, RelKind::View, RelKind::MatView, RelKind::ForeignTable, RelKind::PartitionedTable];
                Ok(kinds
                    .into_iter()
                    .flat_map(|kind| data.relations.values().filter(move |r| r.namespace == *ns && r.kind == kind))
                    .map(|r| Found::Relation(Box::new(r.clone())))
                    .collect())
            }
            GrantTarget::AllSequencesInSchema(ns) => {
                // No built-in schema comes with a sequence.
                snap.namespace(*ns).ok_or_else(|| errors::cache_lookup_failed("schema", *ns))?;
                Ok(data
                    .sequences
                    .values()
                    .filter(|s| s.namespace == *ns)
                    .map(|s| Found::Sequence(s.clone()))
                    .collect())
            }
            GrantTarget::AllFunctionsInSchema(ns) => {
                snap.namespace(*ns).ok_or_else(|| errors::cache_lookup_failed("schema", *ns))?;
                // PG: every routine of the schema except procedures (aggregates and window functions
                // included).
                let builtin = snap.builtin_routines(*ns).filter(|p| p.kind != ProcKind::Procedure);
                let stored =
                    data.functions.values().filter(|f| f.namespace == *ns && !matches!(f.kind, FuncKind::Procedure));
                Ok(builtin.map(Found::BuiltinRoutine).chain(stored.map(|f| Found::Function(Box::new(f.clone())))).collect())
            }
        }
    }

    /// Resolve one object address to a stored, user-owned object.
    fn grant_resolve(&self, snap: &CatalogSnapshot, addr: &ObjectAddress) -> Result<Found> {
        let data = self.data();
        let oid = addr.oid;
        match addr.class {
            ObjClass::Relation => {
                if let Some(r) = data.relations.get(&oid) {
                    return match r.kind {
                        RelKind::CompositeType => Err(not_grantable(&r.name, "a composite type")),
                        RelKind::Index | RelKind::PartitionedIndex => Err(not_grantable(&r.name, "an index")),
                        _ => Ok(Found::Relation(Box::new(r.clone()))),
                    };
                }
                if let Some(s) = data.sequences.get(&oid) {
                    return Ok(Found::Sequence(s.clone()));
                }
                if let Some(i) = data.indexes.get(&oid) {
                    return Err(not_grantable(&i.name, "an index"));
                }
                if let Some(r) = snap.relation(oid) {
                    if r.kind == RelKind::Toast {
                        // PG 18.7 `ExecGrant_Relation` allows grants on TOAST tables for their owner/superuser,
                        // but PGArbor synthesizes TOAST relations without ACL storage in `update_relation_acl`.
                        return Err(PgError::unimplemented("CAT-49", "privileges on a TOAST table"));
                    }
                    return Ok(Found::Relation(Box::new(r.clone())));
                }
                if let Some(s) = snap.sequence(oid) {
                    return Err(errors::system_catalog_permission(&s.name));
                }
                if let Some(i) = snap.index(oid) {
                    return Err(not_grantable(&i.name, "an index"));
                }
                Err(errors::cache_lookup_failed("relation", oid))
            }
            ObjClass::Type => {
                let governed_by = snap.privilege_type(oid);
                if governed_by != oid {
                    // PG `ExecGrant_Type_check`.
                    let is_multirange = snap.type_obj(oid).is_some_and(|t| matches!(t.def, TypeDef::Multirange { .. }))
                        || pgarbor_types::range::builtin_range_of_multirange(oid).is_some();
                    let (what, instead) = if is_multirange { ("multirange", "range") } else { ("array", "element") };
                    let e = PgError::new(SqlState(*b"0LP01"), format!("cannot set privileges of {what} types"));
                    return Err(e.with_hint(format!("Set the privileges of the {instead} type instead.")));
                }
                let missing = || errors::cache_lookup_failed("type", oid);
                let (owner, acl) = snap.type_owner_acl(oid).ok_or_else(missing)?;
                Ok(Found::Type(oid, snap.type_name(oid).ok_or_else(missing)?, owner, acl.cloned()))
            }
            ObjClass::Namespace => {
                if let Some(n) = data.namespaces.get(&oid) {
                    return Ok(Found::Namespace(n.clone()));
                }
                // The pg_namespace row of a built-in schema is compiled in; only its ACL is stored.
                snap.namespace(oid)
                    .map(|n| Found::BuiltinSchema(n.clone()))
                    .ok_or_else(|| errors::cache_lookup_failed("schema", oid))
            }
            ObjClass::Proc => {
                if let Some(f) = data.functions.get(&oid) {
                    return Ok(Found::Function(Box::new(f.clone())));
                }
                if snap.function(oid).is_some() {
                    return Err(errors::system_catalog_permission("pg_proc"));
                }
                // The pg_proc row of a built-in routine is compiled in; only its ACL is stored.
                if let Some(p) = pgarbor_types::catalog_data::builtin_proc(oid) {
                    return Ok(Found::BuiltinRoutine(p));
                }
                Err(errors::cache_lookup_failed("function", oid))
            }
            ObjClass::Database => {
                if let Some(d) = data.databases.get(&oid) {
                    return Ok(Found::Database(d.clone()));
                }
                if snap.database(oid).is_some() {
                    return Err(errors::system_catalog_permission("pg_database"));
                }
                Err(errors::cache_lookup_failed("database", oid))
            }
            ObjClass::Language => match self.ext_object(oid) {
                Some(ExtObject::Language(l)) => Ok(Found::Language(l)),
                // The pg_language row of a built-in language is compiled in; only its ACL is stored.
                _ => snap
                    .language(oid)
                    .map(Found::BuiltinLanguage)
                    .ok_or_else(|| errors::cache_lookup_failed("language", oid)),
            },
            ObjClass::ForeignDataWrapper => match self.ext_object(oid) {
                Some(ExtObject::ForeignDataWrapper(w)) => Ok(Found::ForeignDataWrapper(w)),
                _ => Err(errors::cache_lookup_failed("foreign-data wrapper", oid)),
            },
            ObjClass::ForeignServer => match self.ext_object(oid) {
                Some(ExtObject::ForeignServer(s)) => Ok(Found::ForeignServer(s)),
                _ => Err(errors::cache_lookup_failed("foreign server", oid)),
            },
            ObjClass::Tablespace => match snap.tablespace(oid) {
                Some(t) => Ok(Found::Tablespace(t.clone())),
                None => Err(errors::cache_lookup_failed("tablespace", oid)),
            },
            // Not GRANT targets (PG `ExecGrantStmt_oids` / `objectNamesToOids` reject them by grammar).
            other => Err(PgError::internal(format!("unrecognized GrantStmt.objtype for {other:?}"))),
        }
    }

    /// Apply the grant or revoke to one resolved object and store the new ACL(s).
    fn grant_one(&mut self, snap: &CatalogSnapshot, found: Found, spec: &GrantSpec, revoke: bool) -> Result<()> {
        if !spec.columns.is_empty() && !matches!(&found, Found::Relation(_) | Found::Sequence(_)) {
            return Err(PgError::new(
                SqlState(*b"0LP01"),
                "column privileges are only valid for relations",
            ));
        }
        match found {
            Found::LargeObject(oid, owner) => {
                let all = AclObject::LargeObject.all_privileges();
                let bits = requested_bits(spec.privileges, all, all, "large object")?;
                let current = large_object::get_acl(&*self.store, oid)?;
                let name = format!("large object {oid}");
                let kind = AclObject::LargeObject;
                let acl = self.grant_plain(snap, kind, &name, owner, current.as_ref(), bits, spec, revoke)?;
                large_object::put_acl(&mut *self.store, oid, acl.as_ref())
            }
            Found::Parameter(name, row) => {
                let kind = AclObject::Parameter;
                let bits = requested_bits(spec.privileges, kind.all_privileges(), kind.all_privileges(), "parameter")?;
                let owner = builtin::BOOTSTRAP_SUPERUSER;
                let current = row.as_ref().map(|r| &r.acl);
                let acl = self.grant_plain(snap, kind, &name, owner, current, bits, spec, revoke)?;
                self.store_parameter_acl(row.map(|r| r.oid), name, acl)
            }
            Found::Relation(rel) => self.grant_relation(snap, *rel, spec, revoke),
            Found::Sequence(seq) if !spec.columns.is_empty() => {
                self.grant_sequence_columns(snap, seq, spec, revoke)
            }
            Found::Sequence(seq) => {
                let bits = requested_bits(spec.privileges, acl_mode::ALL_SEQUENCE, acl_mode::ALL_SEQUENCE, "sequence")?;
                let acl = self.grant_plain(
                    snap,
                    AclObject::Sequence,
                    &seq.name,
                    seq.owner,
                    seq.acl.as_ref(),
                    bits,
                    spec,
                    revoke,
                )?;
                let mut col_acls: Vec<(i16, Option<Acl>)> = Vec::new();
                if revoke && (bits & acl_mode::SELECT) != 0 && !seq.column_acls.is_empty() {
                    let base_acl = acl::effective_acl(AclObject::Sequence, seq.owner, seq.acl.as_ref())?;
                    for &attnum in seq.column_acls.keys() {
                        if sequence_column_name(attnum).is_none() {
                            return Err(missing_column(attnum, &seq.name));
                        }
                        let ch = self.seq_column_acl_change(
                            snap,
                            &seq,
                            &base_acl,
                            attnum,
                            spec,
                            true,
                        )?;
                        col_acls.push((attnum, self.take_change(ch)));
                    }
                }
                self.update_sequence(seq.oid, |s| {
                    s.acl = acl;
                    for (attnum, col_acl) in col_acls {
                        s.set_column_acl(attnum, col_acl);
                    }
                    Ok(())
                })
            }
            Found::Type(oid, name, owner, current) => {
                let bits = requested_bits(spec.privileges, acl_mode::ALL_TYPE, acl_mode::ALL_TYPE, "type")?;
                let acl = self.grant_plain(snap, AclObject::Type, &name, owner, current.as_ref(), bits, spec, revoke)?;
                self.store_type_acl(oid, acl)
            }
            Found::Namespace(n) => {
                let bits = requested_bits(spec.privileges, acl_mode::ALL_SCHEMA, acl_mode::ALL_SCHEMA, "schema")?;
                let acl = self.grant_plain(
                    snap,
                    AclObject::Schema,
                    &n.name,
                    n.owner,
                    n.acl.as_ref(),
                    bits,
                    spec,
                    revoke,
                )?;
                self.update_namespace(n.oid, |x| {
                    x.acl = acl;
                    Ok(())
                })
            }
            Found::BuiltinSchema(n) => {
                let bits = requested_bits(spec.privileges, acl_mode::ALL_SCHEMA, acl_mode::ALL_SCHEMA, "schema")?;
                let kind = AclObject::Schema;
                let acl = self.grant_plain(snap, kind, &n.name, n.owner, n.acl.as_ref(), bits, spec, revoke)?;
                self.store_builtin_schema_acl(n.oid, n.owner, acl)
            }
            Found::Function(f) => {
                let word = if matches!(f.kind, FuncKind::Procedure) { "procedure" } else { "function" };
                let bits = requested_bits(spec.privileges, acl_mode::ALL_FUNCTION, acl_mode::ALL_FUNCTION, word)?;
                let acl = self.grant_plain(
                    snap,
                    AclObject::Function,
                    &f.name,
                    f.owner,
                    f.acl.as_ref(),
                    bits,
                    spec,
                    revoke,
                )?;
                self.update_function(f.oid, |x| {
                    x.acl = acl;
                    Ok(())
                })
            }
            Found::Language(mut l) => {
                let bits =
                    requested_bits(spec.privileges, acl_mode::ALL_LANGUAGE, acl_mode::ALL_LANGUAGE, "language")?;
                l.acl = self.grant_plain(
                    snap,
                    AclObject::Language,
                    &l.name,
                    l.owner,
                    l.acl.as_ref(),
                    bits,
                    spec,
                    revoke,
                )?;
                self.put_ext(ExtObject::Language(l))
            }
            Found::BuiltinLanguage(l) => {
                let bits =
                    requested_bits(spec.privileges, acl_mode::ALL_LANGUAGE, acl_mode::ALL_LANGUAGE, "language")?;
                let kind = AclObject::Language;
                let acl = self.grant_plain(snap, kind, &l.name, l.owner, l.acl.as_ref(), bits, spec, revoke)?;
                self.store_builtin_object_acl(ObjClass::Language, l.oid, acl)
            }
            Found::ForeignDataWrapper(mut w) => {
                let bits = requested_bits(spec.privileges, acl_mode::USAGE, acl_mode::USAGE, "foreign-data wrapper")?;
                let kind = AclObject::ForeignDataWrapper;
                w.acl = self.grant_plain(snap, kind, &w.name, w.owner, w.acl.as_ref(), bits, spec, revoke)?;
                self.put_ext(ExtObject::ForeignDataWrapper(w))
            }
            Found::ForeignServer(mut s) => {
                let bits = requested_bits(spec.privileges, acl_mode::USAGE, acl_mode::USAGE, "foreign server")?;
                let kind = AclObject::ForeignServer;
                s.acl = self.grant_plain(snap, kind, &s.name, s.owner, s.acl.as_ref(), bits, spec, revoke)?;
                self.put_ext(ExtObject::ForeignServer(s))
            }
            Found::BuiltinRoutine(p) => {
                let word = if p.kind == ProcKind::Procedure { "procedure" } else { "function" };
                let bits = requested_bits(spec.privileges, acl_mode::ALL_FUNCTION, acl_mode::ALL_FUNCTION, word)?;
                let current = snap.builtin_routine_acl(p.oid);
                let acl = self.grant_plain(
                    snap,
                    AclObject::Function,
                    p.name,
                    builtin::BOOTSTRAP_SUPERUSER,
                    current.as_ref(),
                    bits,
                    spec,
                    revoke,
                )?;
                if acl == current {
                    return Ok(());
                }
                self.put_ext(ExtObject::BuiltinRoutineAcl(BuiltinRoutineAcl { oid: p.oid, acl }))
            }
            Found::Database(d) => {
                let bits =
                    requested_bits(spec.privileges, acl_mode::ALL_DATABASE, acl_mode::ALL_DATABASE, "database")?;
                let acl = self.grant_plain(
                    snap,
                    AclObject::Database,
                    &d.name,
                    d.owner,
                    d.acl.as_ref(),
                    bits,
                    spec,
                    revoke,
                )?;
                self.update_database(d.oid, |x| {
                    x.acl = acl;
                    Ok(())
                })
            }
            Found::Tablespace(t) => {
                let kind = AclObject::Tablespace;
                let bits = requested_bits(spec.privileges, kind.all_privileges(), kind.all_privileges(), "tablespace")?;
                let acl = self.grant_plain(snap, kind, &t.name, t.owner, t.acl.as_ref(), bits, spec, revoke)?;
                self.update_tablespace(t.oid, |x| {
                    x.acl = acl;
                    Ok(())
                })
            }
        }
    }

    /// Store the changed `nspacl` (None = the default) of a built-in schema.
    pub(crate) fn store_builtin_schema_acl(&mut self, oid: Oid, owner: Oid, acl: Option<Acl>) -> Result<()> {
        let acl = match acl {
            Some(acl) => acl,
            None => acl::acldefault(AclObject::Schema, owner)?,
        };
        self.put_ext(ExtObject::BuiltinSchemaAcl(BuiltinSchemaAcl { oid, acl }))
    }

    /// Store the ACL (None = the default) of a built-in language or tablespace.
    pub(crate) fn store_builtin_object_acl(&mut self, class: ObjClass, oid: Oid, acl: Option<Acl>) -> Result<()> {
        match acl {
            Some(acl) => self.put_ext(ExtObject::BuiltinObjectAcl(BuiltinObjectAcl { class, oid, acl })),
            None if self.data().ext.contains_key(&oid) => self.remove(ObjKind::Ext, oid),
            None => Ok(()),
        }
    }

    /// Store `typacl` (None = the default) with the type, or apart for a type that has no stored row.
    pub(crate) fn store_type_acl(&mut self, oid: Oid, acl: Option<Acl>) -> Result<()> {
        if self.data().types.contains_key(&oid) {
            return self.update_type(oid, |t| {
                t.acl = acl;
                Ok(())
            });
        }
        match acl {
            Some(acl) => self.put_ext(ExtObject::TypeAcl(TypeAcl { oid, acl })),
            None if self.data().ext.contains_key(&oid) => self.remove(ObjKind::Ext, oid),
            None => Ok(()),
        }
    }

    /// Store the ACL of a configuration parameter: the row at `oid` or a new one. A default ACL has no row.
    pub(crate) fn store_parameter_acl(&mut self, oid: Option<Oid>, name: String, acl: Option<Acl>) -> Result<()> {
        match (oid, acl) {
            (Some(oid), None) => self.remove(ObjKind::ParameterAcl, oid),
            (None, None) => Ok(()),
            (oid, Some(acl)) => {
                let oid = match oid {
                    Some(oid) => oid,
                    None => self.new_oid()?,
                };
                self.put(CatalogObject::ParameterAcl(ParameterAcl { oid, name, acl }))
            }
        }
    }

    /// Relation (table, view, matview, ...): table-level privileges or column privileges.
    fn grant_relation(&mut self, snap: &CatalogSnapshot, rel: Relation, spec: &GrantSpec, revoke: bool) -> Result<()> {
        if !spec.columns.is_empty() {
            return self.grant_relation_columns(snap, rel, spec, revoke);
        }
        let bits = relation_bits(spec.privileges)?;
        let change = self.acl_change(snap, AclObject::Table, &rel.name, rel.owner, rel.acl.as_ref(), bits, spec, revoke)?;
        let table_acl = self.take_change(change);
        let mut col_acls: Vec<(i16, Option<Acl>)> = Vec::new();
        // A table-level REVOKE also revokes from every column, system columns included, and warns
        // about each one the grantor cannot revoke on (PG `expand_all_col_privileges`).
        if revoke && (bits & acl_mode::ALL_COLUMN) != 0 {
            let system = crate::model::SYSTEM_COLUMNS.iter().map(|(attnum, _)| *attnum);
            for attnum in system.chain(rel.columns.iter().map(|c| c.attnum)) {
                let Some((name, current)) = rel.column_acl(attnum) else { continue };
                let ch = self.column_acl_change(snap, &rel, name, current, bits & acl_mode::ALL_COLUMN, spec, true)?;
                let acl = self.take_change(ch);
                if current.is_some() {
                    col_acls.push((attnum, acl));
                }
            }
        }
        self.update_relation_acl(rel.oid, |r| {
            r.acl = table_acl;
            for (attnum, acl) in col_acls {
                r.set_column_acl(attnum, acl);
            }
            Ok(())
        })
    }

    /// `GRANT priv (cols) ON t` / `REVOKE priv (cols) ON t`: column ACLs only; the table ACL is
    /// untouched.
    fn grant_relation_columns(
        &mut self,
        snap: &CatalogSnapshot,
        rel: Relation,
        spec: &GrantSpec,
        revoke: bool,
    ) -> Result<()> {
        let bits = requested_bits(spec.privileges, acl_mode::ALL_COLUMN, acl_mode::ALL_COLUMN, "column")?;
        let mut attnums = spec.columns.clone();
        attnums.sort_unstable();
        attnums.dedup();
        let mut col_acls: Vec<(i16, Option<Acl>)> = Vec::with_capacity(attnums.len());
        for attnum in attnums {
            // Dropped columns are invisible to name lookup, so an attnum naming one is unknown here.
            let Some((name, current)) = rel.column_acl(attnum) else { return Err(missing_column(attnum, &rel.name)) };
            let change = self.column_acl_change(snap, &rel, name, current, bits, spec, revoke)?;
            let acl = self.take_change(change);
            col_acls.push((attnum, acl));
        }
        self.update_relation_acl(rel.oid, |r| {
            for (attnum, acl) in col_acls {
                r.set_column_acl(attnum, acl);
            }
            Ok(())
        })
    }

    /// `GRANT priv (cols) ON seq` / `REVOKE priv (cols) ON seq` (PG 18.7 `aclchk.c:2059-2074`):
    /// warns on non-SELECT privileges, masks to `ACL_SELECT`, and stores per-column ACLs.
    fn grant_sequence_columns(
        &mut self,
        snap: &CatalogSnapshot,
        seq: Sequence,
        spec: &GrantSpec,
        revoke: bool,
    ) -> Result<()> {
        let mut bits = requested_bits(spec.privileges, acl_mode::ALL_COLUMN, acl_mode::ALL_COLUMN, "column")?;
        if bits & !acl_mode::SELECT != 0 {
            self.notice(
                PgError::new(
                    SqlState(*b"0LP01"),
                    format!("sequence \"{}\" only supports SELECT column privileges", seq.name),
                )
                .with_severity(Severity::Warning),
            );
            bits &= acl_mode::SELECT;
        }
        let mut attnums = spec.columns.clone();
        attnums.sort_unstable();
        attnums.dedup();
        if bits == 0 {
            for attnum in attnums {
                if sequence_column_name(attnum).is_none() {
                    return Err(missing_column(attnum, &seq.name));
                }
            }
            return Ok(());
        }
        let base_acl = acl::effective_acl(AclObject::Sequence, seq.owner, seq.acl.as_ref())?;
        let mut col_acls: Vec<(i16, Option<Acl>)> = Vec::with_capacity(attnums.len());
        for attnum in attnums {
            if sequence_column_name(attnum).is_none() {
                return Err(missing_column(attnum, &seq.name));
            }
            let ch = self.seq_column_acl_change(snap, &seq, &base_acl, attnum, spec, revoke)?;
            col_acls.push((attnum, self.take_change(ch)));
        }
        self.update_sequence(seq.oid, |s| {
            for (attnum, acl) in col_acls {
                s.set_column_acl(attnum, acl);
            }
            Ok(())
        })
    }

    fn seq_column_acl_change(
        &self,
        snap: &CatalogSnapshot,
        seq: &Sequence,
        base_acl: &Acl,
        attnum: i16,
        spec: &GrantSpec,
        revoke: bool,
    ) -> Result<AclChange> {
        let column = sequence_column_name(attnum).ok_or_else(|| missing_column(attnum, &seq.name))?;
        let req = AclRequest {
            snapshot: snap,
            kind: AclObject::Column,
            object_name: column,
            owner: seq.owner,
            current: seq.column_acl(attnum),
            caller: self.current_user(),
            grantor: spec.grantor,
            privileges: acl_mode::SELECT,
            all: spec.privileges == PrivilegeSet::All,
            grantees: &spec.grantees,
            grant_option: spec.grant_option,
            cascade: spec.cascade,
        };
        acl::column_privileges(&req, !revoke, &seq.name, base_acl)
    }

    /// Non-relation objects: one ACL change, returning the new stored ACL.
    #[allow(clippy::too_many_arguments)]
    fn grant_plain(
        &mut self,
        snap: &CatalogSnapshot,
        kind: AclObject,
        name: &str,
        owner: Oid,
        current: Option<&Acl>,
        privileges: u32,
        spec: &GrantSpec,
        revoke: bool,
    ) -> Result<Option<Acl>> {
        let change = self.acl_change(snap, kind, name, owner, current, privileges, spec, revoke)?;
        Ok(self.take_change(change))
    }

    /// Run `acl::grant_privileges` / `acl::revoke_privileges` for one object.
    #[allow(clippy::too_many_arguments)]
    fn acl_change(
        &self,
        snap: &CatalogSnapshot,
        kind: AclObject,
        name: &str,
        owner: Oid,
        current: Option<&Acl>,
        privileges: u32,
        spec: &GrantSpec,
        revoke: bool,
    ) -> Result<AclChange> {
        let req = AclRequest {
            snapshot: snap,
            kind,
            object_name: name,
            owner,
            current,
            caller: self.current_user(),
            grantor: spec.grantor,
            privileges,
            all: spec.privileges == PrivilegeSet::All,
            grantees: &spec.grantees,
            grant_option: spec.grant_option,
            cascade: spec.cascade,
        };
        if revoke {
            acl::revoke_privileges(&req)
        } else {
            acl::grant_privileges(&req)
        }
    }

    /// [`Self::acl_change`] for one column of `rel`.
    #[allow(clippy::too_many_arguments)]
    fn column_acl_change(
        &self,
        snap: &CatalogSnapshot,
        rel: &Relation,
        column: &str,
        current: Option<&Acl>,
        privileges: u32,
        spec: &GrantSpec,
        revoke: bool,
    ) -> Result<AclChange> {
        let table_acl = acl::effective_acl(AclObject::Table, rel.owner, rel.acl.as_ref())?;
        let req = AclRequest {
            snapshot: snap,
            kind: AclObject::Column,
            object_name: column,
            owner: rel.owner,
            current,
            caller: self.current_user(),
            grantor: spec.grantor,
            privileges,
            all: spec.privileges == PrivilegeSet::All,
            grantees: &spec.grantees,
            grant_option: spec.grant_option,
            cascade: spec.cascade,
        };
        acl::column_privileges(&req, !revoke, &rel.name, &table_acl)
    }

    /// Queue the WARNINGs of an ACL change as notices and return the new ACL.
    fn take_change(&mut self, change: AclChange) -> Option<Acl> {
        let AclChange { acl, warnings } = change;
        for w in warnings {
            self.notice(w);
        }
        acl
    }
}

#[cfg(test)]
#[path = "grant_tests.rs"]
mod tests;

#[cfg(test)]
mod sequence_col_priv_tests {
    use super::*;
    use crate::testing;

    #[test]
    fn sequence_column_privileges_select_warns_and_masks() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let mut seq_oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let spec = CreateSequenceSpec {
                namespace: 2200,
                name: "s_col".into(),
                owner: 10,
                persistence: Persistence::Permanent,
                options: SequenceOptions::default(),
                owned_by: None,
                if_not_exists: false,
            };
            seq_oid = t.create_sequence(&spec)?.expect("created sequence");
            Ok(())
        })?;
        let grant = |privs: PrivilegeSet, cols: Vec<i16>| GrantSpec {
            target: GrantTarget::Object(ObjectAddress::relation(seq_oid)),
            privileges: privs,
            grantees: vec![0],
            grant_option: false,
            grantor: 10,
            columns: cols,
            cascade: false,
        };
        // Non-SELECT emits WARNING 0LP01 and stores nothing when masked bits are 0.
        let (res, env) = testing::run(&mut kv, &env, |t| {
            t.grant_object_privileges(&grant(PrivilegeSet::Bits(acl_mode::UPDATE), vec![1]), false)
        })?;
        assert!(res.outcome.notices.iter().any(|n| {
            n.severity == Severity::Warning
                && n.sqlstate == SqlState(*b"0LP01")
                && n.message == "sequence \"s_col\" only supports SELECT column privileges"
        }));
        assert!(env.snapshot().sequence(seq_oid).expect("seq").column_acls.is_empty());

        // SELECT | UPDATE warns and masks to SELECT on `last_value` (attnum 1).
        let (res, env) = testing::run(&mut kv, &env, |t| {
            t.grant_object_privileges(&grant(PrivilegeSet::Bits(acl_mode::SELECT | acl_mode::UPDATE), vec![1]), false)
        })?;
        assert!(res.outcome.notices.iter().any(|n| n.sqlstate == SqlState(*b"0LP01")));
        let stored = env.snapshot().sequence(seq_oid).expect("seq").column_acl(1).cloned().expect("col acl");
        assert!(stored.iter().any(|i| i.grantee == 0 && (i.privileges & acl_mode::SELECT) != 0 && (i.privileges & acl_mode::UPDATE) == 0));

        // Invalid column number is rejected with 42703.
        let err = testing::run(&mut kv, &env, |t| {
            t.grant_object_privileges(&grant(PrivilegeSet::Bits(acl_mode::SELECT), vec![4]), false)
        })
        .unwrap_err();
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);

        // Sequence-level REVOKE SELECT clears column-level SELECT too.
        let (_, env) = testing::run(&mut kv, &env, |t| {
            t.grant_object_privileges(&grant(PrivilegeSet::Bits(acl_mode::SELECT), Vec::new()), true)
        })?;
        assert!(env.snapshot().sequence(seq_oid).expect("seq").column_acl(1).is_none());
        Ok(())
    }
}
