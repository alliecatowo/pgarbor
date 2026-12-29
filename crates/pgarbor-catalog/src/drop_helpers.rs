//! Per-object deletion helpers extracted from `drop`.
use super::*;

impl<'a> CatalogTxn<'a> {
    /// Delete a pg_class entry: relation, index or sequence.
    pub(super) fn drop_pg_class(&mut self, oid: Oid) -> Result<()> {
        if let Some((kind, rowtype, array)) = self.data.relations.get(&oid).map(|r| (r.kind, r.rowtype, r.array_type)) {
            let toast = self.data.relations.get(&oid).and_then(|r| r.toast.clone());
            self.remove(ObjKind::Relation, oid)?;
            self.forget_relation_stats(oid)?;
            if let Some(toast) = toast {
                self.forget_relation_stats(toast.table)?;
                self.clear_descriptions(class_oid::PG_CLASS, toast.table)?;
                self.clear_descriptions(class_oid::PG_CLASS, toast.index)?;
                // PG `performDeletion`: dropping a table drops its TOAST table and index internally.
                self.record_dropped_as(ObjectAddress::relation(toast.index), false, false);
                self.record_dropped_as(ObjectAddress::relation(toast.table), false, false);
            }
            if matches!(kind, RelKind::Table | RelKind::MatView) {
                self.follow_up(FollowUp::DropRelationData { relation: oid });
                self.follow_up(FollowUp::DropStats { function: false, oid });
            }
            for ty in [rowtype, array] {
                if ty != 0 {
                    self.clear_descriptions(class_oid::PG_TYPE, ty)?;
                }
            }
        } else if let Some(table) = self.data.indexes.get(&oid).map(|i| i.table) {
            self.remove(ObjKind::Index, oid)?;
            self.forget_index_stats(table, oid)?;
            self.follow_up(FollowUp::DropRelationData { relation: oid });
            self.follow_up(FollowUp::DropStats { function: false, oid });
        } else if self.data.sequences.contains_key(&oid) {
            self.remove(ObjKind::Sequence, oid)?;
            self.follow_up(FollowUp::DropSequenceState { sequence: oid });
        } else {
            return Err(errors::cache_lookup_failed("relation", oid));
        }
        self.clear_descriptions(class_oid::PG_CLASS, oid)
    }

    /// Turn a column into a dropped slot (PG `RemoveAttributeById`). Returns false when the whole
    /// relation is dropped too (nothing to do).
    pub(super) fn remove_dropped_column(&mut self, rel: Oid, attnum: i16, rel_set: &HashSet<Oid>) -> Result<bool> {
        if rel_set.contains(&rel) {
            return Ok(false);
        }
        let env = self.env()?;
        let layout = env
            .snapshot()
            .relation(rel)
            .and_then(|r| r.column(attnum))
            .filter(|c| !c.dropped)
            .map(|c| {
                env.type_info(c.type_id.oid)
                    .map(|t| (t.len, t.byval, t.align, c.storage.unwrap_or(t.storage)))
                    .ok_or_else(|| errors::cache_lookup_failed("type", c.type_id.oid))
            })
            .transpose()?;
        self.record_lost_column(rel, attnum)?;
        self.update_relation(rel, |r| {
            let relid = r.oid;
            let Some(c) = col_mut(r, attnum) else {
                return Err(PgError::internal(format!("column {attnum} of relation {relid} does not exist")));
            };
            if c.dropped {
                return Ok(());
            }
            c.name = Column::dropped_name(attnum);
            c.type_id = TypeId::new(0, c.type_id.typmod);
            c.not_null = false;
            c.default = None;
            c.identity = None;
            c.generated = None;
            c.missing_value = None;
            c.options.clear();
            c.acl = None;
            c.stat_target = None;
            c.dropped_layout = layout;
            c.dropped = true;
            Ok(())
        })?;
        if let Some(r) = self.data.relations.get(&rel) {
            let before = r.columns.iter().filter(|c| !c.dropped && c.attnum < attnum).count();
            self.reshape_row_bounds(rel, crate::partition::RowChange::Dropped(before))?;
        }
        self.forget_column_stats(rel, attnum)?;
        let key = DescriptionKey { objoid: rel, classoid: class_oid::PG_CLASS, objsubid: attnum as i32 };
        if self.data.descriptions.contains_key(&key) {
            self.set_description(key, None)?;
        }
        // PG `DeleteSecurityLabel` in `deleteOneObject`.
        let labels: Vec<_> = self.data.seclabels.keys().filter(|label| label.target == key).cloned().collect();
        for label in labels {
            self.set_seclabel(&label, None)?;
        }
        Ok(true)
    }

    /// Delete a constraint row and undo its NOT NULL effect on the owning column/domain.
    pub(super) fn remove_dropped_constraint(
        &mut self,
        oid: Oid,
        rel_set: &HashSet<Oid>,
        type_set: &HashSet<Oid>,
        dropped_cols: &HashSet<(Oid, i16)>,
    ) -> Result<()> {
        let c = self
            .data
            .constraints
            .get(&oid)
            .cloned()
            .ok_or_else(|| errors::cache_lookup_failed("constraint", oid))?;
        self.remove(ObjKind::Constraint, oid)?;
        self.clear_descriptions(class_oid::PG_CONSTRAINT, oid)?;
        if c.kind == ConstraintKind::NotNull {
            if c.domain != 0 {
                if !type_set.contains(&c.domain) && self.data.types.contains_key(&c.domain) {
                    self.update_type(c.domain, |t| {
                        if let TypeDef::Domain { not_null, .. } = &mut t.def {
                            *not_null = false;
                        }
                        Ok(())
                    })?;
                }
            } else if c.table != 0 && !rel_set.contains(&c.table) && self.data.relations.contains_key(&c.table) {
                let cols: Vec<i16> =
                    c.columns.iter().copied().filter(|a| !dropped_cols.contains(&(c.table, *a))).collect();
                if !cols.is_empty() {
                    self.update_relation(c.table, |r| {
                        for a in &cols {
                            if let Some(col) = col_mut(r, *a) {
                                col.not_null = false;
                            }
                        }
                        Ok(())
                    })?;
                }
            }
        }
        Ok(())
    }
}
