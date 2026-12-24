//! COMMENT ON, generic ALTER ... OWNER TO dispatch, REASSIGN OWNED, DROP OWNED. Lease CAT-20.
//! PG sources: `commands/comment.c` (`CommentObject`, `CreateComments`), `catalog/aclchk.c`
//! (`shdepReassignOwned` via `pg_shdepend.c`: `shdepReassignOwned`, `shdepDropOwned`),
//! `commands/alter.c` (`ExecAlterOwnerStmt`).
//!
//! ## COMMENT ON
//! Descriptions are persisted as `DescriptionKey{objoid, classoid, objsubid}` -> text
//! (`CatalogTxn::set_description`). Mapping from [`ObjectAddress`]:
//! | address | classoid | objoid | objsubid |
//! |---|---|---|---|
//! | table/view/matview/index/sequence/composite | 1259 | relation oid | 0 |
//! | column | 1259 | relation oid | attnum |
//! | constraint (table or domain) | 2606 | constraint oid | 0 |
//! | type/domain | 1247 | type oid | 0 |
//! | function/procedure | 1255 | function oid | 0 |
//! | schema | 2615 | oid | 0 |
//! | role | 1260 | oid | 0 (PG keeps these in pg_shdescription; same key shape here) |
//! | database | 1262 | oid | 0 |
//! | attrdef (default) | not commentable (42809) | | |
//! `text = None` or `Some("")` deletes the comment (PG: `COMMENT ON ... IS NULL` or `''` removes it).
//! Requires ownership (`require_owner`, 42501 `must be owner of table t`); for columns: owner of the
//! table; system (pg_catalog) objects: superuser only (comments on builtin objects override the
//! compiled-in description; deleting the override re-exposes the builtin text, a documented
//! divergence from PG which would have no comment). Unknown column on a table -> 42703.
//! COMMENT ON CONSTRAINT needs `(table, name)` resolution (binder) - pass the constraint address.
//! Comments disappear when their object is dropped (`drop.rs` calls `clear_descriptions`).
//!
//! ## Ownership dispatch
//! [`CatalogTxn::alter_owner`] routes an address to the typed operation:
//! relation (table, view, matview, sequence, composite) -> `alter_relation_owner`; index -> 42809
//! `cannot change owner of index "i"` HINT `Change the ownership of the index's table instead.`;
//! type/domain -> `alter_type_owner`; function -> `alter_function_owner`; schema/database by OID
//! (looked up to names) -> `alter_schema_owner` / `alter_database_owner`. Unknown -> XX000
//! `cache lookup failed`.
//!
//! ## REASSIGN OWNED BY old TO new
//! Every object whose owner is in `old_roles` gets `new_owner`, in this order: schemas, relations
//! (+ their indexes and owned sequences, which follow the table), types, functions, databases;
//! each owner change rewrites that object's own ACL (`acl::aclnewowner`). Grants to or by
//! `old_roles` on objects they do not own, and their default privileges, stay. Permission: the privileges of
//! `old_roles` and of `new_owner` (42501 `permission denied to reassign objects` DETAIL `Only roles with
//! privileges of role "r" may reassign objects owned by it.`). Roles that own nothing are skipped. The objects of
//! `postgres` and of the predefined roles belong to the system: naming such a role is 2BP01.
//!
//! ## DROP OWNED BY roles [CASCADE]
//! Drops every object owned by the roles (through `drop_objects` with the given behavior, so dependent
//! objects follow the usual RESTRICT/CASCADE rules), then revokes every privilege granted to the
//! roles (`acl::revoke_privileges` per object, always cascading) and
//! removes memberships they hold/granted (not the roles themselves). Owned schemas ARE dropped (as PG
//! does); the database itself is never dropped. Permission as REASSIGN.
use crate::ownership;
use crate::acl::{aclnewowner, revoke_privileges, AclObject, AclRequest, RoleGraph};
use crate::builtin;
use crate::depend::{self, SharedDepKind};
use crate::errors;
use crate::model::*;
use crate::snapshot::{CatalogSnapshot, ClassRef};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::collections::BTreeSet;

/// The ACL-bearing object a privilege revocation works on: where its ACL lives and what it is called.
struct AclSlot {
    /// Whole-object address (sub_id cleared).
    addr: ObjectAddress,
    owner: Oid,
    kind: AclObject,
    name: String,
    acl: Option<Acl>,
}

