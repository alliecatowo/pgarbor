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
//! `old_roles` (42501 `permission denied to reassign objects` DETAIL `Only roles with privileges of role
//! "r" may reassign objects owned by it.`) and SET ROLE to `new_owner`; schemas, functions, databases
//! and the objects of `alter_ext_owner` also meet the other conditions of their ALTER ... OWNER TO. Roles that own nothing are skipped. The objects of
//! `postgres` and of the predefined roles belong to the system: naming such a role is 2BP01.
//!
//! ## DROP OWNED BY roles [CASCADE]
//! Drops every object owned by the roles (through `drop_objects` with the given behavior, so dependent
//! objects follow the usual RESTRICT/CASCADE rules), then revokes every privilege granted to the
//! roles (`acl::revoke_privileges` per object, always cascading) and
//! removes memberships they hold/granted (not the roles themselves). Owned schemas ARE dropped (as PG
//! does); the database itself is never dropped. Permission as REASSIGN.
use crate::ownership;
use crate::acl::RoleGraph;
use crate::builtin;
use crate::ddl::spec::{GrantSpec, GrantTarget, PrivilegeSet};
use crate::depend::{self, SharedDepKind};
use crate::errors;
use crate::model::*;
use crate::snapshot::{CatalogSnapshot, ClassRef};
use crate::drop::{plan_drop, DropPlan};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::collections::BTreeSet;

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
        // A system column (ctid, xmin, ...) is commentable where the relation has rows of its own (PG 18.7).
        snap.relation(addr.oid).is_some_and(|r| r.kind.has_system_columns())
            && SYSTEM_COLUMNS.iter().any(|(n, _)| *n == attnum)
    } else {
        match snap.class(addr.oid) {
            Some(ClassRef::Index(oid)) => {
                snap.index(oid).is_some_and(|i| attnum >= 1 && (attnum as usize) <= i.keys.len())
            }
            Some(ClassRef::SystemIndex(oid)) => {
                builtin::system_rel(oid).is_some_and(|r| r.columns.iter().any(|c| c.attnum == attnum))
            }
            Some(ClassRef::Sequence(_)) => (1..=3).contains(&attnum),
            _ => snap.relation(addr.oid).and_then(|r| r.column(attnum)).is_some_and(|c| !c.dropped),
        }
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
        // Columns can only carry comments on tables, views, matviews, composite types, foreign tables,
        // and partitioned tables (PG 18.7 `comment.c:93-105`, matching `seclabel.rs`).
        if addr.is_column()
            && let Some((_, name, kind)) = snap.class_identity(addr.oid)
            && !matches!(
                kind,
                RelKind::Table
                    | RelKind::View
                    | RelKind::MatView
                    | RelKind::CompositeType
                    | RelKind::ForeignTable
                    | RelKind::PartitionedTable
            )
        {
            return Err(errors::operation_not_supported_for(
                &format!("cannot set comment on relation \"{name}\""),
                crate::ddl::alter_table::kind_plural(kind),
            ));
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
            | ObjClass::ForeignServer | ObjClass::Tablespace | ObjClass::Statistic | ObjClass::LargeObject => addr.class.classid(),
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
                    ExtObject::Statistic(s) => s.owner,
                    ExtObject::ForeignDataWrapper(w) => w.owner,
                    ExtObject::ForeignServer(s) => s.owner,
                    ExtObject::PublicationRel(_)
                    | ExtObject::PublicationSchema(_)
                    | ExtObject::Aggregate(_)
                    | ExtObject::Cast(_)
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
                    | ExtObject::RoleSetting(_)
                    | ExtObject::DependEdits(_)
                    | ExtObject::BuiltinOperatorLink(_) => return false,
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
                ExtObject::Statistic(_) => ObjClass::Statistic,
                _ => continue,
            };
            self.alter_ext_owner(&ObjectAddress::new(class, oid), new_owner)?;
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
        let targets = self.owned_objects(roles)?;
        if !targets.is_empty() {
            self.drop_objects(&targets, behavior)?;
        }

        // 1b. Policies whose TO list names the roles lose them; a policy left without roles is dropped.
        self.remove_roles_from_policies(roles)?;

        // 2. Privileges granted to the roles, on the objects that survived step 1. PG `RemoveRoleFromObjectACL`
        // runs REVOKE ALL ... FROM role CASCADE as the current user: it takes away what that user can
        // revoke (a superuser acts as the owner) and warns about the rest.
        for &role in roles {
            let env = self.env()?;
            let dependencies = depend::role_dependencies(env.snapshot(), role)?;
            let mut objects = BTreeSet::new();
            for dep in dependencies.iter().filter(|d| d.kind == SharedDepKind::Acl) {
                // Column ACLs keep their sub_id here, and are revoked through their relation.
                self.outcome.revoked.push(dep.object);
                objects.insert(dep.object.whole());
            }
            for object in objects {
                if let Some(target) = self.revoke_target(&object) {
                    self.revoke_all(target, role)?;
                }
            }
        }

        // 3. Memberships the roles granted (as grantor) are revoked. Memberships they hold are kept,
        // as PG `shdepDropOwned` only removes ACL-style grants made by the role.
        let memberships: Vec<Oid> = self
            .data()
            .memberships
            .values()
            .filter(|m| m.oid >= pgarbor_common::FIRST_NORMAL_OID && roles.contains(&m.grantor))
            .map(|m| m.oid)
            .collect();
        for oid in memberships {
            self.remove(ObjKind::RoleMembership, oid)?;
        }
        Ok(())
    }

    /// The objects `DROP OWNED` drops, newest first (PG `sort_object_addresses`): the order decides which object a
    /// refusal names and the order of its DETAIL and NOTICE lines.
    fn owned_objects(&mut self, roles: &[Oid]) -> Result<Vec<ObjectAddress>> {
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
        let mut list: Vec<ObjectAddress> = targets.into_iter().collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.oid));
        Ok(list)
    }

    /// What [`Self::drop_owned`] would remove, and the tables whose policies name the roles, without writing
    /// anything: the caller locks the tables before it takes the catalog lock.
    pub fn plan_owned(&mut self, roles: &[Oid], behavior: DropBehavior) -> Result<(DropPlan, Vec<Oid>)> {
        self.check_reassign_permission(roles, None)?;
        let targets = self.owned_objects(roles)?;
        let env = self.env()?;
        let policy_tables = env
            .snapshot()
            .user_relations()
            .filter(|r| r.policies.iter().any(|p| p.roles.iter().any(|role| roles.contains(role))))
            .map(|r| r.oid)
            .collect();
        Ok((plan_drop(&env, &targets, behavior)?, policy_tables))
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
        // As for ALTER ... OWNER TO (18.7 `shdepReassignOwned`).
        if let Some(new) = new_owner {
            super::schema::check_can_set_role(snap, &graph, cur, new)?;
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

    /// The GRANT target of an address that carries an ACL (None: the object went with step 1, or its grants
    /// are handled apart, as default privileges and large objects are).
    fn revoke_target(&self, object: &ObjectAddress) -> Option<GrantTarget> {
        let snapshot = self.env.snapshot();
        let data = self.data();
        let oid = object.oid;
        let exists = match object.class {
            ObjClass::Relation => {
                data.relations.contains_key(&oid) || data.sequences.contains_key(&oid) || snapshot.relation(oid).is_some()
            }
            ObjClass::ParameterAcl => {
                return data.parameter_acls.get(&oid).map(|p| GrantTarget::Parameter(p.name.clone()));
            }
            ObjClass::Namespace
            | ObjClass::Type
            | ObjClass::Proc
            | ObjClass::Database
            | ObjClass::Language
            | ObjClass::Tablespace
            | ObjClass::ForeignDataWrapper
            | ObjClass::ForeignServer => true,
            _ => false,
        };
        exists.then_some(GrantTarget::Object(*object))
    }

    /// `REVOKE ALL ON target FROM role CASCADE`.
    pub(crate) fn revoke_all(&mut self, target: GrantTarget, role: Oid) -> Result<()> {
        let spec = GrantSpec {
            target,
            privileges: PrivilegeSet::All,
            grantees: vec![role],
            grant_option: false,
            grantor: self.current_user(),
            columns: Vec::new(),
            cascade: true,
        };
        self.grant_object_privileges(&spec, true)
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

    #[test]
    fn comment_on_index_column_is_42809() -> Result<()> {
        use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
        use crate::env::CatalogEnv;
        use crate::search_path::ResolvedSearchPath;
        use crate::testing;
        use pgarbor_types::TypeId;

        let (mut kv, env) = testing::bootstrapped()?;
        let tspec = CreateTableSpec {
            namespace: 2200,
            name: "t_cmt_idx".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let mut idx_oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let table = t.create_table(&tspec)?.expect("created table").table;
            idx_oid = t.new_oid()?;
            t.put(CatalogObject::Index(Index {
                checked_with: 0,
                filenode: 0,
                tablespace: 0,
                oid: idx_oid,
                name: "t_cmt_idx_a_idx".into(),
                namespace: 2200,
                table,
                owner: 10,
                method: IndexMethod::Btree,
                user_am: 0,
                keys: vec![IndexKey {
                    column: Some(1),
                    expr: None,
                    name: "a".into(),
                    type_id: TypeId::INT4,
                    collation: 0,
                    expr_collation: 0,
                    opclass: 1978,
                    descending: false,
                    nulls_first: false,
                    stat_target: None,
                    opclass_options: Vec::new(),
                    entry_collation: 0,
                }],
                n_key_columns: 1,
                unique: false,
                nulls_not_distinct: false,
                primary: false,
                exclusion: false,
                immediate: true,
                clustered: false,
                valid: true,
                state: Default::default(),
                replident: false,
                predicate: None,
                constraint: None,
                options: Vec::new(),
                persistence: Persistence::Permanent,
                parent: 0,
                citext_by_ctype: true,
                keys_by_opclass: true,
            }))
        })?;

        // User index column -> 42809 (PG 18.7 `comment.c:93-105`).
        let addr = ObjectAddress::column(idx_oid, 1);
        let err = testing::run(&mut kv, &env, |t| t.comment_on(&addr, Some("x"))).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(err.message, "cannot set comment on relation \"t_cmt_idx_a_idx\"");
        assert_eq!(err.detail.as_deref(), Some("This operation is not supported for indexes."));

        // Missing column on an index -> 42703.
        let missing = ObjectAddress::column(idx_oid, 99);
        let err = testing::run(&mut kv, &env, |t| t.comment_on(&missing, Some("x"))).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);

        // Non-owner hits 42501 before the relkind check (PG 18.7 `comment.c:75-105`).
        let stranger = CatalogEnv::with_resolved(env.snapshot().clone(), ResolvedSearchPath::builtin_default(), 4242);
        let err = testing::run(&mut kv, &stranger, |t| t.comment_on(&addr, Some("x"))).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

        // System index column -> 42809 as superuser.
        let sys_idx = builtin::SYSTEM_RELS
            .iter()
            .find(|r| r.kind == b'i' && !r.columns.is_empty())
            .expect("builtin system index");
        let sys_addr = ObjectAddress::column(sys_idx.oid, sys_idx.columns[0].attnum);
        let err = testing::run(&mut kv, &env, |t| t.comment_on(&sys_addr, Some("x"))).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(err.message, format!("cannot set comment on relation \"{}\"", sys_idx.name));
        assert_eq!(err.detail.as_deref(), Some("This operation is not supported for indexes."));
        Ok(())
    }

    #[test]
    fn comment_on_sequence_column_is_42809_and_missing_is_42703() -> Result<()> {
        use crate::ddl::spec::{CreateSequenceSpec, SequenceOptions};
        use crate::testing;

        let (mut kv, env) = testing::bootstrapped()?;
        let mut seq_oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            seq_oid = t
                .create_sequence(&CreateSequenceSpec {
                    namespace: 2200,
                    name: "s_cmt".into(),
                    owner: 10,
                    persistence: Persistence::Permanent,
                    options: SequenceOptions::default(),
                    owned_by: None,
                    if_not_exists: false,
                })?
                .expect("created sequence");
            Ok(())
        })?;

        // last_value (1), log_cnt (2), is_called (3) -> 42809 (PG 18.7 `comment.c:93-105`).
        for attnum in 1..=3 {
            let err = testing::run(&mut kv, &env, |t| t.comment_on(&ObjectAddress::column(seq_oid, attnum), Some("x")))
                .unwrap_err();
            assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
            assert_eq!(err.message, "cannot set comment on relation \"s_cmt\"");
            assert_eq!(err.detail.as_deref(), Some("This operation is not supported for sequences."));
        }
        // Nonexistent column on a sequence -> 42703.
        let err = testing::run(&mut kv, &env, |t| t.comment_on(&ObjectAddress::column(seq_oid, 4), Some("x")))
            .unwrap_err();
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_COLUMN);
        Ok(())
    }
}
