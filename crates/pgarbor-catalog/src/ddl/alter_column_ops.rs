//! Column-level `CatalogTxn` methods split from `alter_column.rs`.

use super::*;

impl<'a> CatalogTxn<'a> {
    /// SET DEFAULT `expr` / DROP DEFAULT (`None`). See module docs.
    // CONTRACT
    pub fn set_column_default(&mut self, table: Oid, column: &str, expr: Option<StoredExpr>) -> Result<()> {
        let rel = self.alter_target(
            table,
            &[RelKind::Table, RelKind::PartitionedTable, RelKind::View, RelKind::ForeignTable],
            "ALTER COLUMN ... SET DEFAULT",
        )?;
        let idx = find_column(&rel, column)?;
        let col = &rel.columns[idx];
        if col.identity.is_some() {
            return Err(identity_column_error(column, &rel.name, expr.is_none()));
        }
        if let Some(gk) = col.generated {
            let hint = if expr.is_some() {
                Some("Use ALTER TABLE ... ALTER COLUMN ... SET EXPRESSION instead.")
            } else if gk == GeneratedKind::Stored {
                Some("Use ALTER TABLE ... ALTER COLUMN ... DROP EXPRESSION instead.")
            } else {
                None
            };
            return Err(generated_column_error(column, &rel.name, hint));
        }
        match expr.filter(|e| !e.null_const) {
            None => {
                let Some(oid) = col.default.as_ref().map(|d| d.oid) else { return Ok(()) };
                self.update_relation(table, |r| {
                    r.columns[idx].default = None;
                    Ok(())
                })?;
                self.record_dropped(ObjectAddress::new(ObjClass::AttrDefault, oid));
                Ok(())
            }
            Some(e) => {
                let oid = match &col.default {
                    Some(d) => d.oid,
                    None => self.new_oid()?,
                };
                let bound = Self::bind_self_deps(&e, table);
                self.update_relation(table, |r| {
                    r.columns[idx].default = Some(ColumnDefault { oid, expr: bound });
                    Ok(())
                })
            }
        }
    }

    /// SET NOT NULL.
    // CONTRACT
    pub fn set_not_null(&mut self, table: Oid, column: &str) -> Result<()> {
        let rel = self.alter_target(
            table,
            &[RelKind::Table, RelKind::PartitionedTable, RelKind::ForeignTable],
            "ALTER COLUMN ... SET NOT NULL",
        )?;
        let idx = find_column(&rel, column)?;
        self.ensure_not_null(table, (idx + 1) as i16, None, true)?;
        Ok(())
    }

