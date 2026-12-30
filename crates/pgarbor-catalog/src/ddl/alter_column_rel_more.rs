//! Relation options, persistence, access method, replica identity, and RLS `CatalogTxn` methods split from `alter_column.rs`.

use super::*;

impl<'a> CatalogTxn<'a> {
    /// SET (opts) / RESET (names) on a relation.
    // CONTRACT
    pub fn set_relation_options(&mut self, rel: Oid, set: &[String], reset: &[String]) -> Result<()> {
        let snap = self.snapshot()?;
        let kind = match snap.class_identity(rel) {
            Some((_, _, k)) => k,
            None => return Err(errors::cache_lookup_failed("relation", rel)),
        };
        refuse_reset_values(reset)?;
        match kind {
            RelKind::View => return self.set_view_options(rel, set, reset),
            RelKind::Index | RelKind::PartitionedIndex => return self.alter_index_options(rel, set, reset),
            _ => {}
        }
        let cur = self.alter_target(rel, &[RelKind::Table, RelKind::PartitionedTable, RelKind::MatView], "SET")?;
        // A partitioned table holds no rows to apply parameters to; RESET leaves it as it is.
        if cur.kind == RelKind::PartitionedTable && set.iter().any(|o| !o.starts_with("toast.")) {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                "cannot specify storage parameters for a partitioned table",
            )
            .with_hint("Specify storage parameters for its leaf partitions instead."));
        }
        if cur.kind == RelKind::PartitionedTable {
            return Ok(());
        }
        let merged = merge_heap_options(&cur.options, set, reset)?;
        if merged == cur.options {
            return Ok(());
        }
        self.update_relation(rel, |r| {
            r.options = merged;
            Ok(())
        })
    }

    /// SET LOGGED / UNLOGGED.
    // CONTRACT
    pub fn set_persistence(&mut self, table: Oid, persistence: Persistence) -> Result<()> {
        let action = if persistence == Persistence::Unlogged { "SET UNLOGGED" } else { "SET LOGGED" };
        if let Some(seq) = self.snapshot()?.sequence(table).cloned() {
            // Sequences are not relation rows here; PG's ATPrepChangePersistence accepts them too
            // (ATT_TABLE | ATT_PARTITIONED_TABLE | ATT_SEQUENCE) and has no indexes or FKs to update.
            self.require_owner(&ObjectAddress::relation(table))?;
            if seq.persistence == Persistence::Temp {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    format!("cannot change logged status of table \"{}\" because it is temporary", seq.name),
                ));
            }
            if persistence == Persistence::Temp {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    format!("cannot change table \"{}\" to temporary", seq.name),
                ));
            }
            if seq.persistence == persistence {
                return Ok(());
            }
            return self.update_sequence(table, |s| {
                s.persistence = persistence;
                Ok(())
            });
        }
        let rel = self.alter_target(table, &[RelKind::Table], action)?;
        if rel.persistence == Persistence::Temp {
            return Err(PgError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                format!("cannot change logged status of table \"{}\" because it is temporary", rel.name),
            ));
        }
        if persistence == Persistence::Temp {
            return Err(PgError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                format!("cannot change table \"{}\" to temporary", rel.name),
            ));
        }
        if rel.persistence == persistence {
            return Ok(());
        }
        let snap = self.snapshot()?;
        if persistence == Persistence::Unlogged && snap.publication_rels().iter().any(|m| m.relid == table) {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot change table \"{}\" to unlogged because it is part of a publication", rel.name),
            )
            .with_detail("Unlogged relations cannot be replicated."));
        }
        if persistence == Persistence::Permanent {
            // A permanent table must not reference an unlogged one.
            for c in snap.constraints_of(table) {
                if let (ConstraintKind::ForeignKey, Some(fk)) = (c.kind, c.fk.as_ref()) {
                    if fk.ref_table == table {
                        continue;
                    }
                    if let Some(other) = snap.relation(fk.ref_table)
                        && other.persistence != Persistence::Permanent {
                            return Err(PgError::new(
                                SqlState::INVALID_TABLE_DEFINITION,
                                format!(
                                    "could not change table \"{}\" to logged because it references unlogged table \"{}\"",
                                    rel.name, other.name
                                ),
                            )
                            .with_constraint(c.name.clone()));
                        }
                }
            }
        } else {
            // ... and an unlogged table must not be referenced by a permanent one.
            for c in snap.foreign_keys_referencing(table) {
                if c.table == table {
                    continue;
                }
                if let Some(other) = snap.relation(c.table)
                    && other.persistence == Persistence::Permanent {
                        return Err(PgError::new(
                            SqlState::INVALID_TABLE_DEFINITION,
                            format!(
                                "could not change table \"{}\" to unlogged because it references logged table \"{}\"",
                                rel.name, other.name
                            ),
                        )
                        .with_constraint(c.name.clone()));
                    }
            }
        }
        let idx_oids: Vec<Oid> = snap.indexes_of(table).iter().map(|i| i.oid).collect();
        // Sequences owned by a column (identity, serial, OWNED BY) follow their table.
        let seq_oids: Vec<Oid> = rel
            .columns
            .iter()
            .flat_map(|c| snap.sequences_owned_by(table, c.attnum))
            .map(|s| s.oid)
            .collect();
        self.update_relation(table, |r| {
            r.persistence = persistence;
            Ok(())
        })?;
        for oid in seq_oids {
            self.update_sequence(oid, |s| {
                s.persistence = persistence;
                Ok(())
            })?;
        }
        for oid in idx_oids {
            self.update_index(oid, |i| {
                i.persistence = persistence;
                Ok(())
            })?;
        }
        // PG rewrites the table (`AT_REWRITE_ALTER_PERSISTENCE`): its rows become new row versions.
        self.follow_up(FollowUp::RewriteTable { table });
        Ok(())
    }

    /// REPLICA IDENTITY.
    // CONTRACT
    /// `ALTER {TABLE|MATERIALIZED VIEW} ... SET ACCESS METHOD`. `method` is `None` for `DEFAULT`, which
    /// takes `default` (`default_table_access_method`), except that a partitioned table then records none.
    /// Storage is the same for every table access method, so only `pg_class.relam` changes.
    pub fn set_access_method(&mut self, table: Oid, method: Option<&str>, default: Option<&str>) -> Result<()> {
        let mut rel = self.alter_target(
            table,
            &[RelKind::Table, RelKind::PartitionedTable, RelKind::MatView],
            "SET ACCESS METHOD",
        )?;
        let partitioned = rel.kind == RelKind::PartitionedTable;
        let before = rel.access_method;
        rel.access_method = match (method, default) {
            (Some("heap"), _) if partitioned => HEAP_OF_PARTITIONED,
            (Some(name), _) => self.table_access_method(name)?,
            (None, Some(name)) if !partitioned => self.table_access_method(name)?,
            (None, _) => 0,
        };
        // PG `ATPrepSetAccessMethod`: a change to a relation with storage is an AT_REWRITE_ACCESS_METHOD rewrite.
        // A partitioned table has no storage and only records the new method (`ATExecSetAccessMethodNoStorage`).
        let changed = rel.access_method != before;
        let storage = rel.kind != RelKind::PartitionedTable;
        self.put(CatalogObject::Relation(rel))?;
        if changed && storage {
            self.follow_up(FollowUp::RewriteAccessMethod { table });
        }
        Ok(())
    }

    pub fn set_replica_identity(&mut self, table: Oid, setting: &ReplicaIdentitySetting) -> Result<()> {
        let rel = self.alter_target(
            table,
            &[RelKind::Table, RelKind::PartitionedTable, RelKind::MatView],
            "REPLICA IDENTITY",
        )?;
        let snap = self.snapshot()?;
        let (ident, index_oid): (ReplicaIdentity, Option<Oid>) = match setting {
            ReplicaIdentitySetting::Default => (ReplicaIdentity::Default, None),
            ReplicaIdentitySetting::Full => (ReplicaIdentity::Full, None),
            ReplicaIdentitySetting::Nothing => (ReplicaIdentity::Nothing, None),
            ReplicaIdentitySetting::UsingIndex(ioid) => {
                let not_index_for = |n: &str| {
                    PgError::new(
                        SqlState::WRONG_OBJECT_TYPE,
                        format!("\"{}\" is not an index for table \"{}\"", n, rel.name),
                    )
                };
                let index = match snap.index(*ioid) {
                    Some(i) => i,
                    None => {
                        return Err(match snap.class_identity(*ioid) {
                            Some((_, n, _)) => not_index_for(n),
                            None => errors::cache_lookup_failed("index", *ioid),
                        });
                    }
                };
                if index.table != table {
                    return Err(not_index_for(&index.name));
                }
                if !index.unique || (index.method != IndexMethod::Btree && !index.exclusion) {
                    return Err(PgError::new(
                        SqlState::WRONG_OBJECT_TYPE,
                        format!("cannot use non-unique index \"{}\" as replica identity", index.name),
                    ));
                }
                if !index.immediate {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("cannot use non-immediate index \"{}\" as replica identity", index.name),
                    ));
                }
                if index.keys.iter().any(|k| k.expr.is_some()) {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("cannot use expression index \"{}\" as replica identity", index.name),
                    ));
                }
                if index.predicate.is_some() {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("cannot use partial index \"{}\" as replica identity", index.name),
                    ));
                }
                for key in index.key_columns() {
                    let attnum = key.column.unwrap_or(0);
                    if attnum <= 0 {
                        return Err(PgError::new(
                            SqlState::INVALID_COLUMN_REFERENCE,
                            format!(
                                "index \"{}\" cannot be used as replica identity because column {} is a system column",
                                index.name, attnum
                            ),
                        ));
                    }
                    let col = rel.column(attnum).ok_or_else(|| errors::cache_lookup_failed("attribute", table))?;
                    if !col.not_null {
                        return Err(PgError::new(
                            SqlState::WRONG_OBJECT_TYPE,
                            format!(
                                "index \"{}\" cannot be used as replica identity because column \"{}\" is nullable",
                                index.name, col.name
                            ),
                        ));
                    }
                    // PG 18.7 (tablecmds.c, index_check_replica_identity): the NOT NULL must be validated too.
                    if let Some(con) = snap.not_null_constraint(table, attnum).filter(|c| !c.validated) {
                        return Err(PgError::new(
                            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            format!("cannot use index \"{}\" as replica identity", index.name),
                        )
                        .with_detail(format!(
                            "The constraint \"{}\" on column \"{}\" is marked NOT VALID.",
                            con.name, col.name
                        ))
                        .with_hint("You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT."));
                    }
                }
                (ReplicaIdentity::Index, Some(*ioid))
            }
        };
        if rel.replica_identity != ident {
            self.update_relation(table, |r| {
                r.replica_identity = ident;
                Ok(())
            })?;
        }
        // Exactly the chosen index (if any) carries the `indisreplident` flag.
        let flags: Vec<(Oid, bool)> = snap.indexes_of(table).iter().map(|i| (i.oid, i.replident)).collect();
        for (oid, cur) in flags {
            let want = Some(oid) == index_oid;
            if cur != want {
                self.update_index(oid, |i| {
                    i.replident = want;
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    /// ENABLE/DISABLE/FORCE/NO FORCE ROW LEVEL SECURITY (`None` = unchanged).
    // CONTRACT
    pub fn set_row_security(&mut self, table: Oid, enable: Option<bool>, force: Option<bool>) -> Result<()> {
        let action = match (enable, force) {
            (Some(true), _) => "ENABLE ROW SECURITY",
            (Some(false), _) => "DISABLE ROW SECURITY",
            (None, Some(true)) => "FORCE ROW SECURITY",
            (None, Some(false)) => "NO FORCE ROW SECURITY",
            (None, None) => "ENABLE ROW SECURITY",
        };
        let rel = self.alter_target(table, &[RelKind::Table, RelKind::PartitionedTable], action)?;
        let new_enable = enable.unwrap_or(rel.row_security);
        let new_force = force.unwrap_or(rel.force_row_security);
        if new_enable == rel.row_security && new_force == rel.force_row_security {
            return Ok(());
        }
        self.update_relation(table, |r| {
            r.row_security = new_enable;
            r.force_row_security = new_force;
            Ok(())
        })
    }
}
