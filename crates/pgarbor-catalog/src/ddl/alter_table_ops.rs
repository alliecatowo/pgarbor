//! ADD / DROP / RENAME COLUMN and index key collation methods split from `alter_table.rs`.

use super::*;

impl<'a> CatalogTxn<'a> {
    fn record_sequence_created(&mut self, seq: Oid) {
        let a = ObjectAddress::relation(seq);
        if !self.outcome.created.contains(&a) {
            self.record_created(a);
        }
    }

    /// `nextval('seq'::regclass)` default for a serial column.
    fn nextval_default(&mut self, seq: Oid) -> Result<StoredExpr> {
        let env = self.env()?;
        let qn = env.qualified_class_name(seq)?;
        let sql = format!("nextval('{}'::regclass)", qn.replace('\'', "''"));
        Ok(StoredExpr::new(sql).with_deps(vec![ObjectAddress::relation(seq)]))
    }

    /// ALTER TABLE ADD COLUMN (module docs). Returns the new attnum, or `None` when skipped by
    /// `IF NOT EXISTS`.
    // CONTRACT
    pub fn add_column(&mut self, table: Oid, column: &ColumnSpec, if_not_exists: bool) -> Result<Option<i16>> {
        let rel = self.alterable_relation(table, "ADD COLUMN")?;
        let composite = rel.kind == RelKind::CompositeType;

        // Name collisions (PG check_for_column_name_collision).
        if rel.columns.iter().any(|c| c.name == column.name) {
            if if_not_exists {
                self.notice(errors::column_already_exists_skipping(&column.name, &rel.name));
                return Ok(None);
            }
            return Err(errors::column_already_exists(&column.name, &rel.name));
        }
        if rel.kind.has_system_columns() && is_system_column_name(&column.name) {
            return Err(errors::column_conflicts_with_system_column(&column.name));
        }
        if rel.columns.len() + 1 > MAX_COLUMNS {
            return Err(errors::too_many_columns());
        }
        validate_column_specs(&self.env()?, &rel.name, std::slice::from_ref(column))?;
        self.require_type_usage(column.type_id.oid)?;

        // Identity columns need an integer type (checked before any write).
        if !composite
            && let Some(idn) = &column.identity {
                let t = idn.options.type_oid.unwrap_or(column.type_id.oid);
                if seq_type_bounds(column.type_id.oid).is_none() || seq_type_bounds(t).is_none() {
                    return Err(errors::identity_bad_type());
                }
            }

        let env = self.env()?;
        let info = env
            .type_info(column.type_id.oid)
            .ok_or_else(|| errors::cache_lookup_failed("type", column.type_id.oid))?;
        self.check_not_member_of_itself(&rel, column.type_id.oid)?;
        let attnum = rel.next_attnum();
        let collation = column.collation.unwrap_or(info.collation);
        let mut col = Column::new(attnum, column.name.clone(), column.type_id, collation);
        col.ndims = column.ndims;
        col.storage = column.storage;
        col.compression = column.compression;

        let mut rewrite = false;
        let mut want_not_null: Option<Option<String>> = None;
        let mut plain_default = false;
        if !composite {
            want_not_null = column.not_null.clone();
            if let Some(g) = &column.generated {
                let oid = self.new_oid()?;
                col.generated = Some(g.kind);
                col.default = Some(ColumnDefault { oid, expr: Self::bind_self_deps(&g.expr, table) });
                rewrite = g.kind == GeneratedKind::Stored;
            } else if column.serial.is_some() {
                // The nextval default is installed after the sequence exists.
                want_not_null = Some(None);
                rewrite = true;
            } else if column.identity.is_some() {
                want_not_null = Some(None);
                rewrite = true;
            } else if let Some(d) = column.default.as_ref().filter(|d| !d.null_const) {
                let oid = self.new_oid()?;
                col.default = Some(ColumnDefault { oid, expr: Self::bind_self_deps(d, table) });
                if column.default_is_volatile {
                    rewrite = true;
                } else if rel.kind.has_storage() {
                    // Only stored rows can lack the column.
                    col.missing_value = column.fast_default.clone();
                }
                plain_default = true;
            } else if column.default_is_volatile {
                // The default of the type, or NULL for its constraints to check.
                rewrite = true;
                plain_default = true;
            } else if column.fast_default.is_some() && rel.kind.has_storage() {
                // The domain's DEFAULT is the missing value of existing rows.
                col.missing_value = column.fast_default.clone();
                plain_default = true;
            }
        }

        // PG `ATExecAddColumn`: a domain with constraints has every row's value checked, so the rows
        // are rewritten and none reads a missing value.
        if !composite && column.generated.is_none() && self.snapshot()?.is_constrained_domain(column.type_id.oid) {
            rewrite = true;
            col.missing_value = None;
        }

        self.update_relation(table, move |r| {
            if r.columns.len() as i16 + 1 != attnum {
                return Err(PgError::internal("concurrent column addition"));
            }
            r.columns.push(col);
            Ok(())
        })?;
        self.reshape_row_bounds(table, crate::partition::RowChange::Added)?;
        let idx = (attnum - 1) as usize;
        if !column.fdw_options.is_empty() {
            self.set_added_column_options(table, attnum, &column.fdw_options)?;
        }

        if !composite {
            // serial: sequence + nextval default.
            if let Some(kind) = column.serial {
                let snap = self.snapshot()?;
                let seq_name =
                    naming::choose_relation_name(&snap, rel.namespace, &rel.name, Some(&column.name), "seq", &[])?;
                let seq = self.create_column_sequence(&crate::ddl::sequence::ColumnSequenceSpec {
                    namespace: rel.namespace,
                    name: &seq_name,
                    owner: rel.owner,
                    persistence: rel.persistence,
                    type_oid: kind.type_oid(),
                    options: &SequenceOptions::default(),
                    owned_by: (table, attnum),
                    identity: false,
                })?;
                self.record_sequence_created(seq);
                let expr = self.nextval_default(seq)?;
                let oid = self.new_oid()?;
                self.update_relation(table, move |r| {
                    let c = r.columns.get_mut(idx).ok_or_else(|| PgError::internal("new column vanished"))?;
                    c.default = Some(ColumnDefault { oid, expr });
                    Ok(())
                })?;
            }
            // identity: sequence + link.
            if let Some(idn) = &column.identity {
                let snap = self.snapshot()?;
                let seq_name = naming::choose_identity_sequence_name(
                    &snap,
                    rel.namespace,
                    &rel.name,
                    Some(&column.name),
                    idn.sequence_name.as_deref(),
                    &[],
                )?;
                let seq_type = idn.options.type_oid.unwrap_or(column.type_id.oid);
                let seq = self.create_column_sequence(&crate::ddl::sequence::ColumnSequenceSpec {
                    namespace: rel.namespace,
                    name: &seq_name,
                    owner: rel.owner,
                    persistence: rel.persistence,
                    type_oid: seq_type,
                    options: &idn.options,
                    owned_by: (table, attnum),
                    identity: true,
                })?;
                self.record_sequence_created(seq);
                let kind = idn.kind;
                self.update_relation(table, move |r| {
                    let c = r.columns.get_mut(idx).ok_or_else(|| PgError::internal("new column vanished"))?;
                    c.identity = Some(Identity { kind, sequence: seq });
                    Ok(())
                })?;
            }
            // NOT NULL constraint (t_a_not_null).
            if let Some(name) = &want_not_null {
                let no_inherit = column.not_null_no_inherit;
                if no_inherit && rel.kind == RelKind::PartitionedTable {
                    return Err(errors::partitioned_not_null_no_inherit());
                }
                let (oid, _) = self.ensure_not_null(table, attnum, name.as_deref(), false)?;
                if no_inherit {
                    self.update_constraint(oid, |c| {
                        c.no_inherit = true;
                        Ok(())
                    })?;
                }
            }
        }

        // Data consequences for existing rows.
        if rewrite {
            self.follow_up(FollowUp::RewriteTable { table });
        } else if want_not_null.is_some()
            && column.generated.is_none()
            && !column.default_is_volatile
            && (!plain_default || column.fast_default.is_none())
        {
            self.follow_up(FollowUp::ValidateNotNull { table, attnum });
        }
        // ADD ATTRIBUTE on a composite leaves stored values alone (oracle: succeeds with rows present).
        // PG `ATRewriteTables` passes over a relation without storage, so a partitioned table is not checked here.
        if !composite
            && rel.kind.has_storage()
            && (rewrite || column.fast_default.is_some() || column.generated.is_some() || plain_default)
        {
            self.refuse_row_type_use(&rel)?;
        }
        self.queue_composite_conform(&rel)?;
        Ok(Some(attnum))
    }

