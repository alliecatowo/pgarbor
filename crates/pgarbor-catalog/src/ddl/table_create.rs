//! Helpers extracted from [`super::CatalogTxn::create_table`].
use super::super::spec::*;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::naming;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{TypeEnv, TypeId};

/// A serial/identity sequence to create after the table row exists.
pub(super) struct SeqPlan {
    /// Index into the column list.
    pub(super) idx: usize,
    pub(super) name: String,
    pub(super) type_oid: Oid,
    pub(super) options: SequenceOptions,
    pub(super) identity: Option<IdentityKind>,
}

pub(super) struct BuiltColumns {
    pub(super) columns: Vec<Column>,
    pub(super) plans: Vec<SeqPlan>,
    pub(super) notnull_cols: Vec<(usize, Option<String>)>,
}

/// The NOT NULL constraints of a new table, one per column (PG `AddRelationNotNullConstraints`): those of
/// the column definitions (`columns`: index and written name), then the table constraints.
pub(super) fn merge_not_nulls(spec: &CreateTableSpec, columns: &[(usize, Option<String>)]) -> Result<Vec<ConstraintSpec>> {
    let conflict = |column: &str| {
        PgError::new(
            SqlState::SYNTAX_ERROR,
            format!("conflicting NO INHERIT declaration for not-null constraint on column \"{column}\""),
        )
    };
    let mut written: Vec<ConstraintSpec> = Vec::new();
    for (i, name) in columns {
        let column = &spec.columns[*i];
        let no_inherit = column.not_null_no_inherit;
        let mut c = ConstraintSpec::new(ConstraintSpecKind::NotNull { column: column.name.clone(), no_inherit });
        c.name = name.clone();
        written.push(c);
    }
    written.extend(spec.constraints.iter().filter(|c| matches!(c.kind, ConstraintSpecKind::NotNull { .. })).cloned());
    let mut out: Vec<ConstraintSpec> = Vec::with_capacity(written.len());
    for c in written {
        // A NO INHERIT not-null on a partitioned table is refused when it is added, after the CHECKs (PG order).
        let ConstraintSpecKind::NotNull { column, no_inherit } = &c.kind else { continue };
        let same = |o: &&mut ConstraintSpec| matches!(&o.kind, ConstraintSpecKind::NotNull { column: k, .. } if k == column);
        let Some(prior) = out.iter_mut().find(same) else {
            out.push(c);
            continue;
        };
        if !matches!(&prior.kind, ConstraintSpecKind::NotNull { no_inherit: n, .. } if n == no_inherit) {
            return Err(conflict(column));
        }
        match (&prior.name, c.name) {
            (None, name) => prior.name = name,
            (Some(a), Some(b)) if *a != b => {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("conflicting not-null constraint names \"{a}\" and \"{b}\""),
                ))
            }
            _ => {}
        }
    }
    // The primary key needs constraints that are inherited.
    for c in &out {
        let ConstraintSpecKind::NotNull { column, no_inherit: true } = &c.kind else { continue };
        let is_key = |k: &ConstraintSpec| {
            matches!(&k.kind, ConstraintSpecKind::PrimaryKey { columns, .. } if columns.contains(column))
        };
        if spec.constraints.iter().any(is_key) {
            return Err(conflict(column));
        }
    }
    Ok(out)
}

/// Default text of a serial column as PG prints it: the regclass literal is schema-qualified only
/// when the sequence's schema is not on the search path.
pub(super) fn regclass_literal(name: &str, schema: &str, visible: bool) -> Result<String> {
    let q = if visible {
        pgarbor_types::text::format::quote_identifier(name)?
    } else {
        format!(
            "{}.{}",
            pgarbor_types::text::format::quote_identifier(schema)?,
            pgarbor_types::text::format::quote_identifier(name)?
        )
    };
    Ok(format!("nextval('{}'::regclass)", q.replace('\'', "''")))
}