/// Name of a role for messages (XX000 when the OID is unknown).
fn role_name(snap: &CatalogSnapshot, oid: Oid) -> Result<String> {
    snap.role_name(oid).map(str::to_string).ok_or_else(|| errors::cache_lookup_failed("role", oid))
}

/// Existence check for an address (builtin objects that the snapshot does not index are accepted
/// when they are pinned OIDs, see the module notes in the report).
fn ensure_exists(snap: &CatalogSnapshot, addr: &ObjectAddress) -> Result<()> {
    let (found, what) = match addr.class {
        ObjClass::Relation => (snap.class(addr.oid).is_some(), "relation"),
        ObjClass::Type => (snap.user_type(addr.oid).is_some() || addr.is_pinned(), "type"),
        ObjClass::Namespace => {
            (snap.namespace(addr.oid).is_some() || builtin::builtin_namespace(addr.oid).is_some(), "namespace")
        }
        ObjClass::Constraint => (snap.constraint(addr.oid).is_some(), "constraint"),
        ObjClass::Proc => (snap.function(addr.oid).is_some() || addr.is_pinned(), "function"),
        ObjClass::Trigger => (snap.trigger(addr.oid).is_some(), "trigger"),
        ObjClass::Role => (snap.role(addr.oid).is_some() || builtin::builtin_role(addr.oid).is_some(), "role"),
        ObjClass::Database => {
            (snap.database(addr.oid).is_some() || builtin::builtin_database(addr.oid).is_some(), "database")
        }
        ObjClass::Tablespace => (snap.tablespace(addr.oid).is_some(), "tablespace"),
        _ => (true, "object"),
    };
    if found {
        Ok(())
    } else {
        Err(errors::cache_lookup_failed(what, addr.oid))
    }
}

/// 42703 for a column address whose attnum is not a live column of the relation.
fn ensure_column_live(snap: &CatalogSnapshot, addr: &ObjectAddress) -> Result<()> {
    let attnum = addr.sub_id as i16;
    let live = if attnum < 0 {
        // A system column (ctid, xmin, ...) is commentable where the relation has rows of its own (PG 18.6).
        snap.relation(addr.oid).is_some_and(|r| r.kind.has_system_columns())
            && SYSTEM_COLUMNS.iter().any(|(n, _)| *n == attnum)
    } else {
        snap.relation(addr.oid).and_then(|r| r.column(attnum)).is_some_and(|c| !c.dropped)
    };
    if live {
        Ok(())
    } else {
        Err(PgError::new(SqlState::UNDEFINED_COLUMN, format!("column {} of relation {} does not exist", attnum, addr.oid)))
    }
}

impl<'a> CatalogTxn<'a> {
    /// COMMENT ON (module docs).
    // CONTRACT
    pub fn comment_on(&mut self, addr: &ObjectAddress, text: Option<&str>) -> Result<()> {
        let key = Self::description_key_for(addr)
            .ok_or_else(|| PgError::new(SqlState::WRONG_OBJECT_TYPE, "cannot comment on this object type"))?;
        let snap = self.snapshot()?;
        ensure_exists(&snap, addr)?;
        if addr.is_column() {
            ensure_column_live(&snap, addr)?;
        }
        self.require_owner(addr)?;
        // Roles have their own rule, which holds for predefined roles too.
        if addr.is_pinned() && addr.class != ObjClass::Role && !self.current_is_superuser(&snap) {
            return Err(ownership::not_owner(&self.env()?, addr, None)?);
        }
        // Empty text deletes the row (handled by set_description).
        self.set_description(key, text)
    }

    /// The `DescriptionKey` for an address (module docs table); `None` for non-commentable classes.
    pub fn description_key_for(addr: &ObjectAddress) -> Option<DescriptionKey> {
        let classoid = match addr.class {
            ObjClass::Relation | ObjClass::Type | ObjClass::Proc | ObjClass::Namespace | ObjClass::Constraint
            | ObjClass::Role | ObjClass::Database | ObjClass::Trigger | ObjClass::EventTrigger | ObjClass::Publication | ObjClass::Subscription
            | ObjClass::Conversion | ObjClass::Rewrite | ObjClass::Policy | ObjClass::AccessMethod
            | ObjClass::TsConfig | ObjClass::TsDictionary | ObjClass::TsParser | ObjClass::TsTemplate | ObjClass::Language | ObjClass::ForeignDataWrapper
            | ObjClass::ForeignServer | ObjClass::Tablespace | ObjClass::Statistic => addr.class.classid(),
            _ => return None,
        };
        Some(DescriptionKey { objoid: addr.oid, classoid, objsubid: addr.sub_id })
    }

