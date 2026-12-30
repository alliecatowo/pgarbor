//! [`CatalogTxn`]: the DDL writer. One `CatalogTxn` lives for exactly ONE DDL statement; it holds
//! a working copy of the catalog data, writes every change THROUGH to the `&mut dyn KvWrite` it was
//! given (the transaction's overlay view), and bumps `cat:version` once in `finish_statement`.
//! The DDL operations themselves are `impl CatalogTxn` blocks in `crate::ddl::*` and
//! `crate::drop`. Core mechanics only here (fully implemented, frozen v1).
//!
//! ## Transaction / concurrency protocol (what pgarbor-exec / the pgarbor crate MUST do)
//! 1. Before the FIRST catalog write of a statement take the catalog write lock:
//!    `txn.lock_key(&ddl_lock_key(), ForUpdate, Block)` (pgarbor-core). DDL is therefore SERIALIZED
//!    per branch (PG locks per object and mostly does not block; this is a documented difference:
//!    two sessions running DDL concurrently queue, and can deadlock-report `40P01` in cases PG would
//!    not). Without this lock two sessions creating `public.t` concurrently would get different OIDs,
//!    touch different keys and both commit -> duplicate names (the snapshot builder then reports
//!    XX001 corruption).
//! 2. If the lock result is `Changed` (someone committed catalog changes after this statement's
//!    snapshot): `begin_statement()` again, which renews the catalog at every isolation level, reload
//!    the catalog snapshot (`CatalogCache::snapshot`), re-bind the DDL statement.
//! 3. `CatalogTxn::begin(store, &env)` re-verifies `read_version(kv) == env.snapshot().version()`
//!    and fails with 40001 (`errors::concurrent_catalog_change`) otherwise (defense in depth).
//! 4. Run the operations; each returns its own result and ALSO records notices and
//!    [`FollowUp`]s in the shared outcome.
//! 5. `finish_statement(stamp)` bumps the version (only if something changed) and returns
//!    [`DdlResult`] (outcome + new version + built snapshot). `stamp` must be unique per call
//!    (pgarbor-core passes `random_u64() ^ txn_id`). Dropping a `CatalogTxn` without finishing
//!    leaves rows written but the version unbumped: the CALLER must roll the statement back to its
//!    statement savepoint on any `Err` (statement atomicity is the transaction layer's job).
//! 6. The executor then performs the `follow_ups` (index builds, validations, rewrites, data
//!    removal, sequence state) inside the same transaction.
//!
//! OIDs come from the same object that writes the rows (a [`CatalogStore`] = `KvWrite + OidSource`),
//! see `persist::meta` for why and for the ready-made stores (`MemKv`, `WithOids`).
use crate::data::CatalogData;
use crate::env::CatalogEnv;
use crate::model::*;
use crate::persist::{self, CatalogStore, CatalogVersion};
use crate::snapshot::CatalogSnapshot;
use crate::row_versions::RowVersion;
use pgarbor_common::{Oid, PgError, Result};

pub use crate::ddl::spec::FollowUp;

/// Everything a DDL statement reports back besides its direct return value.
// CONTRACT
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DdlOutcome {
    /// NOTICEs raised (IF [NOT] EXISTS skips, `drop cascades to ...`, truncation notices, ...), in
    /// emission order. The session layer sends them to the client.
    pub notices: Vec<PgError>,
    /// Data-level work for the executor, in the order it must run.
    pub follow_ups: Vec<FollowUp>,
    /// Objects created by the statement.
    pub created: Vec<ObjectAddress>,
    /// Objects whose row the statement wrote, created ones included, in the order of the writes.
    pub written: Vec<ObjectAddress>,
    /// Objects on which DROP OWNED revoked the privileges of a role: one entry per role and object.
    pub revoked: Vec<ObjectAddress>,
    /// Objects dropped by the statement (including cascades), in deletion order.
    pub dropped: Vec<ObjectAddress>,
    /// The members of `dropped` the statement named (PG `original`).
    pub dropped_original: Vec<ObjectAddress>,
    /// The members of `dropped` reached through a normal dependency (PG `normal`).
    pub dropped_normal: Vec<ObjectAddress>,
}