impl<'a> CatalogTxn<'a> {
    pub(super) fn build_table_columns(
        &mut self,
        env: &CatalogEnv,
        snap: &crate::snapshot::CatalogSnapshot,
        spec: &CreateTableSpec,
        table_oid: Oid,
        rowtype: Oid,
    ) -> Result<BuiltColumns> {
        let ns = spec.namespace;
        let mut columns: Vec<Column> = Vec::with_capacity(spec.columns.len());
        let mut plans: Vec<SeqPlan> = Vec::new();
        let mut chosen: Vec<String> = vec![spec.name.clone()];
        let mut notnull_cols: Vec<(usize, Option<String>)> = Vec::new();
        for (i, c) in spec.columns.iter().enumerate() {
            let attnum = (i + 1) as i16;
            let type_id = match c.serial {
                Some(s) => TypeId::of(s.type_oid()),
                None => c.type_id,
            };
            let collation = match c.collation {
                Some(o) => o,
                None => match env.type_info(type_id.oid) {
                    Some(ti) => ti.collation,
                    None => return Err(errors::cache_lookup_failed("type", type_id.oid)),
                },
            };
            let mut col = Column::new(attnum, c.name.clone(), type_id, collation);
            col.ndims = c.ndims;
            col.storage = c.storage;
            col.compression = c.compression;
            let mut needs_nn = false;
            let mut nn_name: Option<String> = None;
            if let Some(n) = &c.not_null {
                needs_nn = true;
                nn_name = n.clone();
            }
            if c.serial.is_some() {
                needs_nn = true;
                let name = naming::choose_relation_name(snap, ns, &spec.name, Some(&c.name), "seq", &chosen)?;
                chosen.push(name.clone());
                plans.push(SeqPlan {
                    idx: i,
                    name,
                    type_oid: type_id.oid,
                    options: SequenceOptions::default(),
                    identity: None,
                });
            } else if let Some(id) = &c.identity {
                needs_nn = true;
                let name = naming::choose_identity_sequence_name(
                    snap,
                    ns,
                    &spec.name,
                    Some(&c.name),
                    id.sequence_name.as_deref(),
                    &chosen,
                )?;
                chosen.push(name.clone());
                let t = id.options.type_oid.unwrap_or(type_id.oid);
                plans.push(SeqPlan {
                    idx: i,
                    name,
                    type_oid: t,
                    options: id.options.clone(),
                    identity: Some(id.kind),
                });
            } else if let Some(g) = &c.generated {
                col.generated = Some(g.kind);
                col.default = Some(ColumnDefault {
                    oid: self.new_oid()?,
                    expr: crate::pending::name_row_type(CatalogTxn::bind_self_deps(&g.expr, table_oid), rowtype),
                });
            } else if let Some(d) = c.default.as_ref().filter(|d| !d.null_const) {
                col.default = Some(ColumnDefault {
                    oid: self.new_oid()?,
                    expr: crate::pending::name_row_type(CatalogTxn::bind_self_deps(d, table_oid), rowtype),
                });
            }
            if needs_nn {
                notnull_cols.push((i, nn_name));
            }
            columns.push(col);
        }
        Ok(BuiltColumns { columns, plans, notnull_cols })
    }

    pub(super) fn create_column_sequences(
        &mut self,
        table_oid: Oid,
        spec: &CreateTableSpec,
        seq_oids: &[Oid],
        plans: &[SeqPlan],
    ) -> Result<Vec<Oid>> {
        let ns = spec.namespace;
        let mut sequences: Vec<Oid> = Vec::with_capacity(plans.len());
        for (k, p) in plans.iter().enumerate() {
            let attnum = (p.idx + 1) as i16;
            let seq_oid = match seq_oids.get(k) {
                Some(oid) => *oid,
                None => self.new_oid()?,
            };
            let seq = self.create_column_sequence_as(
                seq_oid,
                &crate::ddl::sequence::ColumnSequenceSpec {
                    namespace: ns,
                    name: &p.name,
                    owner: spec.owner,
                    persistence: spec.persistence,
                    type_oid: p.type_oid,
                    options: &p.options,
                    owned_by: (table_oid, attnum),
                    identity: p.identity.is_some(),
                },
            )?;
            sequences.push(seq);
            let idx = p.idx;
            if let Some(kind) = p.identity {
                self.update_relation(table_oid, |r| {
                    if let Some(c) = r.columns.get_mut(idx) {
                        c.identity = Some(Identity { kind, sequence: seq });
                    }
                    Ok(())
                })?;
            } else {
                let env2 = self.env()?;
                let schema = match env2.snapshot().namespace(ns) {
                    Some(n) => n.name.clone(),
                    None => return Err(errors::cache_lookup_failed("schema", ns)),
                };
                let visible = env2.search_path().contains(&ns);
                let sql = regclass_literal(&p.name, &schema, visible)?;
                let expr = StoredExpr::new(sql).with_deps(vec![ObjectAddress::relation(seq)]);
                let def_oid = self.new_oid()?;
                self.update_relation(table_oid, |r| {
                    if let Some(c) = r.columns.get_mut(idx) {
                        c.default = Some(ColumnDefault { oid: def_oid, expr });
                    }
                    Ok(())
                })?;
            }
        }
        Ok(sequences)
    }