    /// ALTER TABLE DROP COLUMN (module docs). `Ok(false)` when skipped by `missing_ok`.
    // CONTRACT
    pub fn drop_column(&mut self, table: Oid, column: &str, behavior: DropBehavior, missing_ok: bool) -> Result<bool> {
        let rel = self.alterable_relation(table, "DROP COLUMN")?;
        let attnum = match rel.column_by_name(column) {
            Some(c) => c.attnum,
            None => {
                if rel.kind.has_system_columns() && is_system_column_name(column) {
                    return Err(errors::cannot_drop_system_column(column));
                }
                if missing_ok {
                    self.notice(errors::column_of_relation_does_not_exist_skipping(column, &rel.name));
                    return Ok(false);
                }
                return Err(errors::column_of_relation_does_not_exist(column, &rel.name));
            }
        };
        if in_partition_key(&rel, attnum) {
            return Err(errors::column_in_partition_key("drop", column, &rel.name));
        }
        self.drop_objects(&[ObjectAddress::column(table, attnum)], behavior)?;
        self.queue_composite_conform(&rel)?;
        Ok(true)
    }

    /// ALTER TABLE/VIEW/TYPE RENAME COLUMN (module docs).
    // CONTRACT
    pub fn rename_column(&mut self, rel: Oid, old: &str, new: &str, rewriter: &dyn ExprRewriter) -> Result<()> {
        let snap = self.snapshot()?;
        let class = snap.class(rel).ok_or_else(|| errors::cache_lookup_failed("relation", rel))?;
        if matches!(class, ClassRef::Index(_)) {
            return self.rename_index_column(rel, old, new);
        }
        let (relname, kind) = match snap.class_identity(rel) {
            Some((_, n, k)) => (n.to_string(), k),
            None => return Err(errors::cache_lookup_failed("relation", rel)),
        };
        // PG renameatt_check: relkind first, then ownership, then system catalogs.
        let allowed = matches!(
            kind,
            RelKind::Table
                | RelKind::View
                | RelKind::MatView
                | RelKind::CompositeType
                | RelKind::ForeignTable
                | RelKind::PartitionedTable
        );
        if !allowed {
            return Err(errors::operation_not_supported_for(
                &format!("cannot rename columns of relation \"{relname}\""),
                kind_plural(kind),
            ));
        }
        self.require_owner(&ObjectAddress::relation(rel))?;
        if !self.data.relations.contains_key(&rel) {
            return Err(errors::system_catalog_permission(&relname));
        }
        let relation = snap.relation(rel).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", rel))?;

        let attnum = match relation.column_by_name(old) {
            Some(c) => c.attnum,
            None => {
                if relation.kind.has_system_columns() && is_system_column_name(old) {
                    return Err(errors::cannot_rename_system_column(old));
                }
                return Err(errors::column_does_not_exist(old));
            }
        };
        if relation.columns.iter().any(|c| c.name == new) {
            return Err(errors::column_already_exists(new, &relation.name));
        }
        if relation.kind.has_system_columns() && is_system_column_name(new) {
            return Err(errors::column_conflicts_with_system_column(new));
        }


        let before = self.env()?;
        let idx = (attnum - 1) as usize;
        let new_name = new.to_string();
        self.update_relation(rel, move |r| {
            let c = r.columns.get_mut(idx).ok_or_else(|| PgError::internal("column vanished"))?;
            c.name = new_name;
            Ok(())
        })?;

        // Re-deparse every stored expression that mentions the column.
        let env = self.env()?;
        let addr = ObjectAddress::column(rel, attnum);
        let change = NameChange::Column { table: rel, attnum, old: old.to_string(), new: new.to_string() };
        let mut puts: Vec<CatalogObject> = Vec::new();

        // The table's own expressions are re-deparsed whether or not they recorded the column as a
        // dependency; the rewriter leaves text without the old name alone.
        for r in self.data.relations.values() {
            let own = r.oid == rel;
            let mut def_edits: Vec<(usize, StoredExpr)> = Vec::new();
            for (i, c) in r.columns.iter().enumerate() {
                if let Some(d) = &c.default
                    && let Some(n) = rewrite_if(&d.expr, own, &addr, &change, rewriter, &env)? {
                        def_edits.push((i, n));
                    }
            }
            let mut pk_edits: Vec<(usize, StoredExpr)> = Vec::new();
            if let Some(pk) = &r.partition_key {
                for (i, e) in pk.exprs.iter().enumerate() {
                    if let Some(n) = rewrite_if(e, own, &addr, &change, rewriter, &env)? {
                        pk_edits.push((i, n));
                    }
                }
            }
            if def_edits.is_empty() && pk_edits.is_empty() {
                continue;
            }
            let mut nr = r.clone();
            for (i, n) in def_edits {
                if let Some(d) = nr.columns[i].default.as_mut() {
                    d.expr = n;
                }
            }
            if let Some(pk) = nr.partition_key.as_mut() {
                for (i, n) in pk_edits {
                    pk.exprs[i] = n;
                }
            }
            puts.push(CatalogObject::Relation(nr));
        }

        for c in self.data.constraints.values() {
            if let Some(chk) = &c.check
                && let Some(n) = rewrite_if(chk, c.table == rel, &addr, &change, rewriter, &env)? {
                    let mut nc = c.clone();
                    nc.check = Some(n);
                    puts.push(CatalogObject::Constraint(nc));
                }
        }

        for ix in self.data.indexes.values() {
            let mut key_edits: Vec<(usize, StoredExpr)> = Vec::new();
            for (i, k) in ix.keys.iter().enumerate() {
                if let Some(e) = &k.expr
                    && let Some(n) = rewrite_if(e, ix.table == rel, &addr, &change, rewriter, &env)? {
                        key_edits.push((i, n));
                    }
            }
            let pred_edit = match &ix.predicate {
                Some(p) => rewrite_if(p, ix.table == rel, &addr, &change, rewriter, &env)?,
                None => None,
            };
            if key_edits.is_empty() && pred_edit.is_none() {
                continue;
            }
            // IndexKey::name is deliberately left alone (PG keeps the index attribute name).
            let mut ni = ix.clone();
            for (i, n) in key_edits {
                ni.keys[i].expr = Some(n);
            }
            if let Some(n) = pred_edit {
                ni.predicate = Some(n);
            }
            puts.push(CatalogObject::Index(ni));
        }

        for statistic in self.data.statistics_objects() {
            let mut updated = statistic.clone();
            let mut changed = false;
            for expr in &mut updated.exprs {
                if let Some(new) = rewrite_if(expr, false, &addr, &change, rewriter, &env)? {
                    *expr = new;
                    changed = true;
                }
            }
            if changed {
                puts.push(CatalogObject::Ext(ExtObject::Statistic(updated)));
            }
        }

        for o in puts {
            self.put(o)?;
        }
        // A query over a view depends on the view as a whole.
        let depends = |owner, on: &[ObjectAddress]| {
            owner == rel || on.contains(&addr) || on.contains(&ObjectAddress::relation(rel))
        };
        self.rewrite_dependent_queries(&before, &depends, rewriter)?;
        self.rewrite_trigger_conditions(&|e| e.depends_on.contains(&addr), &change, rewriter, &env)
    }