/// Result of [`CatalogTxn::finish_statement`].
// CONTRACT
#[derive(Clone, Debug)]
pub struct DdlResult {
    pub outcome: DdlOutcome,
    /// Version after the statement (unchanged when the statement wrote nothing).
    pub version: CatalogVersion,
    /// The catalog after the statement (includes the txn's own uncommitted changes): swap the
    /// session's snapshot to this and `CatalogCache::insert` it.
    pub snapshot: CatalogSnapshot,
    /// Whether anything was written.
    pub changed: bool,
}

/// The key every DDL statement must lock (module docs, step 1): `cat:version` in space 3.
// CONTRACT
pub fn ddl_lock_key() -> Vec<u8> {
    persist::keys::version_key()
}

/// The key a DDL statement locks before its first write of a shared row (role, membership, database
/// or their comments), after [`ddl_lock_key`]: `cat:shared_version`. The other key serializes the
/// writers of one database only; without this one two databases could commit the same role name.
// CONTRACT
pub fn shared_ddl_lock_key() -> Vec<u8> {
    persist::keys::shared_version_key()
}

/// DDL writer for one statement (module docs).
pub struct CatalogTxn<'a> {
    pub(crate) system_table_mods: bool,
    pub(crate) store: &'a mut dyn CatalogStore,
    /// Session naming context (search_path, current user); its snapshot is refreshed lazily.
    pub(crate) env: CatalogEnv,
    /// Working copy of the persisted objects (always current).
    pub(crate) data: CatalogData,
    /// `env.snapshot()` no longer reflects `data`.
    pub(crate) dirty: bool,
    pub(crate) base_version: CatalogVersion,
    pub(crate) changed: bool,
    /// Statistics rows changed (`persist::stats`).
    pub(crate) stats_changed: bool,
    /// A role, membership, database or one of their comments changed.
    pub(crate) changed_shared: bool,
    pub(crate) outcome: DdlOutcome,
    /// Objects first inserted by this statement, which still need their default privileges.
    pub(crate) created_for_acl: Vec<(ObjKind, Oid)>,
    /// OIDs this statement removed.
    pub(crate) removed: std::collections::BTreeSet<Oid>,
    /// Where relations go that name no tablespace.
    pub(crate) tablespaces: crate::ddl::tablespace::TablespaceSettings,
    /// The oldest transaction in flight ([`CatalogTxn::with_recent_xmin`]).
    pub(crate) recent_xmin: Option<u64>,
    /// Tables and materialized views the statement gave their first storage.
    pub(crate) new_storage: Vec<Oid>,
    /// Who writes the catalog rows ([`CatalogTxn::written_by`]).
    version: Option<RowVersion>,
}

impl<'a> CatalogTxn<'a> {
    /// Start a DDL statement over the catalog described by `env` (module docs, step 3).
    pub fn begin(store: &'a mut dyn CatalogStore, env: &CatalogEnv) -> Result<CatalogTxn<'a>> {
        let cur = persist::read_version(&*store)?;
        if cur != env.snapshot().version() {
            return Err(crate::errors::concurrent_catalog_change());
        }
        Ok(CatalogTxn {
            system_table_mods: false,
            created_for_acl: Vec::new(),
            removed: Default::default(),
            store,
            env: env.clone(),
            data: env.snapshot().data().clone(),
            dirty: false,
            base_version: cur,
            changed: false,
            stats_changed: false,
            changed_shared: false,
            outcome: DdlOutcome::default(),
            tablespaces: Default::default(),
            version: None,
            recent_xmin: None,
            new_storage: Vec::new(),
        })
    }

    /// The transaction and command that write the catalog rows of this statement. Without one they
    /// count as written before every transaction in use.
    pub fn written_by(mut self, version: RowVersion) -> CatalogTxn<'a> {
        self.version = Some(version);
        self
    }

