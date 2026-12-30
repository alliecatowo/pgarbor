//! ADD CONSTRAINT dispatch and CHECK / EXCLUDE / USING INDEX helpers split from `constraint.rs`.

use super::*;

impl<'a> CatalogTxn<'a> {
    /// Dispatch one constraint spec (`creating` = inside CREATE TABLE of an empty table).
    pub(super) fn con_add(&mut self, table: Oid, spec: &ConstraintSpec, creating: bool) -> Result<Vec<Oid>> {
        if spec.not_valid
            && !matches!(
                spec.kind,
                ConstraintSpecKind::Check { .. } | ConstraintSpecKind::ForeignKey { .. } | ConstraintSpecKind::NotNull { .. }
            )
        {
            return Err(PgError::syntax("NOT VALID is only supported for CHECK and FOREIGN KEY constraints", None));
        }
        if spec.initially_deferred && !spec.deferrable {
            return Err(PgError::syntax("constraint declared INITIALLY DEFERRED must be DEFERRABLE", None));
        }
        if !spec.enforced {
            let kind_word = match &spec.kind {
                ConstraintSpecKind::PrimaryKey { .. } => Some("PRIMARY KEY"),
                ConstraintSpecKind::Unique { .. } => Some("UNIQUE"),
                ConstraintSpecKind::NotNull { .. } => Some("NOT NULL"),
                _ => None,
            };
            if let Some(w) = kind_word {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("{w} constraints cannot be marked NOT ENFORCED"),
                ));
            }
        }
        match &spec.kind {
            ConstraintSpecKind::UsingIndex { index, primary } => {
                self.con_add_using_index(table, spec, index, *primary, creating)
            }
            ConstraintSpecKind::PrimaryKey { columns, include } => {
                let p = IndexConstraintParams { columns, include, primary: true, nulls_not_distinct: false, existing: None };
                self.con_add_index_constraint(table, spec, &p, creating)
            }
            ConstraintSpecKind::Unique { columns, include, nulls_not_distinct } => {
                let p = IndexConstraintParams { columns, include, primary: false, nulls_not_distinct: *nulls_not_distinct, existing: None };
                self.con_add_index_constraint(table, spec, &p, creating)
            }
            ConstraintSpecKind::Check { expr, columns, no_inherit } => {
                if spec.deferrable {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "CHECK constraints cannot be marked DEFERRABLE",
                    ));
                }
                self.con_add_check(table, spec, expr, columns, *no_inherit, creating)
            }
            ConstraintSpecKind::NotNull { column, no_inherit } => {
                if spec.deferrable {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "NOT NULL constraints cannot be marked DEFERRABLE",
                    ));
                }
                let rel = self.con_rel(table)?;
                if *no_inherit && rel.kind == RelKind::PartitionedTable {
                    return Err(errors::partitioned_not_null_no_inherit());
                }
                let attnum = rel
                    .column_by_name(column)
                    .map(|c| c.attnum)
                    .ok_or_else(|| errors::column_of_relation_does_not_exist(column, &rel.name))?;
                // CREATE TABLE ignores NOT VALID: there are no rows to leave unchecked.
                let not_valid = spec.not_valid && !creating;
                let existing = self
                    .data
                    .constraints
                    .values()
                    .find(|c| c.table == table && c.kind == ConstraintKind::NotNull && c.columns.first() == Some(&attnum));
                if let Some(con) = existing {
                    // PG `AdjustNotNullInheritance`.
                    if con.no_inherit != *no_inherit {
                        return Err(PgError::new(
                            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            format!(
                                "cannot change NO INHERIT status of NOT NULL constraint \"{}\" on relation \"{}\"",
                                con.name, rel.name
                            ),
                        )
                        .with_hint("You might need to make the existing constraint inheritable using ALTER TABLE ... ALTER CONSTRAINT ... INHERIT."));
                    }
                    if !con.validated && !not_valid {
                        return Err(PgError::new(
                            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            format!("incompatible NOT VALID constraint \"{}\" on relation \"{}\"", con.name, rel.name),
                        )
                        .with_hint("You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT."));
                    }
                    if spec.name.as_deref().is_some_and(|n| n != con.name) {
                        return Err(PgError::new(
                            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            format!(
                                "cannot create not-null constraint \"{}\" on column \"{column}\" of table \"{}\"",
                                spec.name.as_deref().unwrap_or_default(),
                                rel.name
                            ),
                        )
                        .with_detail(format!("A not-null constraint named \"{}\" already exists for this column.", con.name)));
                    }
                    // Declared on this table too, an inherited constraint becomes a local one as well.
                    if !con.is_local {
                        self.update_constraint(con.oid, |c| {
                            c.is_local = true;
                            Ok(())
                        })?;
                    }
                }
                let (oid, created) =
                    self.ensure_not_null(table, attnum, spec.name.as_deref(), !creating && !not_valid)?;
                if created && (not_valid || *no_inherit) {
                    self.update_constraint(oid, |c| {
                        c.validated = !not_valid;
                        c.no_inherit = *no_inherit;
                        Ok(())
                    })?;
                }
                Ok(if created { vec![oid] } else { Vec::new() })
            }
            ConstraintSpecKind::ForeignKey {
                columns,
                ref_table,
                ref_columns,
                on_update,
                on_delete,
                match_type,
                delete_set_columns,
            } => {
                let p = FkParams {
                    columns,
                    ref_table: *ref_table,
                    ref_columns,
                    on_update: *on_update,
                    on_delete: *on_delete,
                    match_type: *match_type,
                    delete_set_columns,
                };
                self.con_add_fk(table, spec, &p, creating)
            }
            ConstraintSpecKind::Exclusion { method, user_am, keys, operators, include, predicate } => {
                let p = ExclusionParams { method: *method, user_am: *user_am, keys, operators, include, predicate: predicate.as_ref() };
                self.con_add_exclusion(table, spec, &p, creating)
            }
        }
    }

    /// Turn an existing unique index into the backing index of a PRIMARY KEY or UNIQUE constraint
    /// (PG `transformIndexConstraint`).
    fn con_add_using_index(
        &mut self,
        table: Oid,
        spec: &ConstraintSpec,
        index_name: &str,
        primary: bool,
        creating: bool,
    ) -> Result<Vec<Oid>> {
        let rel = self.con_rel(table)?;
        let env = self.env()?;
        // PG `transformIndexConstraint` reports every check on the index at the constraint's location.
        let at = spec.position;
        let located = |e: PgError| match at {
            Some(p) => e.with_position(p),
            None => e,
        };
        let Some(idx) = self.data.indexes.values().find(|i| i.namespace == rel.namespace && i.name == index_name) else {
            return Err(located(PgError::new(SqlState::UNDEFINED_OBJECT, format!("index \"{index_name}\" does not exist"))));
        };
        let state_error = |message: String| located(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, message));
        let unusable = |message: String| {
            located(
                PgError::new(SqlState::WRONG_OBJECT_TYPE, message)
                    .with_detail("Cannot create a primary key or unique constraint using such an index."),
            )
        };
        if idx.constraint.is_some() {
            return Err(state_error(format!("index \"{index_name}\" is already associated with a constraint")));
        }
        if idx.table != table {
            return Err(state_error(format!("index \"{index_name}\" does not belong to table \"{}\"", rel.name)));
        }
        if !idx.valid {
            return Err(state_error(format!("index \"{index_name}\" is not valid")));
        }
        if !idx.unique {
            return Err(unusable(format!("\"{index_name}\" is not a unique index")));
        }
        if idx.keys.iter().any(|k| k.expr.is_some()) {
            return Err(unusable(format!("index \"{index_name}\" contains expressions")));
        }
        if idx.predicate.is_some() {
            return Err(unusable(format!("\"{index_name}\" is a partial index")));
        }
        if !idx.immediate && !spec.deferrable {
            return Err(unusable(format!("\"{index_name}\" is a deferrable index")));
        }
        if idx.am_oid() != IndexMethod::Btree.am_oid() {
            return Err(located(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("index \"{index_name}\" is not a btree"))));
        }
        let n_key = usize::from(idx.n_key_columns);
        let mut columns = Vec::with_capacity(n_key);
        let mut include = Vec::new();
        for (at, key) in idx.keys.iter().enumerate() {
            let column = key
                .column
                .and_then(|a| rel.columns.iter().find(|c| c.attnum == a))
                .ok_or_else(|| PgError::internal("index key without a column"))?;
            if at >= n_key {
                include.push(column.name.clone());
                continue;
            }
            let default_class = crate::index_am::default_opclass(&env, column.type_id.oid, IndexMethod::Btree);
            let default_order = default_class == Some(key.opclass) && key.collation == column.collation;
            if key.descending || key.nulls_first || !default_order {
                return Err(unusable(format!(
                    "index \"{index_name}\" column number {} does not have default sorting behavior",
                    at + 1
                )));
            }
            columns.push(column.name.clone());
        }
        // PG checks the index in the parser (above) before ATExecAddIndexConstraint refuses partitioned tables.
        if rel.kind == RelKind::PartitionedTable {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "ALTER TABLE / ADD CONSTRAINT USING INDEX is not supported on partitioned tables",
            ));
        }
        let (index, nulls_not_distinct) = (idx.oid, idx.nulls_not_distinct);
        let p = IndexConstraintParams { columns: &columns, include: &include, primary, nulls_not_distinct, existing: Some(index) };
        self.con_add_index_constraint(table, spec, &p, creating)
    }

    /// EXCLUDE: the backing index and the constraint row (module docs).
    fn con_add_exclusion(
        &mut self,
        table: Oid,
        spec: &ConstraintSpec,
        p: &ExclusionParams<'_>,
        creating: bool,
    ) -> Result<Vec<Oid>> {
        let rel = self.con_rel(table)?;
        if matches!(p.method, IndexMethod::Gin | IndexMethod::Brin) {
            return Err(p.method.unsupported("exclusion constraints"));
        }
        if p.keys.len() != p.operators.len() {
            return Err(PgError::internal("exclusion constraint without one operator per key"));
        }
        let snap = self.snapshot()?;
        let name = match &spec.name {
            Some(n) => {
                if snap.class_in_namespace(rel.namespace, n).is_some() {
                    return Err(errors::relation_already_exists(n));
                }
                if self.con_find(table, n).is_some() {
                    return Err(errors::constraint_already_exists(n, &rel.name));
                }
                n.clone()
            }
            None => {
                let sources: Vec<IndexKeySource> = p
                    .keys
                    .iter()
                    .map(|k| match &k.column {
                        Some(c) => IndexKeySource::Column(c.clone()),
                        None => match &k.expr_func_name {
                            Some(n) => IndexKeySource::FunctionCall(n.clone()),
                            None => IndexKeySource::Expression,
                        },
                    })
                    .chain(p.include.iter().map(|c| IndexKeySource::Column(c.clone())))
                    .collect();
                let col_names = naming::choose_index_column_names(&sources)?;
                naming::choose_exclusion_name(&snap, rel.namespace, &rel.name, &col_names)
            }
        };
        let coid = self.new_oid()?;
        let ispec = IndexSpec {
            table,
            name: Some(name.clone()),
            unique: false,
            nulls_not_distinct: false,
            method: p.method,
            user_am: p.user_am,
            keys: p.keys.to_vec(),
            include: p.include.to_vec(),
            predicate: p.predicate.map(|e| Self::bind_self_deps(e, table)),
            options: spec.index_options.clone(),
            if_not_exists: false,
            concurrently: false,
            only: false,
            tablespace: spec.index_tablespace.clone(),
        };
        let index = self.create_index_internal(&ispec, Some(coid), false, !spec.deferrable)?;
        let mut idx = self
            .data
            .indexes
            .get(&index)
            .cloned()
            .ok_or_else(|| errors::cache_lookup_failed("index", index))?;
        for (key, op) in idx.key_columns().iter().zip(p.operators) {
            check_exclusion_operator(&self.env()?, key.opclass, *op)?;
        }
        idx.exclusion = true;
        let columns = idx.key_columns().iter().map(|k| k.column.unwrap_or(0)).collect();
        self.put(CatalogObject::Index(idx))?;

        let mut con = Constraint {
            oid: coid,
            name,
            namespace: rel.namespace,
            kind: ConstraintKind::Exclusion,
            table,
            domain: 0,
            columns,
            index,
            deferrable: spec.deferrable,
            initially_deferred: spec.initially_deferred,
            validated: true,
            enforced: true,
            is_local: true,
            inh_count: 0,
            exclusion_ops: p.operators.to_vec(),
            detached: false,
            referenced_side: false,
            no_inherit: true,
            period: false,
            fk: None,
            check: None,
            parent: 0,
            triggers: Vec::new(),
        };
        con.triggers = self.trigger_oids(&con)?;
        self.put(CatalogObject::Constraint(con))?;
        self.con_record_index_created(index);
        self.record_created(ObjectAddress::constraint(coid));
        // While CREATE TABLE runs, the partition key is stored (and checked) later.
        if !creating {
            if rel.kind == RelKind::PartitionedTable {
                self.propagate_index(index)?;
            } else {
                self.follow_up(FollowUp::BuildIndex { index, table });
            }
        }
        Ok(vec![coid])
    }

    /// CHECK constraint.
    fn con_add_check(
        &mut self,
        table: Oid,
        spec: &ConstraintSpec,
        expr: &StoredExpr,
        columns: &[String],
        no_inherit: bool,
        creating: bool,
    ) -> Result<Vec<Oid>> {
        let rel = self.con_rel(table)?;
        // PG heap.c StoreRelCheck: a partitioned table holds no rows, so it cannot have a NO INHERIT CHECK.
        if no_inherit && rel.kind == RelKind::PartitionedTable {
            return Err(PgError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                format!("cannot add NO INHERIT constraint to partitioned table \"{}\"", rel.name),
            ));
        }
        let mut attnums: Vec<i16> = Vec::with_capacity(columns.len());
        for name in columns {
            let col = rel.column_by_name(name).ok_or_else(|| errors::column_does_not_exist(name))?;
            if !attnums.contains(&col.attnum) {
                attnums.push(col.attnum);
            }
        }
        let name = match &spec.name {
            Some(n) => {
                if let Some(existing) = self.con_find(table, n) {
                    if !creating && existing.kind == ConstraintKind::Check {
                        let new = NewCheck {
                            sql: &Self::bind_self_deps(expr, table).sql,
                            local: true,
                            enforced: spec.enforced,
                            validated: !spec.not_valid,
                            no_inherit,
                        };
                        self.merge_with_existing_check(&rel, &existing, &new, false)?;
                        return Ok(Vec::new());
                    }
                    return Err(if creating && existing.kind == ConstraintKind::Check {
                        errors::check_constraint_already_exists(n)
                    } else {
                        errors::constraint_already_exists(n, &rel.name)
                    });
                }
                n.clone()
            }
            None => {
                let snap = self.snapshot()?;
                let column_name = match attnums.as_slice() {
                    [attnum] if !spec.check_system_vars => rel.column(*attnum).map(|col| col.name.as_str()),
                    _ => None,
                };
                naming::choose_constraint_name(
                    &snap,
                    rel.namespace,
                    &rel.name,
                    column_name,
                    "check",
                    &[],
                )?
            }
        };
        let validated = spec.enforced && (creating || !spec.not_valid);
        let oid = self.new_oid()?;
        let con = Constraint {
            oid,
            name,
            namespace: rel.namespace,
            kind: ConstraintKind::Check,
            table,
            domain: 0,
            columns: attnums,
            index: 0,
            deferrable: false,
            initially_deferred: false,
            validated,
            enforced: spec.enforced,
            is_local: true,
            inh_count: 0,
            exclusion_ops: Vec::new(),
            detached: false,
            referenced_side: false,
            no_inherit,
            period: false,
            fk: None,
            check: Some(crate::pending::name_row_type(
                Self::bind_self_deps(expr, table),
                self.data.relations.get(&table).map_or(0, |r| r.rowtype),
            )),
            parent: 0,
            triggers: Vec::new(),
        };
        self.put(CatalogObject::Constraint(con))?;
        self.record_created(ObjectAddress::constraint(oid));
        if !creating && validated {
            self.follow_up(FollowUp::ValidateCheck { table, constraint: oid });
        }
        Ok(vec![oid])
    }

    /// A CHECK constraint `new` meets the constraint `old` of the same name (PG `MergeWithExistingConstraint`):
    /// they become one, or `new` is refused.
    pub(crate) fn merge_with_existing_check(
        &mut self,
        rel: &Relation,
        old: &Constraint,
        new: &NewCheck,
        allow_merge: bool,
    ) -> Result<()> {
        let is_partition = rel.partition_of.is_some();
        // A constraint that is only inherited takes a local definition as well.
        let allowed = allow_merge || (new.local && !old.is_local && !is_partition);
        let same = old.kind == ConstraintKind::Check && old.check.as_ref().is_some_and(|e| e.sql == new.sql);
        if !same || !allowed {
            return Err(errors::constraint_already_exists(&old.name, &rel.name));
        }
        let conflict = |with: &str| {
            Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                format!("constraint \"{}\" conflicts with {with} constraint on relation \"{}\"", old.name, rel.name),
            ))
        };
        if old.no_inherit {
            return conflict("non-inherited");
        }
        if old.inh_count > 0 && new.no_inherit {
            return conflict("inherited");
        }
        if new.validated && old.enforced && !old.validated {
            return conflict("NOT VALID");
        }
        if (!new.local && new.enforced && !old.enforced) || (new.local && !new.enforced && old.enforced) {
            return conflict("NOT ENFORCED");
        }
        self.notice(PgError::notice(format!("merging constraint \"{}\" with inherited definition", old.name)));
        let (local, enforced, no_inherit) = (new.local, new.enforced, new.no_inherit);
        self.update_constraint(old.oid, |c| {
            if is_partition {
                c.inh_count = 1;
                c.is_local = false;
            } else if local {
                c.is_local = true;
            } else {
                c.inh_count += 1;
            }
            c.no_inherit |= no_inherit;
            if enforced && !c.enforced {
                c.enforced = true;
                c.validated = true;
            }
            Ok(())
        })
    }
}
