//! Public constraint lifecycle operations split from `constraint.rs`.

use super::*;

impl<'a> CatalogTxn<'a> {
    /// Create all constraints of a NEW (empty) table in PG's order: CHECKs, NOT NULLs (explicit,
    /// serial/identity, then PRIMARY KEY columns lacking one), PRIMARY KEY/UNIQUE, FOREIGN KEYs.
    /// `NotNull` specs and `ColumnSpec::not_null` are already folded by `create_table` into `specs`
    /// (it appends a `ConstraintSpecKind::NotNull` per not-null/identity/serial column). Returns
    /// the created constraint OIDs in creation order.
    // CONTRACT
    pub fn add_constraints_to_new_table(&mut self, table: Oid, specs: &[ConstraintSpec]) -> Result<Vec<Oid>> {
        let rel = self.con_rel(table)?;
        let mut checks: Vec<&ConstraintSpec> = Vec::new();
        let mut not_nulls: Vec<(i16, &ConstraintSpec)> = Vec::new();
        let mut primaries: Vec<&ConstraintSpec> = Vec::new();
        let mut uniques: Vec<&ConstraintSpec> = Vec::new();
        let mut fks: Vec<&ConstraintSpec> = Vec::new();
        let mut exclusions: Vec<&ConstraintSpec> = Vec::new();
        for s in specs {
            match &s.kind {
                ConstraintSpecKind::UsingIndex { .. } => {
                    return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot use an existing index in CREATE TABLE"));
                }
                ConstraintSpecKind::Exclusion { .. } => exclusions.push(s),
                ConstraintSpecKind::Check { .. } => checks.push(s),
                ConstraintSpecKind::NotNull { column, .. } => {
                    let attnum = rel
                        .column_by_name(column)
                        .map(|c| c.attnum)
                        .ok_or_else(|| errors::column_of_relation_does_not_exist(column, &rel.name))?;
                    not_nulls.push((attnum, s));
                }
                ConstraintSpecKind::PrimaryKey { .. } => primaries.push(s),
                ConstraintSpecKind::Unique { .. } => uniques.push(s),
                ConstraintSpecKind::ForeignKey { .. } => fks.push(s),
            }
        }
        not_nulls.sort_by_key(|(a, _)| *a);

        let mut out: Vec<Oid> = Vec::new();
        for s in checks {
            out.extend(self.con_add(table, s, true)?);
        }
        for (_, s) in not_nulls {
            out.extend(self.con_add(table, s, true)?);
        }
        for s in primaries.into_iter().chain(uniques).chain(exclusions) {
            out.extend(self.con_add(table, s, true)?);
        }
        for s in fks {
            out.extend(self.con_add(table, s, true)?);
        }
        Ok(out)
    }

    /// ALTER TABLE `table` ADD CONSTRAINT (module docs). Requires table ownership and a
    /// table-like relation (`Table`); queues follow-ups. Returns the created constraint OIDs
    /// (PK: the NOT NULL constraints it created, then the PK constraint).
    // CONTRACT
    pub fn add_constraint(&mut self, table: Oid, spec: &ConstraintSpec) -> Result<Vec<Oid>> {
        // A foreign table takes CHECK and NOT NULL constraints (PG `ATPrepAddConstraint`); keys are refused.
        let foreign_check = self.con_rel(table)?.kind == RelKind::ForeignTable
            && matches!(spec.kind, ConstraintSpecKind::Check { .. } | ConstraintSpecKind::NotNull { .. });
        if foreign_check {
            self.require_owner(&ObjectAddress::relation(table))?;
        } else {
            self.con_check_target(table, "ADD CONSTRAINT")?;
        }
        let created = self.con_add(table, spec, false)?;
        for index in self.con_backing_indexes(&created) {
            self.propagate_index(index)?;
        }
        Ok(created)
    }

    /// The indexes that back the primary key and unique constraints among `constraints`.
    fn con_backing_indexes(&self, constraints: &[Oid]) -> Vec<Oid> {
        constraints
            .iter()
            .filter_map(|c| self.data.constraints.get(c))
            .filter(|c| matches!(c.kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique))
            .map(|c| c.index)
            .collect()
    }