    /// The statement's current naming context, with a snapshot that includes this statement's own
    /// earlier changes (rebuilt on demand: O(catalog), fine for DDL). Returned BY VALUE (an `Arc`
    /// clone) so callers can keep it across later `&mut self` calls (`put`, `new_oid`, ...).
    pub fn env(&mut self) -> Result<CatalogEnv> {
        self.refresh()?;
        Ok(self.env.clone())
    }

    /// Current snapshot (see [`CatalogTxn::env`]).
    pub fn snapshot(&mut self) -> Result<CatalogSnapshot> {
        self.refresh()?;
        Ok(self.env.snapshot().clone())
    }

    /// Rebuild the snapshot if `data` changed since the last build.
    pub fn refresh(&mut self) -> Result<()> {
        if self.dirty {
            let snap = CatalogSnapshot::build(self.base_version, self.data.clone())?;
            self.env = self.env.with_snapshot(snap);
            self.dirty = false;
        }
        Ok(())
    }

    /// Role executing the statement.
    pub fn current_user(&self) -> Oid {
        self.env.current_user()
    }

    /// The working data (read-only).
    pub fn data(&self) -> &CatalogData {
        &self.data
    }

    /// Allocate a fresh OID that is not used by any object of the working data (including OIDs embedded
    /// in values). The store guarantees uniqueness in production; the re-check means a misbehaving
    /// store can never corrupt the catalog (up to 8 attempts, then XX000).
    pub fn new_oid(&mut self) -> Result<Oid> {
        for _ in 0..8 {
            let o = self.store.next_oid()?;
            if o >= pgarbor_common::FIRST_NORMAL_OID && !self.data.oid_in_use(o) {
                return Ok(o);
            }
        }
        Err(PgError::internal("OID source returned only in-use OIDs"))
    }

    /// Versions for the attributes that `relation`, new or changed, has more than the stored one: a new
    /// relation gets one for all its attributes, an added attribute one of its own (PG
    /// `heap_create_with_catalog`, `ATExecAddColumn`).
    fn give_attribute_versions(&mut self, relation: &mut Relation) -> Result<()> {
        if !relation.kind.has_rowtype() {
            return Ok(());
        }
        let Some(known) = self.data.relations.get(&relation.oid).map(|old| old.columns.len()) else {
            if !relation.columns.is_empty() {
                let version = self.store.next_attribute_version(0)?;
                relation.columns.iter_mut().for_each(|c| c.version = version);
            }
            return Ok(());
        };
        for added in known..relation.columns.len() {
            relation.columns[added].version = self.store.next_attribute_version(relation.last_version())?;
        }
        Ok(())
    }

    /// The type of attribute `attnum` of `relation` changed: it and every later one get a new version, as
    /// values made before cannot be read past it (PG `ATExecAlterColumnType`).
    pub(crate) fn renew_attribute_versions(&mut self, relation: Oid, attnum: i16) -> Result<()> {
        let last = self.data.relations.get(&relation).map_or(0, Relation::last_version);
        let version = self.store.next_attribute_version(last)?;
        self.update_relation(relation, |r| {
            r.columns.iter_mut().filter(|c| c.attnum >= attnum).for_each(|c| c.version = version);
            Ok(())
        })
    }

    /// Insert or replace an object (write-through).
    /// The statistics of `relation` as the store shows them, which can be newer than `data`.
    pub(crate) fn stored_stats(&self, relation: Oid) -> Result<Option<std::sync::Arc<crate::model::RelationStats>>> {
        let indexes = self.data.indexes.values().filter(|i| i.table == relation).map(|i| i.oid);
        persist::stats::read_table_stats(&*self.store, relation, indexes)
    }