    /// RENAME COLUMN on an index: renames the index attribute.
    fn rename_index_column(&mut self, index: Oid, old: &str, new: &str) -> Result<()> {
        self.require_owner(&ObjectAddress::relation(index))?;
        let ix = self
            .data
            .indexes
            .get(&index)
            .cloned()
            .ok_or_else(|| errors::cache_lookup_failed("index", index))?;
        let pos = match ix.keys.iter().position(|k| k.name == old) {
            Some(p) => p,
            None => return Err(errors::column_does_not_exist(old)),
        };
        if ix.keys.iter().any(|k| k.name == new) {
            return Err(errors::column_already_exists(new, &ix.name));
        }
        let new_name = new.to_string();
        self.update_index(index, move |i| {
            i.keys[pos].name = new_name;
            Ok(())
        })
    }

    /// Give expression key `pos` of `index` the collations its expression derives since a column it
    /// reads was altered. The statement that altered the column rebuilds the index.
    pub fn set_index_key_collation(&mut self, index: Oid, pos: usize, collation: Oid, expr_collation: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let env = self.env()?;
        let ix = snap.index(index).ok_or_else(|| errors::cache_lookup_failed("index", index))?;
        let key = ix.keys.get(pos).ok_or_else(|| errors::cache_lookup_failed("index key", index))?;
        let entry = crate::ddl::index::entry_collation(&env, collation, key.opclass);
        if ix.method == IndexMethod::Btree && pos < ix.n_key_columns as usize {
            index_am::require_key_order(&env, entry, key.type_id)?;
            crate::ddl::index::require_deterministic_pattern(&env, collation, key.opclass)?;
        }
        self.update_index(index, move |ix| {
            if let Some(k) = ix.keys.get_mut(pos) {
                k.collation = collation;
                k.expr_collation = expr_collation;
                k.entry_collation = entry;
            }
            Ok(())
        })
    }
}