    /// Add (or find) the NOT NULL constraint of column `attnum` and set `Column::not_null`.
    /// Returns `(constraint_oid, created)`: when a NOT NULL constraint already exists it is reused
    /// (`created = false`, no follow-up). When created and `validate`, queues
    /// `FollowUp::ValidateNotNull`. `name = None` -> `t_a_not_null`.
    // CONTRACT
    pub fn ensure_not_null(&mut self, table: Oid, attnum: i16, name: Option<&str>, validate: bool) -> Result<(Oid, bool)> {
        let rel = self.con_rel(table)?;
        let col = match rel.column(attnum) {
            Some(c) if !c.dropped => c.clone(),
            _ => {
                if attnum < 1 {
                    return Err(errors::cannot_alter_system_column(system_column_name(attnum)));
                }
                return Err(PgError::new(
                    SqlState::UNDEFINED_COLUMN,
                    format!("column number {attnum} of relation \"{}\" does not exist", rel.name),
                ));
            }
        };

        // Reuse an existing NOT NULL constraint of the column.
        let existing = self
            .data
            .constraints
            .values()
            .find(|c| c.table == table && c.kind == ConstraintKind::NotNull && c.columns.len() == 1 && c.columns[0] == attnum)
            .map(|c| c.oid);
        if let Some(oid) = existing {
            if !col.not_null {
                self.update_relation(table, |r| {
                    if let Some(c) = r.columns.iter_mut().find(|c| c.attnum == attnum) {
                        c.not_null = true;
                    }
                    Ok(())
                })?;
            }
            return Ok((oid, false));
        }

        let cname = match name {
            Some(n) => {
                if self.con_find(table, n).is_some() {
                    return Err(errors::constraint_already_exists(n, &rel.name));
                }
                n.to_string()
            }
            None => {
                let snap = self.snapshot()?;
                naming::choose_constraint_name(&snap, rel.namespace, &rel.name, Some(&col.name), "not_null", &[])?
            }
        };
        let oid = self.new_oid()?;
        let con = Constraint {
            oid,
            name: cname,
            namespace: rel.namespace,
            kind: ConstraintKind::NotNull,
            table,
            domain: 0,
            columns: vec![attnum],
            index: 0,
            deferrable: false,
            initially_deferred: false,
            validated: true,
            enforced: true,
            is_local: true,
            inh_count: 0,
            exclusion_ops: Vec::new(),
            detached: false,
            referenced_side: false,
            no_inherit: false,
            period: false,
            fk: None,
            check: None,
            parent: 0,
            triggers: Vec::new(),
        };
        self.put(CatalogObject::Constraint(con))?;
        self.update_relation(table, |r| {
            if let Some(c) = r.columns.iter_mut().find(|c| c.attnum == attnum) {
                c.not_null = true;
            }
            Ok(())
        })?;
        self.record_created(ObjectAddress::constraint(oid));
        if validate {
            self.follow_up(FollowUp::ValidateNotNull { table, attnum });
        }
        Ok((oid, true))
    }

