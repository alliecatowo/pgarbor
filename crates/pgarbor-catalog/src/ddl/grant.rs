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
use pgarbor_common::{Oid, PgError, Result, SqlState};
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

/// A target object resolved for a privilege change (owned copy of the stored object).
enum Found {
    Relation(Relation),
    Sequence(Sequence),
    /// OID, name, owner and current ACL.
    Type(Oid, String, Oid, Option<Acl>),
    Namespace(Namespace),
    BuiltinSchema(Namespace),
    Function(Function),
    BuiltinRoutine(&'static BuiltinProc),
    BuiltinLanguage(Language),
    Tablespace(&'static builtin::BuiltinTablespace),
    Database(Database),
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
                    return Ok(system.filter_map(|r| snap.relation(r.oid)).map(|r| Found::Relation(r.clone())).collect());
                }
                Ok(data
                    .relations
                    .values()
                    .filter(|r| {
                        r.namespace == *ns
                            && matches!(
                                r.kind,
                                RelKind::Table
                                    | RelKind::View
                                    | RelKind::MatView
                                    | RelKind::PartitionedTable
                                    | RelKind::ForeignTable
                            )
                    })
                    .map(|r| Found::Relation(r.clone()))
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
                Ok(builtin.map(Found::BuiltinRoutine).chain(stored.map(|f| Found::Function(f.clone()))).collect())
            }
        }
    }

    /// The tables of a schema must be those of a user schema: system relations have no ACL storage.
    fn grant_check_schema(&self, snap: &CatalogSnapshot, ns: Oid) -> Result<()> {
        if self.data().namespaces.contains_key(&ns) {
            return Ok(());
        }
        match snap.namespace(ns) {
            Some(n) => Err(errors::system_catalog_permission(&n.name)),
            None => Err(errors::cache_lookup_failed("schema", ns)),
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
                        _ => Ok(Found::Relation(r.clone())),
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
                        return Err(PgError::unimplemented("CAT-49", "privileges on a TOAST table"));
                    }
                    return Ok(Found::Relation(r.clone()));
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
                    return Ok(Found::Function(f.clone()));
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
            // The two tablespaces are compiled in; only their ACL is stored.
            ObjClass::Tablespace => builtin::TABLESPACES
                .iter()
                .find(|t| t.oid == oid)
                .map(Found::Tablespace)
                .ok_or_else(|| errors::cache_lookup_failed("tablespace", oid)),
            // Not GRANT targets (PG `ExecGrantStmt_oids` / `objectNamesToOids` reject them by grammar).
            other => Err(PgError::internal(format!("unrecognized GrantStmt.objtype for {other:?}"))),
        }
    }

    /// Apply the grant or revoke to one resolved object and store the new ACL(s).
    fn grant_one(&mut self, snap: &CatalogSnapshot, found: Found, spec: &GrantSpec, revoke: bool) -> Result<()> {
        if !spec.columns.is_empty() {
            match &found {
                Found::Relation(_) => {}
                Found::Sequence(_) => {
                    return Err(PgError::unimplemented("CAT-21", "column privileges on sequences"));
                }
                _ => {
                    return Err(PgError::new(
                        SqlState(*b"0LP01"),
                        "column privileges are only valid for relations",
                    ));
                }
            }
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
            Found::Relation(rel) => self.grant_relation(snap, rel, spec, revoke),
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
                self.update_sequence(seq.oid, |s| {
                    s.acl = acl;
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
            Found::Tablespace(t) => {
                let kind = AclObject::Tablespace;
                let bits = requested_bits(spec.privileges, kind.all_privileges(), kind.all_privileges(), "tablespace")?;
                let current = snap.builtin_object_acl(t.oid);
                let acl = self.grant_plain(snap, kind, t.name, t.owner, current, bits, spec, revoke)?;
                self.store_builtin_object_acl(ObjClass::Tablespace, t.oid, acl)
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
            let system: &[(i16, &str)] = if rel.kind.has_system_columns() {
                &[(-6, "tableoid"), (-5, "cmax"), (-4, "xmax"), (-3, "cmin"), (-2, "xmin"), (-1, "ctid")]
            } else {
                &[]
            };
            let system = system.iter().map(|&(attnum, name)| (attnum, name, None));
            let user = rel
                .columns
                .iter()
                .filter(|c| c.is_visible() && c.attnum > 0)
                .map(|c| (c.attnum, c.name.as_str(), c.acl.as_ref()));
            for (attnum, name, current) in system.chain(user) {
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
                if let Some(c) = r.columns.iter_mut().find(|c| c.attnum == attnum) {
                    c.acl = acl;
                }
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
            if attnum == 0 {
                // PG `expand_col_privileges`: the binder never yields attnum 0.
                return Err(PgError::internal("column number out of range"));
            }
            if attnum < 0 {
                // System-column ACLs need per-attribute storage for pg_attribute system rows, which
                // the v1 relation model does not carry.
                return Err(PgError::unimplemented("CAT-21", "privileges on system columns"));
            }
            // Dropped columns are invisible to name lookup, so an attnum naming one is unknown here.
            let col = match rel.columns.iter().find(|c| c.attnum == attnum) {
                Some(c) if c.is_visible() => c,
                _ => return Err(missing_column(attnum, &rel.name)),
            };
            let change = self.column_acl_change(snap, &rel, &col.name, col.acl.as_ref(), bits, spec, revoke)?;
            let acl = self.take_change(change);
            col_acls.push((attnum, acl));
        }
        self.update_relation_acl(rel.oid, |r| {
            for (attnum, acl) in col_acls {
                if let Some(c) = r.columns.iter_mut().find(|c| c.attnum == attnum) {
                    c.acl = acl;
                }
            }
            Ok(())
        })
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
mod tests {
    use super::*;
    use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
    use crate::testing;
    use crate::env::CatalogEnv;
    use crate::search_path::ResolvedSearchPath;
    use pgarbor_types::TypeId;

    const POSTGRES: Oid = 10;
    const PUBLIC: Oid = 0;

    fn table_spec(name: &str) -> CreateTableSpec {
        CreateTableSpec {
            namespace: 2200,
            name: name.to_string(),
            owner: POSTGRES,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::of(23))],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        }
    }

    fn grant_spec(target: GrantTarget, privileges: PrivilegeSet, grantees: Vec<Oid>, columns: Vec<i16>) -> GrantSpec {
        GrantSpec {
            target,
            privileges,
            grantees,
            grant_option: false,
            grantor: POSTGRES,
            columns,
            cascade: false,
        }
    }

    fn table_oid(env: &crate::env::CatalogEnv, name: &str) -> Result<Oid> {
        env.snapshot()
            .data()
            .relations
            .values()
            .find(|r| r.name == name)
            .map(|r| r.oid)
            .ok_or_else(|| PgError::internal(format!("no relation {name}")))
    }

    fn stored_acl(env: &crate::env::CatalogEnv, oid: Oid) -> Result<Option<Acl>> {
        env.snapshot()
            .relation(oid)
            .map(|r| r.acl.clone())
            .ok_or_else(|| PgError::internal("relation missing"))
    }

    fn column_acl(env: &CatalogEnv, oid: Oid, attnum: i16) -> Result<Option<Acl>> {
        env.snapshot()
            .relation(oid)
            .and_then(|r| r.columns.iter().find(|c| c.attnum == attnum))
            .map(|c| c.acl.clone())
            .ok_or_else(|| PgError::internal("column missing"))
    }

    fn expect_err<T>(res: Result<T>) -> Result<PgError> {
        match res {
            Ok(_) => Err(PgError::internal("expected an error")),
            Err(e) => Ok(e),
        }
    }

    #[test]
    fn privilege_names_follow_pg_bit_order() {
        assert_eq!(priv_name(acl_mode::SELECT), "SELECT");
        assert_eq!(priv_name(acl_mode::USAGE | acl_mode::CREATE), "USAGE");
        assert_eq!(priv_name(acl_mode::CREATE_TEMP), "TEMP");
        assert_eq!(priv_name(acl_mode::ALTER_SYSTEM), "ALTER SYSTEM");
        assert_eq!(priv_name(acl_mode::MAINTAIN), "MAINTAIN");
    }

    #[test]
    fn relation_bits_follow_pg_kind_checks() -> Result<()> {
        assert_eq!(relation_bits(PrivilegeSet::All)?, acl_mode::ALL_RELATION);
        assert_eq!(relation_bits(PrivilegeSet::Bits(acl_mode::SELECT | acl_mode::UPDATE))?, acl_mode::SELECT | acl_mode::UPDATE);
        let err = expect_err(relation_bits(PrivilegeSet::Bits(acl_mode::USAGE)))?;
        assert_eq!(err.sqlstate.0, *b"0LP01");
        assert_eq!(err.message, "invalid privilege type USAGE for table");
        let err = expect_err(relation_bits(PrivilegeSet::Bits(acl_mode::CREATE)))?;
        assert_eq!(err.message, "invalid privilege type CREATE for relation");
        Ok(())
    }

    #[test]
    fn sequence_rejects_insert_with_0lp01() -> Result<()> {
        let err = expect_err(requested_bits(
            PrivilegeSet::Bits(acl_mode::INSERT),
            acl_mode::ALL_SEQUENCE,
            acl_mode::ALL_SEQUENCE,
            "sequence",
        ))?;
        assert_eq!(err.sqlstate.0, *b"0LP01");
        assert_eq!(err.message, "invalid privilege type INSERT for sequence");
        Ok(())
    }

    #[test]
    fn grant_by_non_owner_without_grant_option_is_42501() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
        let oid = table_oid(&env, "t")?;
        // Role 4242 is not in the catalog, holds no privileges and is not the owner.
        let stranger = CatalogEnv::with_resolved(env.snapshot().clone(), ResolvedSearchPath::builtin_default(), 4242);
        let mut spec = grant_spec(
            GrantTarget::Object(ObjectAddress::relation(oid)),
            PrivilegeSet::Bits(acl_mode::SELECT),
            vec![PUBLIC],
            Vec::new(),
        );
        // No GRANTED BY: the grantor is the current user (PG `ExecuteGrantStmt`, only a named
        // grantor is checked against GetUserId()). A grantor of POSTGRES here would trip the
        // "grantor must be current user" check (0LP01) before the privilege check (42501).
        spec.grantor = 4242;
        let err = expect_err(testing::run(&mut kv, &stranger, |t| t.grant_object_privileges(&spec, false)))?;
        assert_eq!(err.sqlstate.0, *b"42501");
        assert_eq!(err.message, "permission denied for table t");
        Ok(())
    }

    #[test]
    fn revoking_table_privilege_clears_column_grants() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
        let oid = table_oid(&env, "t")?;
        let col_spec = grant_spec(
            GrantTarget::Object(ObjectAddress::relation(oid)),
            PrivilegeSet::Bits(acl_mode::SELECT),
            vec![PUBLIC],
            vec![1],
        );
        let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&col_spec, false))?;
        assert!(column_acl(&env, oid, 1)?.is_some());
        let tbl_spec = grant_spec(
            GrantTarget::Object(ObjectAddress::relation(oid)),
            PrivilegeSet::Bits(acl_mode::SELECT),
            vec![PUBLIC],
            Vec::new(),
        );
        let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&tbl_spec, true))?;
        assert_eq!(column_acl(&env, oid, 1)?, None);
        Ok(())
    }

    #[test]
    fn grant_select_to_public_then_revoke_to_default() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
        let oid = table_oid(&env, "t")?;
        let spec = grant_spec(
            GrantTarget::Object(ObjectAddress::relation(oid)),
            PrivilegeSet::Bits(acl_mode::SELECT),
            vec![PUBLIC],
            Vec::new(),
        );
        let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&spec, false))?;
        // Acceptance: the default ACL plus `=r/postgres`, PUBLIC item appended after the owner item.
        let mut expected = acl::acldefault(AclObject::Table, POSTGRES)?;
        expected.push(AclItem { grantee: PUBLIC, grantor: POSTGRES, privileges: acl_mode::SELECT, grant_options: 0 });
        assert_eq!(stored_acl(&env, oid)?, Some(expected));

        let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&spec, true))?;
        // Written out from then on, although it is the default.
        assert_eq!(stored_acl(&env, oid)?, Some(acl::acldefault(AclObject::Table, POSTGRES)?));
        Ok(())
    }

    #[test]
    fn usage_on_table_is_0lp01() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
        let oid = table_oid(&env, "t")?;
        let spec = grant_spec(
            GrantTarget::Object(ObjectAddress::relation(oid)),
            PrivilegeSet::Bits(acl_mode::USAGE),
            vec![PUBLIC],
            Vec::new(),
        );
        let err = match testing::run(&mut kv, &env, |t| t.grant_object_privileges(&spec, false)) {
            Ok(_) => return Err(PgError::internal("GRANT USAGE ON table must fail")),
            Err(e) => e,
        };
        assert_eq!(err.sqlstate.0, *b"0LP01");
        assert_eq!(err.message, "invalid privilege type USAGE for table");
        Ok(())
    }

    #[test]
    fn all_tables_in_schema_covers_user_tables() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t1")).map(|_| ()))?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t2")).map(|_| ()))?;
        let spec = grant_spec(
            GrantTarget::AllTablesInSchema(2200),
            PrivilegeSet::Bits(acl_mode::SELECT),
            vec![PUBLIC],
            Vec::new(),
        );
        let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&spec, false))?;
        for name in ["t1", "t2"] {
            let oid = table_oid(&env, name)?;
            assert!(stored_acl(&env, oid)?.is_some(), "{name} should carry the grant");
        }
        Ok(())
    }

    #[test]
    fn column_grant_leaves_table_acl_alone() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
        let oid = table_oid(&env, "t")?;
        let spec = grant_spec(
            GrantTarget::Object(ObjectAddress::relation(oid)),
            PrivilegeSet::Bits(acl_mode::SELECT),
            vec![PUBLIC],
            vec![1],
        );
        let (_, env) = testing::run(&mut kv, &env, |t| t.grant_object_privileges(&spec, false))?;
        assert_eq!(stored_acl(&env, oid)?, None);
        let col = env
            .snapshot()
            .relation(oid)
            .and_then(|r| r.columns.iter().find(|c| c.attnum == 1).and_then(|c| c.acl.clone()))
            .ok_or_else(|| PgError::internal("column acl missing"))?;
        assert!(col.iter().any(|i| i.grantee == PUBLIC && i.privileges == acl_mode::SELECT));
        Ok(())
    }
}