    pub fn put(&mut self, mut obj: CatalogObject) -> Result<()> {
        if let CatalogObject::Relation(relation) = &mut obj {
            self.give_attribute_versions(relation)?;
        }
        // Statistics are no part of the schema: no version of the catalog changes with them.
        if matches!(obj, CatalogObject::Stats(_)) {
            persist::put_object_version(&mut *self.store, &obj, None)?;
            self.data.insert(obj);
            self.stats_changed = true;
            return Ok(());
        }
        let lost = match &obj {
            CatalogObject::Relation(new) => self.data.relations.get(&new.oid).map(|old| {
                let kept = parents(new);
                parents(old).into_iter().filter(|p| !kept.contains(p)).collect::<Vec<_>>()
            }),
            _ => None,
        };
        if let CatalogObject::Relation(new) = &obj
            && matches!(new.kind, RelKind::Table | RelKind::MatView) && !self.data.relations.contains_key(&new.oid) {
                self.new_storage.push(new.oid);
            }
        let versions = self.version.map(|by| {
            let old = self.data.get(obj.kind(), obj.oid());
            self.data.versions.after_change(old.as_ref(), &obj, by)
        });
        persist::put_object_version(&mut *self.store, &obj, versions.as_ref())?;
        self.note_created_for_default_acl(&obj);
        self.outcome.written.extend(obj.address());
        let shared = pgarbor_common::shared_keys::is_shared_key(&persist::keys::object_key(obj.kind(), obj.oid()));
        self.changed_shared |= shared;
        let key = (obj.oid(), obj.kind());
        self.data.insert(obj);
        match versions {
            Some(versions) => self.data.versions.objects.insert(key, versions),
            None => self.data.versions.objects.remove(&key),
        };
        self.dirty = true;
        self.changed = true;
        for parent in lost.unwrap_or_default() {
            self.set_sticky_flags(parent, |r| r.had_subclass = true)?;
        }
        Ok(())
    }

    /// ANALYZE and VACUUM bring `relhassubclass`, `relhasindex` and `relhastriggers` up to date; other writes
    /// of the statistics (an index build, a DROP) leave them.
    pub fn clear_sticky_flags(&mut self, relation: Oid) -> Result<()> {
        self.set_sticky_flags(relation, |r| (r.had_subclass, r.had_index, r.had_trigger) = (false, false, false))
    }

    /// Apply `f` to a stored relation, writing it back only when that changes it.
    pub(crate) fn set_sticky_flags(&mut self, oid: Oid, f: impl FnOnce(&mut Relation)) -> Result<()> {
        let Some(old) = self.data.relations.get(&oid) else { return Ok(()) };
        let mut new = Relation::clone(old);
        f(&mut new);
        if (new.had_subclass, new.had_index, new.had_trigger) == (old.had_subclass, old.had_index, old.had_trigger) {
            return Ok(());
        }
        self.put(CatalogObject::Relation(new))
    }

