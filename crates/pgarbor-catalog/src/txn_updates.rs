use super::*;

impl<'a> CatalogTxn<'a> {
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