    /// ALTER ... OWNER TO dispatch (module docs).
    // CONTRACT
    pub fn alter_owner(&mut self, addr: &ObjectAddress, new_owner: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        ensure_exists(&snap, addr)?;
        match addr.class {
            ObjClass::Relation => match snap.class(addr.oid) {
                Some(ClassRef::Index(oid)) | Some(ClassRef::SystemIndex(oid)) => {
                    let name = snap
                        .class_identity(oid)
                        .map(|(_, n, _)| n.to_string())
                        .unwrap_or_else(|| oid.to_string());
                    Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("cannot change owner of index \"{name}\""))
                        .with_hint("Change the ownership of the index's table instead."))
                }
                Some(ClassRef::Relation(oid)) | Some(ClassRef::Sequence(oid)) => self.alter_relation_owner(oid, new_owner),
                None => Err(errors::cache_lookup_failed("relation", addr.oid)),
            },
            ObjClass::Type => self.alter_type_owner(addr.oid, new_owner),
            ObjClass::Proc => self.alter_function_owner(addr.oid, new_owner),
            ObjClass::Namespace => {
                let name = snap
                    .namespace(addr.oid)
                    .map(|n| n.name.clone())
                    .ok_or_else(|| errors::cache_lookup_failed("namespace", addr.oid))?;
                self.alter_schema_owner(&name, new_owner)
            }
            ObjClass::Database => {
                let name = snap
                    .database(addr.oid)
                    .map(|d| d.name.clone())
                    .ok_or_else(|| errors::cache_lookup_failed("database", addr.oid))?;
                self.alter_database_owner(&name, new_owner)
            }
            ObjClass::Tablespace => self.alter_tablespace_owner(addr.oid, new_owner),
            other => Err(PgError::internal(format!("unrecognized object class {other:?} for ALTER OWNER"))),
        }
    }

    /// REASSIGN OWNED BY old_roles TO new_owner.
    // CONTRACT
    pub fn reassign_owned(&mut self, old_roles: &[Oid], new_owner: Oid) -> Result<()> {
        self.check_reassign_permission(old_roles, Some(new_owner))?;

        // 1. schemas (PG order: schemas, relations, types, functions, databases).
        let schemas: Vec<String> = self
            .data()
            .namespaces
            .values()
            .filter(|n| old_roles.contains(&n.owner))
            .map(|n| n.name.clone())
            .collect();
        for name in schemas {
            self.alter_schema_owner(&name, new_owner)?;
        }

        // 2. relations and sequences. Changing a table's owner also moves its owned sequences, so each
        // candidate is re-checked against the current owner before its turn.
        let rels: Vec<Oid> =
            self.data().relations.values().filter(|r| old_roles.contains(&r.owner)).map(|r| r.oid).collect();
        let seqs: Vec<Oid> =
            self.data().sequences.values().filter(|s| old_roles.contains(&s.owner)).map(|s| s.oid).collect();
        for oid in rels.into_iter().chain(seqs) {
            if self.relation_like_owner(oid).is_some_and(|o| old_roles.contains(&o)) {
                self.change_relation_owner(oid, new_owner, false)?;
            }
        }

        // 3. indexes follow their table: PG never reassigns an index on its own.
        let idxs: Vec<Oid> =
            self.data().indexes.values().filter(|i| old_roles.contains(&i.owner)).map(|i| i.oid).collect();
        for oid in idxs {
            if self.relation_like_owner(oid).is_some_and(|o| old_roles.contains(&o)) {
                self.update_index(oid, |i| {
                    i.owner = new_owner;
                    Ok(())
                })?;
            }
        }

        // 4. types, functions, databases.
        let types: Vec<Oid> = self.data().types.values().filter(|t| old_roles.contains(&t.owner)).map(|t| t.oid).collect();
        for oid in types {
            self.change_type_owner(oid, new_owner, false)?;
        }
        let funcs: Vec<Oid> =
            self.data().functions.values().filter(|f| old_roles.contains(&f.owner)).map(|f| f.oid).collect();
        for oid in funcs {
            self.alter_function_owner(oid, new_owner)?;
        }
        let dbs: Vec<String> = self
            .data()
            .databases
            .values()
            .filter(|d| old_roles.contains(&d.owner))
            .map(|d| d.name.clone())
            .collect();
        for name in dbs {
            self.alter_database_owner(&name, new_owner)?;
        }
        let tablespaces: Vec<Oid> =
            self.data().tablespaces.values().filter(|t| old_roles.contains(&t.owner)).map(|t| t.oid).collect();
        for oid in tablespaces {
            self.alter_tablespace_owner(oid, new_owner)?;
        }

        // Aggregates belong to their functions; casts and transforms have no owner.
        let owned: Vec<ExtObject> = self
            .data()
            .ext
            .values()
            .filter(|obj| {
                let owner = match obj {
                    ExtObject::Operator(o) => o.owner,
                    ExtObject::OpClass(c) => c.owner,
                    ExtObject::OpFamily(f) => f.owner,
                    ExtObject::BuiltinNamed(b) => b.owner,
                    ExtObject::Conversion(c) => c.owner,
                    ExtObject::Collation(c) => c.owner,
                    ExtObject::Extension(e) => e.owner,
                    ExtObject::TsConfig(c) => c.owner,
                    ExtObject::TsDict(d) => d.owner,
                    ExtObject::Language(l) => l.owner,
                    ExtObject::EventTrigger(t) => t.owner,
                    ExtObject::Publication(p) => p.owner,
                    ExtObject::Subscription(s) => s.owner,
                    ExtObject::ForeignDataWrapper(w) => w.owner,
                    ExtObject::ForeignServer(s) => s.owner,
                    ExtObject::PublicationRel(_)
                    | ExtObject::PublicationSchema(_)
                    | ExtObject::Aggregate(_)
                    | ExtObject::Cast(_)
                    | ExtObject::Statistic(_)
                    | ExtObject::Transform(_)
                    | ExtObject::TsParser(_)
                    | ExtObject::TsTemplate(_)
                    | ExtObject::AccessMethod(_)
                    // REASSIGN OWNED leaves default privileges and user mappings to DROP OWNED.
                    | ExtObject::UserMapping(_)
                    | ExtObject::BuiltinRoutineAcl(_)
                    | ExtObject::BuiltinRelationAcl(_)
                    | ExtObject::BuiltinSchemaAcl(_)
                    | ExtObject::BuiltinObjectAcl(_)
                    | ExtObject::DroppedBuiltin(_)
                    | ExtObject::TypeAcl(_)
                    | ExtObject::DefaultAcl(_)
                    | ExtObject::RoleSetting(_) => return false,
                };
                old_roles.contains(&owner)
            })
            .cloned()
            .collect();
        for object in owned {
            let oid = object.oid();
            let class = match object {
                ExtObject::EventTrigger(mut trigger) => {
                    self.set_event_trigger_owner(&mut trigger, new_owner)?;
                    self.put_ext(ExtObject::EventTrigger(trigger))?;
                    continue;
                }
                ExtObject::Language(mut language) => {
                    self.set_language_owner(&mut language, new_owner)?;
                    self.put_ext(ExtObject::Language(language))?;
                    continue;
                }
                ExtObject::ForeignDataWrapper(wrapper) => {
                    self.set_wrapper_owner(wrapper, new_owner)?;
                    continue;
                }
                ExtObject::ForeignServer(server) => {
                    self.set_server_owner(server, new_owner)?;
                    continue;
                }
                ExtObject::Publication(mut publication) => {
                    self.set_publication_owner(&mut publication, new_owner)?;
                    self.put_ext(ExtObject::Publication(publication))?;
                    continue;
                }
                ExtObject::Subscription(mut subscription) => {
                    self.set_subscription_owner(&mut subscription, new_owner)?;
                    self.put_ext(ExtObject::Subscription(subscription))?;
                    continue;
                }
                ExtObject::Operator(_) => ObjClass::Operator,
                ExtObject::OpClass(_) => ObjClass::OpClass,
                ExtObject::OpFamily(_) => ObjClass::OpFamily,
                ExtObject::BuiltinNamed(b) if b.family => ObjClass::OpFamily,
                ExtObject::BuiltinNamed(_) => ObjClass::OpClass,
                ExtObject::Conversion(_) => ObjClass::Conversion,
                ExtObject::Collation(_) => ObjClass::Collation,
                ExtObject::Extension(_) => ObjClass::Extension,
                ExtObject::TsConfig(_) => ObjClass::TsConfig,
                ExtObject::TsDict(_) => ObjClass::TsDictionary,
                _ => continue,
            };
            self.alter_ext_owner(&ObjectAddress::new(class, oid), new_owner)?;
        }
        let statistics: Vec<_> =
            self.data().statistics_objects().filter(|s| old_roles.contains(&s.owner)).cloned().collect();
        for mut s in statistics {
            s.owner = new_owner;
            self.put_ext(ExtObject::Statistic(s))?;
        }

        for oid in self.large_objects_owned_by(old_roles)? {
            self.set_large_object_owner(oid, new_owner)?;
        }

        Ok(())
    }

    /// DROP OWNED BY roles [CASCADE|RESTRICT].
    // CONTRACT
    pub fn drop_owned(&mut self, roles: &[Oid], behavior: DropBehavior) -> Result<()> {
        self.check_reassign_permission(roles, None)?;

        for oid in self.large_objects_owned_by(roles)? {
            self.unlink_large_object(oid)?;
        }
        self.revoke_large_object_grants(roles)?;

        self.drop_owned_default_acls(roles)?;

        // 1. Owned objects. Databases and tablespaces are never dropped (PG only removes local objects and role grants).
        let mut targets: BTreeSet<ObjectAddress> = BTreeSet::new();
        {
            let env = self.env()?;
            let snapshot = env.snapshot();
            for &role in roles {
                for dep in depend::role_dependencies(snapshot, role)? {
                    let object = dep.object;
                    // Subscriptions, databases and tablespaces are shared objects, which stay (PG `shdepDropOwned`).
                    let shared = matches!(object.class, ObjClass::Database | ObjClass::Tablespace | ObjClass::Subscription);
                    if dep.kind != SharedDepKind::Owner || shared {
                        continue;
                    }
                    // PostgreSQL indexes have no pg_shdepend ownership entry. They are
                    // dropped through their table or constraint in the regular dependency graph.
                    if object.class == ObjClass::Relation && snapshot.index(object.oid).is_some() {
                        continue;
                    }
                    // A composite type's row goes with its relation: PG performDeletion of the pg_type
                    // row finds the INTERNAL dependency on the relation and deletes that instead.
                    let object = match object.class {
                        ObjClass::Type => snapshot
                            .user_relations()
                            .find(|r| r.kind == RelKind::CompositeType && r.rowtype == object.oid)
                            .map_or(object, |r| ObjectAddress::relation(r.oid)),
                        _ => object,
                    };
                    targets.insert(object.whole());
                }
            }
        }
        if !targets.is_empty() {
            let list: Vec<ObjectAddress> = targets.into_iter().collect();
            self.drop_objects(&list, behavior)?;
        }

        // 1b. Policies whose TO list names the roles lose them; a policy left without roles is dropped.
        self.remove_roles_from_policies(roles)?;

        // 2. Privileges granted to or by the roles, on the objects that survived step 1.
        let env = self.env()?;
        let mut acl_addrs: BTreeSet<ObjectAddress> = BTreeSet::new();
        for &role in roles {
            for dep in depend::role_dependencies(env.snapshot(), role)? {
                if dep.kind == SharedDepKind::Acl {
                    // Column ACLs keep their sub_id: they live in the column row, not the table ACL.
                    self.outcome.revoked.push(dep.object);
                    acl_addrs.insert(dep.object);
                }
            }
        }
        for addr in acl_addrs {
            let slot = if addr.is_column() {
                match self.column_acl_slot(env.snapshot(), &addr) {
                    Some(s) => s,
                    None => continue,
                }
            } else {
                match self.acl_slot(env.snapshot(), &addr) {
                    Some(s) => s,
                    None => continue,
                }
            };
            let original = match slot.acl.clone() {
                Some(a) => a,
                None => continue,
            };
            let items: Vec<AclItem> = original
                .iter()
                .filter(|i| roles.contains(&i.grantee))
                .cloned()
                .collect();
            if items.is_empty() {
                continue;
            }
            let mut working: Option<Acl> = Some(original.clone());
            for item in items {
                // The cascade from an earlier entry may have taken this one (two dropped roles).
                if !working.iter().flatten().any(|a| a.grantee == item.grantee && a.grantor == item.grantor) {
                    continue;
                }
                // Each entry is revoked as its grantor (PG RemoveRoleFromObjectACL). PG removes these
                // entries silently, so the revoke's warnings are not raised here.
                let change = revoke_privileges(&AclRequest {
                    snapshot: env.snapshot(),
                    kind: slot.kind,
                    object_name: &slot.name,
                    owner: slot.owner,
                    current: working.as_ref(),
                    caller: item.grantor,
                    grantor: item.grantor,
                    privileges: item.privileges,
                    all: true,
                    grantees: std::slice::from_ref(&item.grantee),
                    grant_option: false,
                    // Also under RESTRICT (PG `RemoveRoleFromObjectACL`).
                    cascade: true,
                })?;
                working = change.acl;
            }
            if working.as_ref() != Some(&original) {
                if slot.addr.is_column() {
                    let attnum = slot.addr.sub_id as i16;
                    self.update_relation_acl(slot.addr.oid, |r| {
                        r.set_column_acl(attnum, working);
                        Ok(())
                    })?;
                } else {
                    self.store_acl(&slot.addr, working)?;
                }
            }
        }

        // 3. Memberships the roles granted (as grantor) are revoked. Memberships they hold are kept,
        // as PG `shdepDropOwned` only removes ACL-style grants made by the role.
        let memberships: Vec<Oid> = self
            .data()
            .memberships
            .values()
            .filter(|m| roles.contains(&m.grantor))
            .map(|m| m.oid)
            .collect();
        for oid in memberships {
            self.remove(ObjKind::RoleMembership, oid)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ private helpers

    /// True when the current role is a superuser (per the snapshot's role row).
    pub(crate) fn current_is_superuser(&self, snap: &CatalogSnapshot) -> bool {
        snap.role(self.current_user()).is_some_and(|r| r.superuser)
    }

    /// Owner of a pg_class-like object in the working data (relation, sequence or index).
    fn relation_like_owner(&self, oid: Oid) -> Option<Oid> {
        let d = self.data();
        d.relations
            .get(&oid)
            .map(|r| r.owner)
            .or_else(|| d.sequences.get(&oid).map(|s| s.owner))
            .or_else(|| d.indexes.get(&oid).map(|i| i.owner))
    }

    /// Permission for REASSIGN OWNED (`new_owner = Some`) and DROP OWNED (`None`): the current role has the
    /// privileges of every old role and of the new owner.
    ///
    /// The objects of the bootstrap superuser and of the predefined roles belong to the system.
    fn check_reassign_permission(&mut self, old_roles: &[Oid], new_owner: Option<Oid>) -> Result<()> {
        let env = self.env()?;
        let snap = env.snapshot();
        let cur = self.current_user();
        let graph = RoleGraph::build(snap, env.database())?;
        let verb = if new_owner.is_some() { "reassign" } else { "drop" };
        let denied = |detail: String| {
            Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to {verb} objects")).with_detail(detail))
        };
        for &old in old_roles {
            if !graph.has_privs_of_role(cur, old)? {
                let name = role_name(snap, old)?;
                return denied(format!("Only roles with privileges of role \"{name}\" may {verb} objects owned by it."));
            }
        }
        if let Some(new) = new_owner {
            if !graph.has_privs_of_role(cur, new)? {
                let name = role_name(snap, new)?;
                return denied(format!("Only roles with privileges of role \"{name}\" may reassign objects to it."));
            }
        }
        for &old in old_roles {
            if ObjectAddress::new(ObjClass::Role, old).is_pinned() {
                let verb = if new_owner.is_some() { "reassign ownership of" } else { "drop" };
                return Err(PgError::new(
                    SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                    format!("cannot {verb} objects owned by role {} because they are required by the database system", role_name(snap, old)?),
                ));
            }
        }
        Ok(())
    }

    /// Every object that carries an ACL in the working data (schemas, tables/views/matviews,
    /// sequences, enums/domains, functions, databases).
    fn acl_bearing_objects(&self) -> Vec<ObjectAddress> {
        let d = self.data();
        let mut v = Vec::new();
        v.extend(d.namespaces.keys().map(|o| ObjectAddress::namespace(*o)));
        v.extend(d.relations.keys().map(|o| ObjectAddress::relation(*o)));
        v.extend(d.sequences.keys().map(|o| ObjectAddress::new(ObjClass::Relation, *o)));
        v.extend(d.types.keys().map(|o| ObjectAddress::type_(*o)));
        v.extend(d.functions.keys().map(|o| ObjectAddress::proc(*o)));
        v.extend(d.databases.keys().map(|o| ObjectAddress::new(ObjClass::Database, *o)));
        v.extend(d.tablespaces.keys().map(|o| ObjectAddress::new(ObjClass::Tablespace, *o)));
        v
    }

    /// Where the ACL of an address lives (None for objects without ACL storage: indexes, builtins,
    /// constraints, ...). Column addresses resolve to their table.
    /// ACL slot of a column address (`sub_id` = attnum): the owner is the relation's owner and the ACL
    /// is the column's own (PG `attacl`). Unknown or dropped columns have no slot.
    fn column_acl_slot(&self, snap: &CatalogSnapshot, addr: &ObjectAddress) -> Option<AclSlot> {
        let stored = self.data().relations.get(&addr.oid);
        let r = stored.or_else(|| snap.relation(addr.oid))?;
        let (name, acl) = r.column_acl(addr.sub_id as i16)?;
        Some(AclSlot { addr: *addr, owner: r.owner, kind: AclObject::Column, name: name.to_string(), acl: acl.cloned() })
    }

    fn acl_slot(&self, snap: &CatalogSnapshot, addr: &ObjectAddress) -> Option<AclSlot> {
        let d = self.data();
        let whole = addr.whole();
        let (owner, kind, name, acl) = match addr.class {
            ObjClass::Namespace => {
                let n = snap.namespace(addr.oid)?;
                (n.owner, AclObject::Schema, n.name.clone(), n.acl.clone())
            }
            ObjClass::Relation => match d.relations.get(&addr.oid).or_else(|| snap.relation(addr.oid)) {
                Some(r) => (r.owner, AclObject::Table, r.name.clone(), r.acl.clone()),
                None => {
                    let s = d.sequences.get(&addr.oid)?;
                    (s.owner, AclObject::Sequence, s.name.clone(), s.acl.clone())
                }
            },
            ObjClass::Type => {
                let (owner, acl) = snap.type_owner_acl(addr.oid)?;
                (owner, AclObject::Type, snap.type_name(addr.oid)?, acl.cloned())
            }
            ObjClass::Proc => match d.functions.get(&addr.oid) {
                Some(f) => (f.owner, AclObject::Function, f.name.clone(), f.acl.clone()),
                None => {
                    let Some(ExtObject::BuiltinRoutineAcl(a)) = d.ext.get(&addr.oid) else { return None };
                    let p = pgarbor_types::catalog_data::builtin_proc(addr.oid)?;
                    (builtin::BOOTSTRAP_SUPERUSER, AclObject::Function, p.name.to_string(), a.acl.clone())
                }
            },
            ObjClass::Database => {
                let db = d.databases.get(&addr.oid)?;
                (db.owner, AclObject::Database, db.name.clone(), db.acl.clone())
            }
            ObjClass::Language => {
                let l = snap.language(addr.oid)?;
                (l.owner, AclObject::Language, l.name, l.acl)
            }
            ObjClass::Tablespace => {
                let t = snap.tablespace(addr.oid)?;
                (t.owner, AclObject::Tablespace, t.name.clone(), t.acl.clone())
            }
            ObjClass::ForeignDataWrapper => match d.ext.get(&addr.oid)? {
                ExtObject::ForeignDataWrapper(w) => {
                    (w.owner, AclObject::ForeignDataWrapper, w.name.clone(), w.acl.clone())
                }
                _ => return None,
            },
            ObjClass::ForeignServer => match d.ext.get(&addr.oid)? {
                ExtObject::ForeignServer(s) => (s.owner, AclObject::ForeignServer, s.name.clone(), s.acl.clone()),
                _ => return None,
            },
            ObjClass::ParameterAcl => {
                let p = d.parameter_acls.get(&addr.oid)?;
                (builtin::BOOTSTRAP_SUPERUSER, AclObject::Parameter, p.name.clone(), Some(p.acl.clone()))
            }
            _ => return None,
        };
        Some(AclSlot { addr: whole, owner, kind, name, acl })
    }

    /// Write back the ACL of an address (`None` = equal to the default).
    fn store_acl(&mut self, addr: &ObjectAddress, acl: Option<Acl>) -> Result<()> {
        match addr.class {
            ObjClass::Namespace if self.data().namespaces.contains_key(&addr.oid) => {
                self.update_namespace(addr.oid, |n| {
                    n.acl = acl;
                    Ok(())
                })
            }
            ObjClass::Namespace => {
                let owner = self.snapshot()?.namespace(addr.oid).map(|n| n.owner);
                let owner = owner.ok_or_else(|| errors::cache_lookup_failed("schema", addr.oid))?;
                self.store_builtin_schema_acl(addr.oid, owner, acl)
            }
            ObjClass::Relation => {
                if self.data().relations.contains_key(&addr.oid) || builtin::builtin_relation(addr.oid).is_some() {
                    self.update_relation_acl(addr.oid, |r| {
                        r.acl = acl;
                        Ok(())
                    })
                } else {
                    self.update_sequence(addr.oid, |s| {
                        s.acl = acl;
                        Ok(())
                    })
                }
            }
            ObjClass::Type => self.store_type_acl(addr.oid, acl),
            ObjClass::Proc if pgarbor_types::catalog_data::builtin_proc(addr.oid).is_some() => {
                self.put_ext(ExtObject::BuiltinRoutineAcl(BuiltinRoutineAcl { oid: addr.oid, acl }))
            }
            ObjClass::Proc => self.update_function(addr.oid, |f| {
                f.acl = acl;
                Ok(())
            }),
            ObjClass::Database => self.update_database(addr.oid, |d| {
                d.acl = acl;
                Ok(())
            }),
            ObjClass::Language => {
                let language = self.snapshot()?.language(addr.oid);
                let mut language = language.ok_or_else(|| errors::cache_lookup_failed("language", addr.oid))?;
                language.acl = acl;
                self.put_ext(ExtObject::Language(language))
            }
            ObjClass::Tablespace => self.update_tablespace(addr.oid, |t| {
                t.acl = acl;
                Ok(())
            }),
            ObjClass::ParameterAcl => {
                let name = self.data().parameter_acls.get(&addr.oid).map(|p| p.name.clone());
                let name = name.ok_or_else(|| errors::cache_lookup_failed("parameter ACL", addr.oid))?;
                self.store_parameter_acl(Some(addr.oid), name, acl)
            }
            ObjClass::Language | ObjClass::Tablespace | ObjClass::ForeignDataWrapper | ObjClass::ForeignServer => {
                match self.ext_object(addr.oid) {
                    Some(ExtObject::Language(l)) => self.put_ext(ExtObject::Language(Language { acl, ..l })),
                    Some(ExtObject::ForeignDataWrapper(w)) => {
                        self.put_ext(ExtObject::ForeignDataWrapper(ForeignDataWrapper { acl, ..w }))
                    }
                    Some(ExtObject::ForeignServer(s)) => {
                        self.put_ext(ExtObject::ForeignServer(ForeignServer { acl, ..s }))
                    }
                    _ => self.store_builtin_object_acl(addr.class, addr.oid, acl),
                }
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_common::FIRST_NORMAL_OID;

    #[test]
    fn column_comment_key_uses_attnum_as_objsubid() {
        let key = CatalogTxn::description_key_for(&ObjectAddress::column(16400, 3)).unwrap();
        assert_eq!(key, DescriptionKey { objoid: 16400, classoid: 1259, objsubid: 3 });
    }

    #[test]
    fn relation_and_whole_object_keys_have_subid_zero() {
        let key = CatalogTxn::description_key_for(&ObjectAddress::relation(16400)).unwrap();
        assert_eq!(key, DescriptionKey { objoid: 16400, classoid: 1259, objsubid: 0 });
        let key = CatalogTxn::description_key_for(&ObjectAddress::new(ObjClass::Constraint, 16401)).unwrap();
        assert_eq!(key, DescriptionKey { objoid: 16401, classoid: 2606, objsubid: 0 });
    }

    #[test]
    fn class_oids_match_pg_catalog() {
        let cases = [
            (ObjectAddress::type_(23), 1247),
            (ObjectAddress::proc(16402), 1255),
            (ObjectAddress::namespace(2200), 2615),
            (ObjectAddress::new(ObjClass::Role, 10), 1260),
            (ObjectAddress::new(ObjClass::Database, 5), 1262),
        ];
        for (addr, classoid) in cases {
            let key = CatalogTxn::description_key_for(&addr).unwrap();
            assert_eq!(key.classoid, classoid);
            assert_eq!(key.objoid, addr.oid);
            assert_eq!(key.objsubid, 0);
        }
    }

    #[test]
    fn non_commentable_classes_have_no_key() {
        assert!(CatalogTxn::description_key_for(&ObjectAddress::new(ObjClass::AttrDefault, 16403)).is_none());
        assert!(CatalogTxn::description_key_for(&ObjectAddress::new(ObjClass::Collation, 100)).is_none());
    }

    #[test]
    fn pinned_addresses_are_below_first_normal_oid() {
        assert!(ObjectAddress::type_(23).oid < FIRST_NORMAL_OID);
        assert!(ObjectAddress::type_(23).is_pinned());
        assert!(!ObjectAddress::relation(FIRST_NORMAL_OID).is_pinned());
    }
}