    /// Delete an object (write-through); error `cache lookup failed` if it did not exist.
    pub fn remove(&mut self, kind: ObjKind, oid: Oid) -> Result<()> {
        if kind == ObjKind::Stats {
            persist::delete_object(&mut *self.store, kind, oid)?;
            self.data.remove(kind, oid);
            self.stats_changed = true;
            return Ok(());
        }
        if kind != ObjKind::Ext {
            self.forget_dependency_edits(oid, true)?;
        }
        // The ACL of a relation's row type goes with the relation.
        let rowtype = match kind {
            ObjKind::Relation => self.data.relations.get(&oid).map(|r| r.rowtype),
            _ => None,
        };
        if let Some(ExtObject::TypeAcl(a)) = rowtype.and_then(|t| self.data.ext.get(&t)) {
            let acl = a.oid;
            self.remove(ObjKind::Ext, acl)?;
        }
        let lost_parents = match kind {
            ObjKind::Relation => self.data.relations.get(&oid).map(parents).unwrap_or_default(),
            _ => Vec::new(),
        };
        let indexed = match kind {
            ObjKind::Index => self.data.indexes.get(&oid).map(|i| i.table),
            _ => None,
        };
        // The tables that may lose their last trigger: a foreign key puts triggers on both of its tables.
        let triggered: Vec<Oid> = match kind {
            ObjKind::Trigger => self.data.triggers.get(&oid).map(|t| t.relation).into_iter().collect(),
            ObjKind::Constraint => self
                .data
                .constraints
                .get(&oid)
                .and_then(|c| c.fk.as_ref().map(|fk| vec![c.table, fk.ref_table]))
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        // A subscription is removed as the extensibility object it is, from where its kind keeps it.
        let kind = match self.data.ext.get(&oid) {
            Some(crate::model::ExtObject::Subscription(_)) if kind == ObjKind::Ext => ObjKind::Subscription,
            _ => kind,
        };
        if !self.data.remove(kind, oid) {
            return Err(crate::errors::cache_lookup_failed(&format!("{kind:?}").to_lowercase(), oid));
        }
        persist::delete_object(&mut *self.store, kind, oid)?;
        self.removed.insert(oid);
        self.changed_shared |= pgarbor_common::shared_keys::is_shared_key(&persist::keys::object_key(kind, oid));
        self.dirty = true;
        self.changed = true;
        for parent in lost_parents {
            self.set_sticky_flags(parent, |r| r.had_subclass = true)?;
        }
        if let Some(table) = indexed {
            self.set_sticky_flags(table, |r| r.had_index = true)?;
        }
        for table in triggered {
            self.set_sticky_flags(table, |r| r.had_trigger = true)?;
        }
        Ok(())
    }

    /// Set (or with `None` / empty text delete) a description row.
    pub fn set_description(&mut self, key: DescriptionKey, text: Option<&str>) -> Result<()> {
        match text {
            Some(t) if !t.is_empty() => {
                persist::put_description_version(&mut *self.store, &key, t, self.version)?;
                match self.version {
                    Some(version) => self.data.versions.comments.insert(key, version),
                    None => self.data.versions.comments.remove(&key),
                };
                self.data.descriptions.insert(key, t.to_string());
            }
            _ => {
                persist::delete_description(&mut *self.store, &key)?;
                self.data.descriptions.remove(&key);
                self.data.versions.comments.remove(&key);
            }
        }
        self.changed_shared |= pgarbor_common::shared_keys::is_shared_key(&persist::keys::description_key(&key));
        self.dirty = true;
        self.changed = true;
        Ok(())
    }

    /// Delete every description attached to `(classoid, objoid)` (all sub-ids), and every security
    /// label of the object (PG deletes both with the object: `deleteSharedDependencyRecords` and
    /// `DeleteSecurityLabel`).
    pub fn clear_descriptions(&mut self, classoid: Oid, objoid: Oid) -> Result<()> {
        let keys: Vec<DescriptionKey> =
            self.data.descriptions.keys().filter(|k| k.classoid == classoid && k.objoid == objoid).copied().collect();
        for k in keys {
            self.set_description(k, None)?;
        }
        let labels: Vec<SecLabelKey> = self
            .data
            .seclabels
            .keys()
            .filter(|k| k.target.classoid == classoid && k.target.objoid == objoid)
            .cloned()
            .collect();
        for k in labels {
            self.set_seclabel(&k, None)?;
        }
        Ok(())
    }

    /// Set (or with `None` delete) the security label of one provider on one object
    /// (PG `SetSecurityLabel`: an existing label of the same provider is replaced).
    pub fn set_seclabel(&mut self, key: &SecLabelKey, label: Option<&str>) -> Result<()> {
        match label {
            Some(l) => {
                persist::put_seclabel_version(&mut *self.store, key, l, self.version)?;
                match self.version {
                    Some(version) => self.data.versions.seclabels.insert(key.clone(), version),
                    None => self.data.versions.seclabels.remove(key),
                };
                self.data.seclabels.insert(key.clone(), l.to_string());
            }
            None => {
                persist::delete_seclabel(&mut *self.store, key)?;
                self.data.seclabels.remove(key);
                self.data.versions.seclabels.remove(key);
            }
        }
        self.changed_shared |= pgarbor_common::shared_keys::is_shared_key(&persist::keys::seclabel_key(key));
        self.dirty = true;
        self.changed = true;
        Ok(())
    }

    /// Modify a persisted relation in place (clone, mutate, write back).
    /// Whether an existing pg_class entry is built in or belongs to a TOAST table (PG `IsSystemClass`): the
    /// working data holds every other one.
    pub(crate) fn is_system_class(&self, oid: Oid) -> bool {
        let d = &self.data;
        !(d.relations.contains_key(&oid) || d.indexes.contains_key(&oid) || d.sequences.contains_key(&oid))
    }

    pub fn update_relation(&mut self, oid: Oid, f: impl FnOnce(&mut Relation) -> Result<()>) -> Result<()> {
        let mut r = self
            .data
            .relations
            .get(&oid)
            .cloned()
            .ok_or_else(|| crate::errors::cache_lookup_failed("relation", oid))?;
        f(&mut r)?;
        self.put(CatalogObject::Relation(r))
    }

    /// Change the ACLs of a relation, persisted, TOAST, or built in (`apply` must touch nothing else).
    pub fn update_relation_acl(&mut self, oid: Oid, apply: impl FnOnce(&mut Relation) -> Result<()>) -> Result<()> {
        if let Some(builtin) = crate::builtin::builtin_relation(oid)
            .or_else(|| crate::builtin::system_toasts::system_toast_table(oid))
        {
            let mut r = builtin.clone();
            if let Some(crate::model::ExtObject::BuiltinRelationAcl(a)) = self.data.ext.get(&oid) {
                a.apply_to(&mut r);
            }
            apply(&mut r)?;
            let columns = r.column_acls().map(|(attnum, acl)| (attnum, acl.clone())).collect();
            let tablespace = Some(r.tablespace).filter(|space| *space != builtin.tablespace);
            let stored = crate::model::BuiltinRelationAcl { oid, acl: r.acl, columns, tablespace };
            return self.put(CatalogObject::Ext(crate::model::ExtObject::BuiltinRelationAcl(stored)));
        }
        if self.data.relations.contains_key(&oid) {
            return self.update_relation(oid, apply);
        }
        let owner_oid = self
            .data
            .relations
            .iter()
            .find(|(_, r)| r.toast.as_ref().is_some_and(|t| t.table == oid))
            .map(|(o, _)| *o)
            .ok_or_else(|| crate::errors::cache_lookup_failed("relation", oid))?;
        let (mut toast_rel, _) = self
            .data
            .relations
            .get(&owner_oid)
            .and_then(Relation::toast_objects)
            .ok_or_else(|| crate::errors::cache_lookup_failed("relation", oid))?;
        apply(&mut toast_rel)?;
        let acl = toast_rel.acl.clone();
        let column_acls = toast_rel.column_acls().map(|(attnum, a)| (attnum, a.clone())).collect();
        self.update_relation(owner_oid, |owner| {
            if let Some(toast) = &mut owner.toast {
                toast.acl = acl;
                toast.column_acls = column_acls;
            }
            Ok(())
        })
    }

    /// Modify a persisted index.
    pub fn update_index(&mut self, oid: Oid, f: impl FnOnce(&mut Index) -> Result<()>) -> Result<()> {
        let mut r = self.data.indexes.get(&oid).cloned().ok_or_else(|| crate::errors::cache_lookup_failed("index", oid))?;
        f(&mut r)?;
        self.put(CatalogObject::Index(r))
    }

    /// Give a table or an index whose storage was rewritten a new `relfilenode`.
    pub fn new_filenode(&mut self, oid: Oid) -> Result<()> {
        // A built-in system relation or index is not a stored object: its definition is built in and
        // only its ACLs and descriptions can be changed, so there is no stored row to give a new
        // filenode. PG VACUUM FULL on a catalog (pg_am, pg_class, ...) succeeds, so do nothing here.
        if crate::builtin::system_rel(oid).is_some()
            && !self.data.relations.contains_key(&oid)
            && !self.data.indexes.contains_key(&oid)
        {
            return Ok(());
        }
        let filenode = self.new_oid()?;
        if self.data.indexes.contains_key(&oid) {
            self.update_index(oid, |i| {
                i.filenode = filenode;
                Ok(())
            })
        } else {
            self.update_relation(oid, |r| {
                r.filenode = filenode;
                Ok(())
            })
        }
    }

    /// VACUUM FULL rewrote the TOAST table of `table` (and its index) into new files, the table itself is kept.
    pub fn rewritten_toast(&mut self, table: Oid) -> Result<()> {
        if !self.data.relations.get(&table).is_some_and(|r| r.toast.is_some()) {
            return Ok(());
        }
        let (new_table, new_index) = (self.new_oid()?, self.new_oid()?);
        self.update_relation(table, |r| {
            if let Some(toast) = &mut r.toast {
                (toast.table_filenode, toast.index_filenode) = (new_table, new_index);
            }
            Ok(())
        })
    }

    /// REINDEX TABLE rebuilt the index of the TOAST table of `table`, if it has one: in a new file, or when
    /// that went on `concurrently`, as a copy that took its place.
    pub fn rebuilt_toast_index(&mut self, table: Oid, concurrently: bool) -> Result<()> {
        if !self.data.relations.get(&table).is_some_and(|r| r.toast.is_some()) {
            return Ok(());
        }
        let new = self.new_oid()?;
        self.update_relation(table, |r| {
            if let Some(toast) = &mut r.toast {
                (toast.index, toast.index_filenode) = if concurrently { (new, 0) } else { (toast.index, new) };
            }
            Ok(())
        })
    }

    /// Modify a persisted sequence.
    pub fn update_sequence(&mut self, oid: Oid, f: impl FnOnce(&mut Sequence) -> Result<()>) -> Result<()> {
        let mut r =
            self.data.sequences.get(&oid).cloned().ok_or_else(|| crate::errors::cache_lookup_failed("sequence", oid))?;
        f(&mut r)?;
        self.put(CatalogObject::Sequence(r))
    }

    /// Modify a persisted user type.
    pub fn update_type(&mut self, oid: Oid, f: impl FnOnce(&mut TypeObj) -> Result<()>) -> Result<()> {
        let mut r = self.data.types.get(&oid).cloned().ok_or_else(|| crate::errors::cache_lookup_failed("type", oid))?;
        f(&mut r)?;
        self.put(CatalogObject::Type(r))
    }

    /// Modify a persisted constraint.
    pub fn update_constraint(&mut self, oid: Oid, f: impl FnOnce(&mut Constraint) -> Result<()>) -> Result<()> {
        let mut r =
            self.data.constraints.get(&oid).cloned().ok_or_else(|| crate::errors::cache_lookup_failed("constraint", oid))?;
        f(&mut r)?;
        self.put(CatalogObject::Constraint(r))
    }

    /// Modify a persisted schema.
    pub fn update_namespace(&mut self, oid: Oid, f: impl FnOnce(&mut Namespace) -> Result<()>) -> Result<()> {
        let mut r =
            self.data.namespaces.get(&oid).cloned().ok_or_else(|| crate::errors::cache_lookup_failed("schema", oid))?;
        f(&mut r)?;
        self.put(CatalogObject::Namespace(r))
    }

    /// Modify a persisted role.
    pub fn update_role(&mut self, oid: Oid, f: impl FnOnce(&mut Role) -> Result<()>) -> Result<()> {
        let mut r = self.data.roles.get(&oid).cloned().ok_or_else(|| crate::errors::cache_lookup_failed("role", oid))?;
        f(&mut r)?;
        self.put(CatalogObject::Role(r))
    }

    /// Modify a persisted function.
    pub fn update_function(&mut self, oid: Oid, f: impl FnOnce(&mut Function) -> Result<()>) -> Result<()> {
        let mut r =
            self.data.functions.get(&oid).cloned().ok_or_else(|| crate::errors::cache_lookup_failed("function", oid))?;
        f(&mut r)?;
        self.put(CatalogObject::Function(r))
    }

    /// Modify a persisted or built-in template database row (materializing it on first write).
    pub fn update_database(&mut self, oid: Oid, f: impl FnOnce(&mut Database) -> Result<()>) -> Result<()> {
        let mut r = match self.data.databases.get(&oid).cloned() {
            Some(r) => r,
            None => self
                .snapshot()?
                .database(oid)
                .cloned()
                .ok_or_else(|| crate::errors::cache_lookup_failed("database", oid))?,
        };
        f(&mut r)?;
        self.put(CatalogObject::Database(r))
    }

    /// Queue a NOTICE for the client.
    /// Take the NOTICEs queued so far (the DDL driver forwards them even when the statement fails,
    /// like PG which sends each NOTICE as it is raised).
    pub fn take_notices(&mut self) -> Vec<PgError> {
        std::mem::take(&mut self.outcome.notices)
    }
    pub fn notice(&mut self, n: PgError) {
        self.outcome.notices.push(n);
    }

    /// Queue executor work.
    pub fn follow_up(&mut self, f: FollowUp) {
        self.outcome.follow_ups.push(f);
    }

    /// Record a created object.
    pub fn record_created(&mut self, a: ObjectAddress) {
        self.outcome.created.push(a);
    }

    /// Record a dropped object.
    pub fn record_dropped(&mut self, a: ObjectAddress) {
        // A direct removal is one the statement named.
        self.record_dropped_as(a, true, false);
    }

    /// Record a dropped object with how the deletion reached it.
    pub(crate) fn record_dropped_as(&mut self, a: ObjectAddress, original: bool, normal: bool) {
        self.outcome.dropped.push(a);
        if original {
            self.outcome.dropped_original.push(a);
        }
        if normal {
            self.outcome.dropped_normal.push(a);
        }
    }

    /// Whether the statement has written anything yet.
    pub fn has_changes(&self) -> bool {
        self.changed
    }

    /// Finish the statement (module docs, step 5).
    /// The session has `allow_system_table_mods` on.
    pub fn allowing_system_table_mods(mut self, allow: bool) -> Self {
        self.system_table_mods = allow;
        self
    }

    pub fn finish_statement(mut self, stamp: u64) -> Result<DdlResult> {
        self.apply_default_acls()?;
        self.record_new_storage_horizon()?;
        let CatalogTxn { store, mut data, outcome, changed, stats_changed, changed_shared, base_version, .. } = self;
        if stats_changed {
            // Random, so two writers never leave the same one; a commit stamps its number instead.
            store.put(&persist::stats::own_stats_stamp_key(), &stamp.to_be_bytes())?;
            data.stats_stamp.1 = stamp;
        }
        if changed_shared {
            persist::bump_shared_version(&mut *store, stamp)?;
        }
        let version = if changed { persist::bump_version(&mut *store, stamp)? } else { base_version };
        let snapshot = CatalogSnapshot::build(version, data)?;
        Ok(DdlResult { outcome, version, snapshot, changed })
    }
}

/// The inheritance and partition parents of a relation.
pub(crate) fn parents(rel: &Relation) -> Vec<Oid> {
    rel.inherits.iter().copied().chain(rel.partition_of.as_ref().map(|(p, _)| *p)).collect()
}


impl CatalogSnapshot {
    /// Whether [`CatalogTxn::clear_sticky_flags`] would change what `pg_class` shows for `relation`: a flag
    /// is set and nothing is left that sets it.
    pub fn has_stale_class_flags(&self, relation: Oid) -> bool {
        let Some(rel) = self.relation(relation) else { return false };
        rel.had_index && self.indexes_of(relation).is_empty()
            || rel.had_trigger && !self.has_triggers(relation)
            || rel.had_subclass
                && !self.data().relations.values().any(|r| {
                    r.inherits.contains(&relation) || r.partition_of.as_ref().is_some_and(|(p, _)| *p == relation)
                })
    }
}