    pub(super) fn apply_new_table_constraints(
        &mut self,
        table_oid: Oid,
        spec: &CreateTableSpec,
        notnull_cols: &[(usize, Option<String>)],
        merged: Option<&super::super::inherit::Merged>,
    ) -> Result<Vec<Oid>> {
        // 6. constraints in PG order: CHECKs, NOT NULLs, PRIMARY KEY / UNIQUE, FOREIGN KEYs
        let mut specs: Vec<ConstraintSpec> = Vec::new();
        for c in &spec.constraints {
            if matches!(c.kind, ConstraintSpecKind::Check { .. }) {
                specs.push(c.clone());
            }
        }
        let not_nulls = merge_not_nulls(spec, notnull_cols)?;
        let nn_columns: Vec<usize> = not_nulls
            .iter()
            .filter_map(|c| match &c.kind {
                ConstraintSpecKind::NotNull { column, .. } => spec.columns.iter().position(|x| &x.name == column),
                _ => None,
            })
            .collect();
        specs.extend(not_nulls);
        for c in &spec.constraints {
            if matches!(c.kind, ConstraintSpecKind::PrimaryKey { .. } | ConstraintSpecKind::Unique { .. }) {
                specs.push(c.clone());
            }
        }
        specs.extend(spec.constraints.iter().filter(|c| matches!(c.kind, ConstraintSpecKind::Exclusion { .. })).cloned());
        let foreign_keys: Vec<ConstraintSpec> =
            spec.constraints.iter().filter(|c| matches!(c.kind, ConstraintSpecKind::ForeignKey { .. })).cloned().collect();
        // A partition gets its parent's indexes first, then the constraints it declares itself.
        let mut own: Vec<ConstraintSpec> = Vec::new();
        if spec.extra.partition_of.is_some() {
            let on_index = |c: &ConstraintSpec| {
                matches!(
                    c.kind,
                    ConstraintSpecKind::PrimaryKey { .. }
                        | ConstraintSpecKind::Unique { .. }
                        | ConstraintSpecKind::Exclusion { .. }
                )
            };
            (own, specs) = specs.into_iter().partition(on_index);
            own.extend(foreign_keys.iter().cloned());
        }
        // The objects of LIKE clauses come between the table's own indexes and its foreign keys.
        // PG adds the CHECKs of LIKE clauses before the NOT NULLs, so a NO INHERIT not-null on a partitioned
        // table is refused only after the LIKE objects (a NO INHERIT CHECK there is refused first).
        let (refused_not_nulls, specs): (Vec<ConstraintSpec>, Vec<ConstraintSpec>) = specs.into_iter().partition(|c| {
            spec.kind == RelKind::PartitionedTable && matches!(c.kind, ConstraintSpecKind::NotNull { no_inherit: true, .. })
        });
        let mut constraints = self.add_constraints_to_new_table(table_oid, &specs)?;
        constraints.extend(self.create_like_objects(table_oid, &spec.extra.like_objects)?);
        if !refused_not_nulls.is_empty() {
            return Err(errors::partitioned_not_null_no_inherit());
        }
        if spec.extra.partition_of.is_none() {
            // Indexes that do not cover the partition key are refused before any foreign key is looked at.
            if spec.extra.partition_key.is_some() {
                self.set_partition_key(table_oid, spec)?;
                self.check_partitioned_indexes(table_oid)?;
            }
            constraints.extend(self.add_constraints_to_new_table(table_oid, &foreign_keys)?);
        }

        // Re-assert Column::not_null for the folded NOT NULL columns.
        let need_fix = match self.data().relations.get(&table_oid) {
            Some(r) => nn_columns.iter().any(|i| r.columns.get(*i).map(|c| !c.not_null).unwrap_or(false)),
            None => return Err(errors::cache_lookup_failed("relation", table_oid)),
        };
        if need_fix {
            self.update_relation(table_oid, |r| {
                for i in &nn_columns {
                    if let Some(c) = r.columns.get_mut(*i) {
                        c.not_null = true;
                    }
                }
                Ok(())
            })?;
        }

        // Inheritance links, inherited constraints, partition key / bound (inherit.rs, partitioned.rs).
        if let Some(m) = merged {
            self.finish_inheritance(table_oid, m, spec)?;
        }
        self.finish_partitioning(table_oid, spec)?;
        if !own.is_empty() {
            constraints.extend(self.add_constraints_to_new_table(table_oid, &own)?);
            self.check_partitioned_indexes(table_oid)?;
        }
        if let Some(p) = &spec.extra.partition_of {
            self.clone_row_triggers_to_partition(p.parent, table_oid)?;
        }

        self.apply_like_comments(table_oid, &spec.extra.comments)?;
        Ok(constraints)
    }
}