    /// DROP NOT NULL.
    // CONTRACT
    pub fn drop_not_null(&mut self, table: Oid, column: &str) -> Result<()> {
        let rel = self.alter_target(
            table,
            &[RelKind::Table, RelKind::PartitionedTable, RelKind::ForeignTable],
            "ALTER COLUMN ... DROP NOT NULL",
        )?;
        let idx = find_column(&rel, column)?;
        let col = &rel.columns[idx];
        if !col.not_null {
            return Ok(());
        }
        if col.identity.is_some() {
            return Err(identity_column_error(column, &rel.name, false));
        }
        let attnum = (idx + 1) as i16;
        let snap = self.snapshot()?;
        if rel.partition_of.is_some() {
            let parent = rel.inherits.first().and_then(|p| snap.relation(*p));
            if parent.and_then(|p| p.column_by_name(column)).is_some_and(|c| c.not_null) {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    format!("column \"{column}\" is marked NOT NULL in parent table"),
                ));
            }
        }
        let constraint = snap
            .constraints_of(table)
            .iter()
            .find(|c| c.kind == ConstraintKind::NotNull && c.columns.contains(&attnum))
            .map(|c| (c.name.clone(), c.inh_count));
        if let Some((name, inherited)) = constraint {
            if inherited > 0 {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    format!("cannot drop inherited constraint \"{name}\" of relation \"{}\"", rel.name),
                ));
            }
            self.drop_constraint(table, &name, DropBehavior::Restrict, false)?;
        }
        // The NOT NULL constraint row (if any) is gone; make sure the mirror flag is cleared.
        let still = self.snapshot()?.relation(table).and_then(|r| r.column(attnum)).is_some_and(|c| c.not_null);
        if still {
            self.update_relation(table, |r| {
                r.columns[idx].not_null = false;
                Ok(())
            })?;
        }
        Ok(())
    }

    /// ADD GENERATED ... AS IDENTITY.
    // CONTRACT
    pub fn add_identity(&mut self, table: Oid, column: &str, identity: &IdentitySpec) -> Result<()> {
        let rel = self.alter_target(
            table,
            &[RelKind::Table, RelKind::PartitionedTable, RelKind::View, RelKind::ForeignTable],
            "ALTER COLUMN ... ADD IDENTITY",
        )?;
        // PG resolves the column and checks its type at parse-analysis time, before the
        // execution-time checks. System columns have types (tid, xid, ...) that are never integers.
        if rel.kind.has_system_columns() && is_system_column_name(column) {
            return Err(errors::identity_bad_type());
        }
        let idx = rel
            .columns
            .iter()
            .position(|c| !c.dropped && c.name == column)
            .ok_or_else(|| errors::column_of_relation_does_not_exist(column, &rel.name))?;
        let col = &rel.columns[idx];
        if !matches!(col.type_id.oid, 21 | 23 | 20) {
            return Err(errors::identity_bad_type());
        }
        refuse_partition(&rel, "cannot add identity to a column of a partition")?;
        let attnum = (idx + 1) as i16;
        if !col.not_null {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!(
                    "column \"{}\" of relation \"{}\" must be declared NOT NULL before identity can be added",
                    column, rel.name
                ),
            ));
        }
        let snap = self.snapshot()?;
        if let Some(c) = snap
            .constraints_of(table)
            .iter()
            .find(|c| c.kind == ConstraintKind::NotNull && c.columns.contains(&attnum) && !c.validated)
        {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("incompatible NOT VALID constraint \"{}\" on relation \"{}\"", c.name, rel.name),
            )
            .with_hint("You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT."));
        }
        if col.identity.is_some() {
            return Err(errors::column_already_identity(column, &rel.name));
        }
        if col.default.is_some() || col.generated.is_some() {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("column \"{}\" of relation \"{}\" already has a default value", column, rel.name),
            ));
        }

        let seq_name = naming::choose_identity_sequence_name(
            &snap,
            rel.namespace,
            &rel.name,
            Some(column),
            identity.sequence_name.as_deref(),
            &[],
        )?;
        let mut options = identity.options.clone();
        options.type_oid = None;
        let seq = self.create_column_sequence(&crate::ddl::sequence::ColumnSequenceSpec {
            namespace: rel.namespace,
            name: &seq_name,
            owner: rel.owner,
            persistence: rel.persistence,
            type_oid: col.type_id.oid,
            options: &options,
            owned_by: (table, attnum),
            identity: true,
        })?;
        let kind = identity.kind;
        self.update_relation(table, |r| {
            r.columns[idx].identity = Some(Identity { kind, sequence: seq });
            Ok(())
        })
    }

    /// SET GENERATED ALWAYS|BY DEFAULT and/or SET sequence option / RESTART.
    // CONTRACT
    pub fn set_identity(
        &mut self,
        table: Oid,
        column: &str,
        kind: Option<IdentityKind>,
        options: &SequenceOptions,
    ) -> Result<()> {
        let rel = self.alter_target(
            table,
            &[RelKind::Table, RelKind::PartitionedTable, RelKind::View, RelKind::ForeignTable],
            "ALTER COLUMN ... SET",
        )?;
        let idx = find_column(&rel, column)?;
        refuse_partition(&rel, "cannot change identity column of a partition")?;
        let ident = match rel.columns[idx].identity {
            Some(i) => i,
            None => return Err(errors::column_not_identity(column, &rel.name)),
        };
        if *options != SequenceOptions::default() {
            self.alter_sequence(ident.sequence, options, None)?;
        }
        if let Some(k) = kind
            && k != ident.kind {
                self.update_relation(table, |r| {
                    if let Some(i) = r.columns[idx].identity.as_mut() {
                        i.kind = k;
                    }
                    Ok(())
                })?;
            }
        Ok(())
    }

    /// DROP IDENTITY [IF EXISTS].
    // CONTRACT
    pub fn drop_identity(&mut self, table: Oid, column: &str, missing_ok: bool) -> Result<()> {
        let rel = self.alter_target(
            table,
            &[RelKind::Table, RelKind::PartitionedTable, RelKind::View, RelKind::ForeignTable],
            "ALTER COLUMN ... DROP IDENTITY",
        )?;
        refuse_partition(&rel, "cannot drop identity from a column of a partition")?;
        let idx = find_column(&rel, column)?;
        let ident = match rel.columns[idx].identity {
            Some(i) => i,
            None => {
                if missing_ok {
                    self.notice(errors::column_not_identity_skipping(column, &rel.name));
                    return Ok(());
                }
                return Err(errors::column_not_identity(column, &rel.name));
            }
        };
        self.update_relation(table, |r| {
            r.columns[idx].identity = None;
            Ok(())
        })?;
        // Detach the sequence from the column first (PG removes the INTERNAL dependency), then drop
        // it with RESTRICT: anything else that still uses it blocks the drop.
        let seq = ident.sequence;
        if self.data.sequences.contains_key(&seq) {
            self.update_sequence(seq, |s| {
                s.identity = false;
                s.owned_by = None;
                Ok(())
            })?;
            self.drop_internally(&[ObjectAddress::relation(seq)], DropBehavior::Restrict)?;
        }
        Ok(())
    }

    /// SET EXPRESSION AS (expr) on a generated column.
    // CONTRACT
    pub fn set_generation_expression(&mut self, table: Oid, column: &str, expr: StoredExpr) -> Result<()> {
        let rel = self.alter_target(
            table,
            &[RelKind::Table, RelKind::PartitionedTable, RelKind::ForeignTable],
            "ALTER COLUMN ... SET EXPRESSION",
        )?;
        let idx = find_column(&rel, column)?;
        let col = &rel.columns[idx];
        let gk = match col.generated {
            Some(g) => g,
            None => return Err(not_generated_error(column, &rel.name)),
        };
        let attnum = (idx + 1) as i16;
        if gk == GeneratedKind::Virtual {
            let snap = self.snapshot()?;
            if snap.constraints_of(table).iter().any(|c| c.kind == ConstraintKind::Check) {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "ALTER TABLE / SET EXPRESSION is not supported for virtual generated columns in tables with check constraints",
                )
                .with_detail(format!(
                    "Column \"{}\" of relation \"{}\" is a virtual generated column.",
                    column, rel.name
                )));
            }
            if snap.publication_rels().iter().any(|m| m.relid == table) {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "ALTER TABLE / SET EXPRESSION is not supported for virtual generated columns in tables that are part of a publication",
                )
                .with_detail(format!(
                    "Column \"{}\" of relation \"{}\" is a virtual generated column.",
                    column, rel.name
                )));
            }
        }
        if gk == GeneratedKind::Stored && rel.kind.has_storage() {
            self.refuse_row_type_use(&rel)?;
        }
        let oid = match &col.default {
            Some(d) => d.oid,
            None => self.new_oid()?,
        };
        let bound = Self::bind_self_deps(&expr, table);
        let stored = gk == GeneratedKind::Stored;
        self.update_relation(table, |r| {
            r.columns[idx].default = Some(ColumnDefault { oid, expr: bound });
            if stored {
                // The rewrite recomputes every row, so fast-default values are pointless.
                for c in r.columns.iter_mut() {
                    c.missing_value = None;
                }
            }
            Ok(())
        })?;
        if stored {
            self.follow_up(FollowUp::RewriteTable { table });
        } else if col.not_null {
            self.follow_up(FollowUp::ValidateNotNull { table, attnum });
        }
        Ok(())
    }

    /// DROP EXPRESSION [IF EXISTS].
    // CONTRACT
    pub fn drop_expression(&mut self, table: Oid, column: &str, missing_ok: bool) -> Result<()> {
        let rel = self.alter_target(
            table,
            &[RelKind::Table, RelKind::PartitionedTable, RelKind::ForeignTable],
            "ALTER COLUMN ... DROP EXPRESSION",
        )?;
        let idx = find_column(&rel, column)?;
        let col = &rel.columns[idx];
        match col.generated {
            Some(GeneratedKind::Virtual) => Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                "ALTER TABLE / DROP EXPRESSION is not supported for virtual generated columns",
            )
            .with_detail(format!(
                "Column \"{}\" of relation \"{}\" is a virtual generated column.",
                column, rel.name
            ))),
            None => {
                if missing_ok {
                    self.notice(errors::column_not_generated_skipping(column, &rel.name));
                    Ok(())
                } else {
                    Err(not_generated_error(column, &rel.name))
                }
            }
            Some(GeneratedKind::Stored) => self.update_relation(table, |r| {
                r.columns[idx].generated = None;
                r.columns[idx].default = None;
                Ok(())
            }),
        }
    }

    /// SET STATISTICS / STORAGE / COMPRESSION / (options).
    // CONTRACT
    pub fn set_column_attribute(&mut self, table: Oid, column: &str, attr: &ColumnAttribute) -> Result<()> {
        let (allowed, action): (&[RelKind], &str) = match attr {
            ColumnAttribute::Statistics(_) => (
                &[RelKind::Table, RelKind::PartitionedTable, RelKind::MatView, RelKind::ForeignTable],
                "ALTER COLUMN ... SET STATISTICS",
            ),
            ColumnAttribute::Storage(_) => (
                &[RelKind::Table, RelKind::PartitionedTable, RelKind::MatView, RelKind::ForeignTable],
                "ALTER COLUMN ... SET STORAGE",
            ),
            ColumnAttribute::Compression(_) => (
                &[RelKind::Table, RelKind::PartitionedTable, RelKind::MatView],
                "ALTER COLUMN ... SET COMPRESSION",
            ),
            ColumnAttribute::Options(_) => (
                &[RelKind::Table, RelKind::PartitionedTable, RelKind::MatView, RelKind::ForeignTable],
                "ALTER COLUMN ... SET",
            ),
            ColumnAttribute::ResetOptions(_) => (
                &[RelKind::Table, RelKind::PartitionedTable, RelKind::MatView, RelKind::ForeignTable],
                "ALTER COLUMN ... RESET",
            ),
        };
        let rel = self.alter_target(table, allowed, action)?;

        match attr {
            ColumnAttribute::Statistics(n) => {
                let (stored, clamped) = crate::ddl::statistics::check_statistics_target(*n)?;
                if let Some(w) = clamped {
                    self.notice(w);
                }
                let idx = find_column(&rel, column)?;
                if rel.columns[idx].generated == Some(GeneratedKind::Virtual) {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("cannot alter statistics on virtual generated column \"{column}\""),
                    ));
                }
                self.update_relation(table, |r| {
                    r.columns[idx].stat_target = stored;
                    Ok(())
                })
            }
            ColumnAttribute::Storage(b) => {
                if !matches!(*b, b'p' | b'e' | b'm' | b'x') {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid storage type \"{}\"", *b as char),
                    ));
                }
                let idx = find_column(&rel, column)?;
                let env = self.env()?;
                let type_oid = rel.columns[idx].type_id.oid;
                let info = registry::type_info(&env, type_oid)?;
                if *b != b'p' && info.storage == b'p' {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("column data type {} can only have storage PLAIN", names::display_name(&env, type_oid)),
                    ));
                }
                let new_storage = if *b == info.storage { None } else { Some(*b) };
                self.update_relation(table, |r| {
                    r.columns[idx].storage = new_storage;
                    Ok(())
                })?;
                self.ensure_toast(table)
            }
            ColumnAttribute::Compression(c) => {
                let idx = find_column(&rel, column)?;
                let new_comp = if *c == 0 {
                    None
                } else {
                    let env = self.env()?;
                    let type_oid = rel.columns[idx].type_id.oid;
                    let info = registry::type_info(&env, type_oid)?;
                    if info.storage == b'p' {
                        return Err(PgError::new(
                            SqlState::FEATURE_NOT_SUPPORTED,
                            format!(
                                "column data type {} does not support compression",
                                names::display_name(&env, type_oid)
                            ),
                        ));
                    }
                    if !matches!(*c, b'p' | b'l') {
                        return Err(PgError::new(
                            SqlState::INVALID_PARAMETER_VALUE,
                            format!("invalid compression method \"{}\"", *c as char),
                        ));
                    }
                    Some(*c)
                };
                self.update_relation(table, |r| {
                    r.columns[idx].compression = new_comp;
                    Ok(())
                })
            }
            ColumnAttribute::Options(set) => {
                let idx = find_column(&rel, column)?;
                // The version is not the user's to set: PG drops it from the list and applies the others.
                let reserved = |option: &&String| split_option(option).0 == ATTRIBUTE_VERSION_OPTION;
                let set: Vec<String> = set.iter().filter(|option| !reserved(option)).cloned().collect();
                let merged = merge_options(ATTRIBUTE_OPTIONS, &rel.columns[idx].options, &set, &[])?;
                self.update_relation(table, |r| {
                    r.columns[idx].options = merged;
                    Ok(())
                })
            }
            ColumnAttribute::ResetOptions(reset) => {
                let idx = find_column(&rel, column)?;
                let reserved = |option: &&String| split_option(option).0 == ATTRIBUTE_VERSION_OPTION;
                let reset: Vec<String> = reset.iter().filter(|option| !reserved(option)).cloned().collect();
                let merged = merge_options(ATTRIBUTE_OPTIONS, &rel.columns[idx].options, &[], &reset)?;
                self.update_relation(table, |r| {
                    r.columns[idx].options = merged;
                    Ok(())
                })
            }
        }
    }
}