    /// ALTER TABLE DROP CONSTRAINT `name`: owner check; missing -> 42704 `constraint "c" of
    /// relation "t" does not exist` or (`missing_ok`) NOTICE `constraint "c" of relation "t" does
    /// not exist, skipping` and `Ok(false)`. Drops through `drop_objects([constraint], behavior)`:
    /// the backing index goes with PK/UNIQUE (INTERNAL dep); an FK from another table that depends
    /// on this PK/UNIQUE index blocks under RESTRICT (oracle: 2BP01 `cannot drop constraint t_pkey
    /// on table t because other objects depend on it` DETAIL `constraint t2_x_fkey on table t2
    /// depends on index t_pkey` HINT `Use DROP ... CASCADE to drop the dependent objects too.`).
    /// Dropping a PRIMARY KEY leaves its NOT NULL constraints (oracle: `t_id_not_null` remains and
    /// `attnotnull` stays true). Dropping a NOT NULL constraint clears `Column::not_null` (same as
    /// `DROP NOT NULL`, which refuses identity columns and primary-key columns:
    /// `errors::column_is_identity`, `errors::column_in_primary_key`).
    // CONTRACT
    pub fn drop_constraint(&mut self, table: Oid, name: &str, behavior: DropBehavior, missing_ok: bool) -> Result<bool> {
        let rel = self.con_check_target(table, "DROP CONSTRAINT")?;
        let Some(con) = self.con_find(table, name) else {
            if missing_ok {
                self.notice(errors::constraint_does_not_exist_skipping(name, &rel.name));
                return Ok(false);
            }
            return Err(errors::constraint_does_not_exist(name, &rel.name));
        };
        if con.kind == ConstraintKind::NotNull
            && let Some(&attnum) = con.columns.first() {
                let col_name = rel.column(attnum).map(|c| c.name.clone()).unwrap_or_default();
                let in_pk = self
                    .data
                    .constraints
                    .values()
                    .any(|c| c.table == table && c.kind == ConstraintKind::PrimaryKey && c.columns.contains(&attnum));
                if in_pk {
                    return Err(errors::column_in_primary_key(&col_name));
                }
                let in_identity = rel.replica_identity == ReplicaIdentity::Index
                    && self.data.indexes.values().any(|i| {
                        i.table == table
                            && i.replident
                            && i.keys.iter().take(usize::from(i.n_key_columns)).any(|k| k.column == Some(attnum))
                    });
                if in_identity {
                    return Err(PgError::new(
                        SqlState::INVALID_TABLE_DEFINITION,
                        format!("column \"{col_name}\" is in index used as replica identity"),
                    ));
                }
                if rel.column(attnum).is_some_and(|c| c.identity.is_some()) {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("column \"{col_name}\" of relation \"{}\" is an identity column", rel.name),
                    ));
                }
            }

        if con.kind == ConstraintKind::ForeignKey && con.parent != 0 {
            return Err(PgError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                format!("cannot drop inherited constraint \"{name}\" of relation \"{}\"", rel.name),
            ));
        }
        self.drop_objects(&[ObjectAddress::constraint(con.oid)], behavior)?;
        Ok(true)
    }

    /// ALTER TABLE RENAME CONSTRAINT old TO new: owner; new name free on the table (42710 as
    /// above); for PK/UNIQUE also renames the backing index to the new name (PG
    /// `RenameConstraintById` + `RenameRelationInternal`; index name clash -> 42P07). Missing old
    /// name -> 42704 `constraint "x" for table "t" does not exist` (this PG message differs from
    /// DROP: `constraint \"%s\" for table \"%s\" does not exist`).
    // CONTRACT
    pub fn rename_constraint(&mut self, table: Oid, old_name: &str, new_name: &str) -> Result<()> {
        let rel = self.con_check_target(table, "RENAME CONSTRAINT")?;
        let Some(con) = self.con_find(table, old_name) else {
            return Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("constraint \"{old_name}\" for table \"{}\" does not exist", rel.name),
            ));
        };
        let backed_by_index = matches!(
            con.kind,
            ConstraintKind::PrimaryKey | ConstraintKind::Unique | ConstraintKind::Exclusion
        ) && con.index != 0
            && self.data.indexes.contains_key(&con.index);
        if backed_by_index {
            let snap = self.snapshot()?;
            if snap.class_in_namespace(rel.namespace, new_name).is_some() {
                return Err(errors::relation_already_exists(new_name));
            }
        }
        if self.con_find(table, new_name).is_some() {
            return Err(errors::constraint_already_exists(new_name, &rel.name));
        }
        if backed_by_index {
            self.update_index(con.index, |i| {
                i.name = new_name.to_string();
                Ok(())
            })?;
        }
        self.update_constraint(con.oid, |c| {
            c.name = new_name.to_string();
            Ok(())
        })
    }

    /// ALTER TABLE VALIDATE CONSTRAINT: only CHECK and FOREIGN KEY (`errors::constraint_not_fk_or_check`,
    /// 42809); already valid -> no-op. Sets `validated = true` and queues `ValidateCheck` /
    /// `ValidateForeignKey` (the executor raises 23514/23503 if rows violate; the statement then
    /// rolls back, restoring `validated = false`). Missing -> 42704 `constraint "c" of relation
    /// "t" does not exist`.
    // CONTRACT
    pub fn validate_constraint(&mut self, table: Oid, name: &str) -> Result<()> {
        let rel = self.con_check_target(table, "VALIDATE CONSTRAINT")?;
        self.validate_constraint_of(&rel, name)
    }

    /// [`Self::validate_constraint`] of a relation that may take the command: the command itself refuses a
    /// foreign table, while its recursion from a parent reaches one.
    pub(crate) fn validate_constraint_of(&mut self, rel: &Relation, name: &str) -> Result<()> {
        let table = rel.oid;
        let Some(con) = self.con_find(table, name) else {
            return Err(errors::constraint_does_not_exist(name, &rel.name));
        };
        if !matches!(con.kind, ConstraintKind::Check | ConstraintKind::ForeignKey | ConstraintKind::NotNull) {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("cannot validate constraint \"{name}\" of relation \"{}\"", rel.name),
            )
            .with_detail("This operation is not supported for this type of constraint."));
        }
        if !con.enforced {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "cannot validate NOT ENFORCED constraint",
            ));
        }
        if con.validated {
            return Ok(());
        }
        self.update_constraint(con.oid, |c| {
            c.validated = true;
            Ok(())
        })?;
        if con.kind == ConstraintKind::ForeignKey {
            for below in self.derived_foreign_keys(con.oid) {
                self.update_constraint(below, |c| {
                    c.validated = true;
                    Ok(())
                })?;
            }
            self.follow_up(FollowUp::ValidateForeignKey { table, constraint: con.oid });
        } else if con.kind == ConstraintKind::NotNull {
            if let Some(&attnum) = con.columns.first() {
                self.follow_up(FollowUp::ValidateNotNull { table, attnum });
            }
        } else {
            self.follow_up(FollowUp::ValidateCheck { table, constraint: con.oid });
        }
        Ok(())
    }

    /// ALTER TABLE ONLY `table` ADD PRIMARY KEY / UNIQUE / EXCLUDE on a partitioned table: the
    /// partitions get no index, so the new one is invalid while there are any.
    pub(crate) fn add_index_constraint_only(&mut self, table: Oid, spec: &ConstraintSpec) -> Result<()> {
        self.con_check_target(table, "ADD CONSTRAINT")?;
        // The table has no rows of its own: nothing to build or validate.
        for oid in self.con_add(table, spec, true)? {
            let index = self.data.constraints.get(&oid).map_or(0, |c| c.index);
            if index != 0 {
                self.leave_index_unpropagated(index)?;
            }
        }
        Ok(())
    }

    /// Every foreign key row derived, at any depth, from constraint `top`.
    fn derived_foreign_keys(&self, top: Oid) -> Vec<Oid> {
        let mut found = vec![top];
        let mut next = 0;
        while let Some(&parent) = found.get(next) {
            next += 1;
            found.extend(
                self.data
                    .constraints
                    .values()
                    .filter(|c| c.kind == ConstraintKind::ForeignKey && c.parent == parent)
                    .map(|c| c.oid),
            );
        }
        found.split_off(1)
    }

    /// `Constraint "c" is derived from constraint "p" of relation "t".`, naming the topmost ancestor.
    fn derived_from(&mut self, con: &Constraint) -> Result<String> {
        let snap = self.snapshot()?;
        let mut top = con;
        while let Some(up) = snap.constraint(top.parent).filter(|_| top.parent != 0) {
            top = up;
        }
        let table = snap.relation(top.table).map(|r| r.name.as_str()).unwrap_or_default();
        Ok(format!("Constraint \"{}\" is derived from constraint \"{}\" of relation \"{table}\".", con.name, top.name))
    }

    /// ALTER TABLE ALTER CONSTRAINT c [NOT] DEFERRABLE / INITIALLY ... / [NOT] ENFORCED: FK only for
    /// deferrability (`errors::constraint_not_foreign_key`, 42809); `initially_deferred` without
    /// `deferrable` -> 42601? (binder). Updates the flags.
    // CONTRACT
    pub fn alter_constraint(
        &mut self,
        table: Oid,
        name: &str,
        deferrable: Option<bool>,
        initially_deferred: Option<bool>,
        enforced: Option<bool>,
        inherit: Option<bool>,
    ) -> Result<()> {
        let rel = self.con_check_target(table, "ALTER CONSTRAINT")?;
        let Some(con) = self.con_find(table, name) else {
            return Err(errors::constraint_does_not_exist(name, &rel.name));
        };
        let alter_deferrability = deferrable.is_some() || initially_deferred.is_some();
        if alter_deferrability && con.kind != ConstraintKind::ForeignKey {
            return Err(errors::constraint_not_foreign_key(name, &rel.name));
        }
        if enforced.is_some() && con.kind != ConstraintKind::ForeignKey {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("cannot alter enforceability of constraint \"{name}\" of relation \"{}\"", rel.name),
            ));
        }
        if inherit.is_some() && con.kind != ConstraintKind::NotNull {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("constraint \"{name}\" of relation \"{}\" is not a not-null constraint", rel.name),
            ));
        }
        if inherit == Some(false) && con.inh_count > 0 {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot alter inherited constraint \"{name}\" on relation \"{}\"", rel.name),
            ));
        }
        if inherit == Some(false) && rel.kind == RelKind::PartitionedTable {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("not-null constraint \"{name}\" on partitioned table \"{}\" cannot be NO INHERIT", rel.name),
            ));
        }
        if let Some(inherit) = inherit
            && inherit == con.no_inherit {
                self.set_not_null_inheritability(&rel, &con, inherit)?;
            }
        if con.parent != 0 {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot alter constraint \"{name}\" on relation \"{}\"", rel.name),
            )
            .with_detail(self.derived_from(&con)?)
            .with_hint("You may alter the constraint it derives from instead."));
        }

        // New deferrability: INITIALLY DEFERRED implies DEFERRABLE; NOT DEFERRABLE implies IMMEDIATE.
        let mut new_deferrable = con.deferrable;
        let mut new_deferred = con.initially_deferred;
        if alter_deferrability {
            new_deferrable = deferrable.unwrap_or(initially_deferred == Some(true) || con.deferrable);
            new_deferred = initially_deferred.unwrap_or(false);
            if new_deferred && !new_deferrable {
                return Err(PgError::syntax("constraint declared INITIALLY DEFERRED must be DEFERRABLE", None));
            }
        }
        let mut new_enforced = con.enforced;
        let mut new_validated = con.validated;
        let mut queue_validation = false;
        if let Some(e) = enforced
            && e != con.enforced {
                // PG: NOT ENFORCED constraints are always marked invalid; enabling validates at once.
                new_enforced = e;
                new_validated = e;
                queue_validation = e;
            }

        let changed = new_deferrable != con.deferrable
            || new_deferred != con.initially_deferred
            || new_enforced != con.enforced
            || new_validated != con.validated;
        if !changed {
            return Ok(());
        }
        let below = self.derived_foreign_keys(con.oid);
        for oid in std::iter::once(con.oid).chain(below) {
            // PG makes the triggers of a key that is enforced from now on, and drops those of one that no longer is.
            let row = self.data.constraints.get(&oid).cloned().unwrap_or_else(|| con.clone());
            let as_enforced = Constraint { enforced: new_enforced, ..row };
            let triggers = if new_enforced == con.enforced { None } else { Some(self.trigger_oids(&as_enforced)?) };
            self.update_constraint(oid, |c| {
                c.deferrable = new_deferrable;
                c.initially_deferred = new_deferred;
                c.enforced = new_enforced;
                c.validated = new_validated;
                if let Some(triggers) = triggers {
                    c.triggers = triggers;
                }
                Ok(())
            })?;
            // PG leaves `relhastriggers` set when it drops the triggers, on both tables.
            if con.enforced && !new_enforced {
                let tables = [Some(as_enforced.table), as_enforced.fk.as_ref().map(|fk| fk.ref_table)];
                for table in tables.into_iter().flatten() {
                    self.set_sticky_flags(table, |r| r.had_trigger = true)?;
                }
            }
        }
        if queue_validation {
            self.follow_up(FollowUp::ValidateForeignKey { table, constraint: con.oid });
        }
        Ok(())
    }

    /// OIDs for the triggers of the new constraint `con`.
    pub(crate) fn trigger_oids(&mut self, con: &Constraint) -> Result<Vec<Oid>> {
        std::iter::repeat_with(|| self.new_oid()).take(con.trigger_count()).collect()
    }

    /// Find the UNIQUE/PRIMARY index of `ref_table` whose key column set equals `ref_attnums` (any
    /// order; non-partial, no expressions, no INCLUDE columns counted, valid). Prefers the primary
    /// key, then the lowest OID. Returns `(index_oid, ref_attnums reordered?)` - PG keeps the
    /// order given by the FK, so only the index OID is returned. None if no match.
    // CONTRACT
    pub fn find_referenced_index(&mut self, ref_table: Oid, ref_attnums: &[i16]) -> Result<Option<Oid>> {
        Ok(find_unique_index(&self.data, ref_table, ref_attnums, true, false))
    }
}
