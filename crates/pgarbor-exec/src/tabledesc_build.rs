//! Building [`TableDesc`] descriptors from the catalog snapshot (columns, indexes, checks, FKs).
use pgarbor_catalog::index_am::{key_check, key_encoding_type, key_rule, returnable, support_proc, KeyRule};
use pgarbor_catalog::model::{
    Column, Constraint, ConstraintKind, GeneratedKind, Index, IndexKey, IndexMethod, RelKind, StoredExpr,
};
use pgarbor_catalog::partition::all_partitions_of;
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind, OpRef};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::keycodec::KeyColumn;
use pgarbor_types::varlena::Compression;
use pgarbor_types::Datum;

use crate::context::SessionEnv;
use crate::error::relation_vanished;
use crate::plfunc::{LANG_C, LANG_INTERNAL};

use super::expr::{bind_column_default_text, bind_stored_text, columns_to_input_refs};
use super::{CheckDesc, ColDesc, FkDesc, IdxKeyDesc, IndexDesc, RenamedLabels, TableDesc};

/// Same as [`table_desc`] but from a snapshot taken from `se.env` without a cache (used while the
/// `ExecContext` is mutably borrowed elsewhere, and by DDL follow-ups right after a catalog change).
pub fn build_table_desc(se: &SessionEnv, oid: Oid) -> Result<TableDesc> {
    describe(se, oid, false)
}

/// The row shape of a foreign table for a scan through its wrapper's handler.
pub(crate) fn foreign_table_desc(se: &SessionEnv, oid: Oid) -> Result<TableDesc> {
    describe(se, oid, true)
}

fn describe(se: &SessionEnv, oid: Oid, foreign: bool) -> Result<TableDesc> {
    let snap = se.env.snapshot();
    let rel = snap.relation(oid).ok_or_else(|| relation_vanished(oid))?;
    // Row storage is what DML and table-shaped DDL need; views, indexes, sequences, ... have none.
    // A partitioned table has no rows of its own: DML routes them to partitions (`crate::partition`),
    // so its (partitioned) indexes and outgoing foreign keys are maintained on the partitions.
    // A view has no rows either, but a write takes its row shape: for its triggers, and for a MERGE whose
    // actions all do nothing.
    let view = rel.kind == RelKind::View;
    if rel.kind == RelKind::ForeignTable && !foreign {
        return Err(pgarbor_catalog::ddl::foreign::no_access(snap, oid));
    }
    if !view && !foreign && !matches!(rel.kind, RelKind::Table | RelKind::MatView | RelKind::PartitionedTable) {
        return Err(relation_vanished(oid));
    }
    let partitioned = rel.kind == RelKind::PartitionedTable;
    let schema = namespace_name(snap, rel.namespace)?;
    let cols = rel.columns.iter().map(|c| col_desc(se, c)).collect::<Result<Vec<ColDesc>>>()?;
    let indexes = if partitioned { Vec::new() } else { index_descs(se, snap, oid, true)? };
    let unfinished = if partitioned { Vec::new() } else { index_descs(se, snap, oid, false)? };
    let checks = check_descs(se, snap, oid)?;
    let mut virtual_not_null: Vec<(usize, BoundExpr)> = Vec::new();
    for (slot, c) in rel.columns.iter().enumerate() {
        if c.dropped || !c.not_null || c.generated != Some(GeneratedKind::Virtual) {
            continue;
        }
        if let Some(d) = c.default.as_ref() {
            let g = bind_column_default_text(se, &d.expr, oid, &c.name, c.type_id)?;
            virtual_not_null.push((slot, columns_to_input_refs(expand_virtual_columns(se, snap, oid, g)?)?));
        }
    }
    let mut stored_generated = Vec::new();
    for c in &rel.columns {
        if c.dropped || c.generated != Some(GeneratedKind::Stored) {
            continue;
        }
        if let Some(d) = c.default.as_ref() {
            let g = bind_column_default_text(se, &d.expr, oid, &c.name, c.type_id)?;
            let g = expand_virtual_columns(se, snap, oid, g)?;
            let g = g.transform(&mut |node: BoundExpr| -> Result<BoundExpr> {
                if matches!(&node.kind, ExprKind::Column(c)
                    if c.levels_up == 0 && c.rt_index == 1 && c.attnum == -6)
                {
                    return Ok(BoundExpr::new(ExprKind::Const(Datum::Oid(oid)), node.ty));
                }
                Ok(node)
            })?;
            stored_generated.push((c.attnum, columns_to_input_refs(g)?));
        }
    }
    let fks_out = if partitioned { Vec::new() } else { outgoing_fks(snap, oid)? };
    let fks_in = incoming_fks(snap, oid)?;
    Ok(TableDesc {
        oid,
        schema,
        name: rel.name.clone(),
        kind: rel.kind,
        cols,
        indexes,
        unfinished,
        checks,
        virtual_not_null,
        stored_generated,
        fks_out,
        fks_in,
        renamed_labels: RenamedLabels::of(&se.env),
        toast_target: rel.options.iter().find_map(|o| o.strip_prefix("toast_tuple_target=")?.parse().ok()),
        fill_reserve: pgarbor_common::page::reserve_of(
            rel.options.iter().find_map(|o| o.strip_prefix("fillfactor=")?.parse().ok()).unwrap_or(100),
        ),
    })
}

/// The foreign keys rows of `oid` must satisfy: its own and, for a partition, those declared on
/// the partitioned tables above it (same constraint name, columns matched by name).
fn outgoing_fks(snap: &CatalogSnapshot, oid: Oid) -> Result<Vec<FkDesc>> {
    let mut out = Vec::new();
    let mut tables = vec![oid];
    tables.extend(snap.partition_ancestors(oid));
    for table in tables {
        for c in snap.constraints_of(table) {
            // A derived key is enforced through the constraint it comes from.
            if c.kind != ConstraintKind::ForeignKey || !c.enforced || c.parent != 0 {
                continue;
            }
            let mut fk = fk_desc(snap, c)?;
            if table != oid {
                move_referencing_side(snap, &mut fk, table, oid)?;
                (fk.fk_schema, fk.fk_table_name) = qualified_rel_name(snap, oid)?;
            }
            out.push(fk);
        }
    }
    Ok(out)
}

/// The foreign keys that reference rows of `oid`, directly or through a partitioned table above
/// it. A key declared on a partitioned referencing table yields one entry per leaf partition (where
/// the rows are), keeping the partitioned table's name for messages. A partition of a referenced
/// table is reported as PostgreSQL's per-partition clone, `<constraint>_<n>`.
fn incoming_fks(snap: &CatalogSnapshot, oid: Oid) -> Result<Vec<FkDesc>> {
    let mut out = Vec::new();
    let mut tables = vec![oid];
    tables.extend(snap.partition_ancestors(oid));
    for table in tables {
        for c in snap.foreign_keys_referencing(table) {
            if c.kind != ConstraintKind::ForeignKey || !c.enforced || c.parent != 0 {
                continue;
            }
            let mut fk = fk_desc(snap, c)?;
            if table != oid {
                if let Some(row) = snap.referenced_side_row(c.oid, oid) {
                    fk.name = row.name.clone();
                }
                move_referenced_side(snap, &mut fk, oid)?;
            }
            let leaves = if snap.relation(c.table).is_some_and(|r| r.kind == RelKind::PartitionedTable) {
                leaf_partitions(snap, c.table)?
            } else {
                Vec::new()
            };
            // With no partition to store rows, the declared entry still runs the action's statement.
            if leaves.is_empty() {
                out.push(fk);
                continue;
            }
            for leaf in leaves {
                let mut per_leaf = fk.clone();
                move_referencing_side(snap, &mut per_leaf, c.table, leaf)?;
                out.push(per_leaf);
            }
        }
    }
    Ok(out)
}

/// All partitions below `table`, at any depth, also those that are being detached.
fn partition_descendants(snap: &CatalogSnapshot, table: Oid) -> Result<Vec<Oid>> {
    let mut out: Vec<Oid> = all_partitions_of(snap, table)?.into_iter().map(|(c, _)| c).collect();
    let mut next = 0;
    while let Some(&child) = out.get(next) {
        next += 1;
        for (grandchild, _) in all_partitions_of(snap, child)? {
            if !out.contains(&grandchild) {
                out.push(grandchild);
            }
        }
    }
    Ok(out)
}

/// The partitions below `table` that store rows, as foreign keys see them. Their queries always use a new
/// snapshot (PG `ri_PerformCheck`), so a partition that is being detached is no longer one.
pub(crate) fn leaf_partitions(snap: &CatalogSnapshot, table: Oid) -> Result<Vec<Oid>> {
    let mut all = partition_descendants(snap, table)?;
    let leaving = |oid: Oid| oid != table && snap.relation(oid).is_some_and(|r| r.detach_pending);
    all.retain(|t| snap.relation(*t).is_some_and(|r| r.kind != RelKind::PartitionedTable));
    all.retain(|t| {
        let mut line = std::iter::once(*t).chain(snap.partition_ancestors(*t)).take_while(|oid| *oid != table);
        !line.any(leaving)
    });
    Ok(all)
}

/// Attribute numbers of relation `from` translated to the same-named columns of `to`.
fn remap_attnums(snap: &CatalogSnapshot, from: Oid, to: Oid, attnums: &[i16]) -> Result<Vec<i16>> {
    let from_rel = snap.relation(from).ok_or_else(|| relation_vanished(from))?;
    let to_rel = snap.relation(to).ok_or_else(|| relation_vanished(to))?;
    attnums
        .iter()
        .map(|&a| {
            from_rel
                .column(a)
                .and_then(|c| to_rel.column_by_name(&c.name))
                .map(|c| c.attnum)
                .ok_or_else(|| PgError::internal(format!("attribute {a} of relation {from} has no counterpart in {to}")))
        })
        .collect()
}

/// Re-express the referencing columns of `fk`, declared on `from`, on its partition `to`.
fn move_referencing_side(snap: &CatalogSnapshot, fk: &mut FkDesc, from: Oid, to: Oid) -> Result<()> {
    fk.cols = remap_attnums(snap, from, to, &fk.cols)?;
    fk.delete_set_columns = remap_attnums(snap, from, to, &fk.delete_set_columns)?;
    fk.fk_table = to;
    Ok(())
}

/// Re-express the referenced side of `fk` on partition `to` of the referenced table: its columns
/// and its partition of the referenced unique index.
pub(crate) fn move_referenced_side(snap: &CatalogSnapshot, fk: &mut FkDesc, to: Oid) -> Result<()> {
    let belongs = |mut index: Oid| {
        // The chain is at most as deep as the partition tree.
        for _ in 0..=snap.partition_ancestors(to).len() {
            if index == fk.ref_index {
                return true;
            }
            match snap.index(index) {
                Some(i) => index = i.parent,
                None => break,
            }
        }
        false
    };
    let index = snap
        .indexes_of(to)
        .into_iter()
        .find(|i| belongs(i.oid))
        .map(|i| i.oid)
        .ok_or_else(|| PgError::internal(format!("partition {to} has no partition of index {}", fk.ref_index)))?;
    fk.ref_cols = remap_attnums(snap, fk.ref_table, to, &fk.ref_cols)?;
    fk.ref_index = index;
    fk.ref_table = to;
    (fk.ref_schema, fk.ref_table_name) = qualified_rel_name(snap, to)?;
    Ok(())
}

/// Schema name of a namespace OID (a missing namespace is catalog corruption: XX000).
fn namespace_name(snap: &CatalogSnapshot, oid: Oid) -> Result<String> {
    snap.namespace(oid)
        .map(|n| n.name.clone())
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for namespace {oid}")))
}

/// (schema, relation name) of a relation OID.
fn qualified_rel_name(snap: &CatalogSnapshot, oid: Oid) -> Result<(String, String)> {
    let rel = snap.relation(oid).ok_or_else(|| relation_vanished(oid))?;
    Ok((namespace_name(snap, rel.namespace)?, rel.name.clone()))
}

/// One attribute slot. `missing` is parsed from the stored text with the column type's input function.
fn col_desc(se: &SessionEnv, c: &Column) -> Result<ColDesc> {
    let missing = match (&c.missing_value, c.dropped) {
        (Some(text), false) => Some(pgarbor_types::io::input(&se.io_ctx(), c.type_id, text)?),
        _ => None,
    };
    Ok(ColDesc {
        attnum: c.attnum,
        name: c.name.clone(),
        ty: c.type_id,
        not_null: c.not_null,
        dropped: c.dropped,
        generated: c.generated,
        identity: c.identity.map(|i| i.kind),
        missing,
        storage: c.storage,
        compression: c.compression.and_then(Compression::from_char),
        collation: c.collation,
    })
}

/// The indexes of `table` that are kept up to date and are, or are not, `valid`: primary key first, then other unique, then the rest; ties by OID
/// (`constraints_of`/`indexes_of` are OID-sorted, and the sort below is stable).
fn index_descs(se: &SessionEnv, snap: &CatalogSnapshot, table: Oid, valid: bool) -> Result<Vec<IndexDesc>> {
    let mut indexes: Vec<&Index> = snap
        .indexes_of(table)
        .into_iter()
        .filter(|i| i.is_ready() && i.valid == valid)
        .collect();
    indexes.sort_by_key(|i| (index_group(i), i.oid));
    indexes.into_iter().map(|i| index_desc(se, snap, table, i)).collect()
}

/// The descriptor of an index in whatever state, for its build.
pub(crate) fn any_index(se: &SessionEnv, index: Oid) -> Result<IndexDesc> {
    let snap = se.env.snapshot();
    let i = snap.index(index).ok_or_else(|| crate::error::relation_vanished(index))?;
    index_desc(se, snap, i.table, i)
}

fn index_group(i: &Index) -> u8 {
    if i.primary {
        0
    } else if i.unique {
        1
    } else {
        2
    }
}

fn index_desc(se: &SessionEnv, snap: &CatalogSnapshot, table: Oid, i: &Index) -> Result<IndexDesc> {
    let mut keys = Vec::with_capacity(i.key_columns().len());
    let mut key_cols = Vec::with_capacity(i.key_columns().len());
    let mut rules = Vec::with_capacity(i.key_columns().len());
    let mut support = Vec::with_capacity(i.key_columns().len());
    let mut checks = Vec::with_capacity(i.key_columns().len());
    for k in i.key_columns() {
        // CREATE INDEX accepts only operator classes that have a rule.
        let rule = key_rule(&se.env, k.opclass).ok_or_else(|| {
            PgError::internal(format!("index \"{}\" has unsupported operator class {}", i.name, k.opclass))
        })?;
        rules.push(rule);
        support.push(match rule {
            KeyRule::Compared | KeyRule::HashBy => Some(support_function(se, k.opclass, k.entry_collation, &i.name)?),
            _ => None,
        });
        checks.push(key_check(&se.env, k.opclass));
        keys.push(index_key_desc(se, table, k)?);
        key_cols.push(KeyColumn {
            ty: key_encoding_type(&se.env, k.type_id, k.opclass),
            desc: k.descending,
            nulls_first: k.nulls_first,
            collation: k.entry_collation,
        });
    }
    let mut include = Vec::with_capacity(i.include_columns().len());
    for k in i.include_columns() {
        include.push(index_key_desc(se, table, k)?);
    }
    let returned = match i.method {
        IndexMethod::Gist | IndexMethod::SpGist => {
            let classes = i.key_columns().iter().enumerate();
            classes.map(|(n, k)| returnable(&se.env, i.method, n + 1, Some(k.opclass)) == Some(true)).collect()
        }
        _ => Vec::new(),
    };
    let predicate = i.predicate.as_ref().map(|p| bound_row_expr(se, p, table)).transpose()?;
    let constraint = i.constraint.and_then(|co| snap.constraint(co).map(|c| (co, c.name.clone())));
    let mut exclusion = Vec::new();
    let ops = i.constraint.and_then(|co| snap.constraint(co)).map(|c| c.exclusion_ops.as_slice()).unwrap_or_default();
    for (oid, key) in ops.iter().zip(i.key_columns()) {
        let op = se.env.operator_info(*oid).ok_or_else(|| PgError::internal(format!("cache lookup failed for operator {oid}")))?;
        exclusion.push(OpRef {
            op: op.oid,
            proc: op.proc,
            name: op.name,
            volatility: Volatility::Immutable,
            strict: true,
            collation: key.entry_collation,
        });
    }
    Ok(IndexDesc {
        checks,
        stale: i.stale_keys(&se.env),
        exclusion,
        oid: i.oid,
        name: i.name.clone(),
        valid: i.valid,
        unique: i.unique && !i.exclusion,
        without_overlaps: i.unique && i.exclusion,
        primary: i.primary,
        deferrable: !i.immediate,
        nulls_not_distinct: i.nulls_not_distinct,
        keys,
        include,
        key_cols,
        predicate,
        constraint,
        method: i.method,
        rules,
        key_options: match i.key_columns().iter().all(|k| k.opclass_options.is_empty()) {
            true => Vec::new(),
            false => i.key_columns().iter().map(|k| k.option_texts()).collect(),
        },
        support,
        returned,
        options: i.options.clone(),
    })
}

/// Support function 1 of a user or extension operator class. Like PostgreSQL, index code calls it with the collation
/// of the key (`indcollation`; 0 for those in code point order) and without looking at EXECUTE.
fn support_function(se: &SessionEnv, opclass: Oid, collation: Oid, index: &str) -> Result<OpRef> {
    let proc = support_proc(&se.env, opclass, 1)
        .ok_or_else(|| PgError::internal(format!("missing support function 1 for index \"{index}\"")))?;
    // The body of a user-defined routine does not learn the collation of its call. The functions of an
    // extension (C) are built in and do.
    let has_body = || se.env.snapshot().function(proc).is_none_or(|f| ![LANG_INTERNAL, LANG_C].contains(&f.language));
    if collation != 0 && proc >= crate::eval_call::FIRST_USER_OID && has_body() {
        return Err(PgError::unimplemented("SQL-14", "user-defined functions and operators with ICU collations"));
    }
    Ok(OpRef { op: 0, proc, name: format!("support function {proc}"), volatility: Volatility::Immutable, strict: false, collation })
}

fn index_key_desc(se: &SessionEnv, table: Oid, k: &IndexKey) -> Result<IdxKeyDesc> {
    let (expr, label) = match &k.expr {
        Some(stored) => {
            // Errors name the functions of a key as the current search path needs them (PG `pg_get_indexdef_columns`).
            // The detail prints the key in pretty mode (PG `pg_get_indexdef_columns(oid, true)`): `c2::circle`, not `(c2)::circle`.
            let pretty = pgarbor_catalog::printer::PrintStyle::new(true);
            let owner = pgarbor_catalog::printer::TextOwner::Relation(table);
            let shown = se.env.print_stored(owner, stored, pretty).unwrap_or(std::borrow::Cow::Borrowed(&stored.sql));
            (Some(bound_row_expr(se, stored, table)?), pgarbor_catalog::deparse::index_expr_detail_text(&shown))
        }
        None => (None, pgarbor_types::text::format::quote_identifier(&k.name)?),
    };
    Ok(IdxKeyDesc { column: k.column, expr, ty: k.type_id, descending: k.descending, nulls_first: k.nulls_first, label })
}

/// Enforced CHECK constraints of `table`, bound over the full row (`NOT NULL` is a column flag).
fn check_descs(se: &SessionEnv, snap: &CatalogSnapshot, table: Oid) -> Result<Vec<CheckDesc>> {
    let mut out = Vec::new();
    for c in snap.constraints_of(table) {
        if c.kind != ConstraintKind::Check || !c.enforced {
            continue;
        }
        let stored = c
            .check
            .as_ref()
            .ok_or_else(|| PgError::internal(format!("cache lookup failed for constraint {}", c.oid)))?;
        // VIRTUAL generated columns are NULL in storage: a CHECK reads their generation expression
        // (PG `expand_generated_columns_in_expr` in `ExecRelCheck`).
        let bound = expand_virtual_columns(se, snap, table, bind_stored_text(se, stored, table)?)?;
        out.push(CheckDesc {
            oid: c.oid,
            name: c.name.clone(),
            expr: columns_to_input_refs(bound)?,
            validated: c.validated,
        });
    }
    Ok(out)
}

/// Replace references to VIRTUAL generated columns of `table` (bind-time `Column{rt_index: 1}`) with
/// their bound generation expressions, which themselves reference only non-virtual columns.
fn expand_virtual_columns(se: &SessionEnv, snap: &CatalogSnapshot, table: Oid, expr: BoundExpr) -> Result<BoundExpr> {
    let rel = match snap.relation(table) {
        Some(r) => r,
        None => return Ok(expr),
    };
    let mut gens: Vec<(i16, BoundExpr)> = Vec::new();
    for c in rel.columns.iter() {
        if c.dropped || c.generated != Some(GeneratedKind::Virtual) {
            continue;
        }
        if let Some(d) = c.default.as_ref() {
            let mut g = bind_column_default_text(se, &d.expr, table, &c.name, c.type_id)?;
            // The column's collation, not that of its expression (PG `expand_generated_columns_in_expr`).
            if c.collation != 0 && g.collation != c.collation {
                let kind = ExprKind::Collate(Box::new(pgarbor_sql::ir::CollateExpr { arg: g, collation: c.collation }));
                g = BoundExpr::new(kind, c.type_id).collated(c.collation);
            }
            gens.push((c.attnum, g));
        }
    }
    if gens.is_empty() {
        return Ok(expr);
    }
    expr.transform(&mut |node: BoundExpr| -> Result<BoundExpr> {
        if let ExprKind::Column(c) = &node.kind
            && c.levels_up == 0 && c.rt_index == 1
                && let Some((_, g)) = gens.iter().find(|(a, _)| *a == c.attnum) {
                    return Ok(g.clone());
                }
        Ok(node)
    })
}

fn fk_desc(snap: &CatalogSnapshot, c: &Constraint) -> Result<FkDesc> {
    let fk = c
        .fk
        .as_ref()
        .ok_or_else(|| PgError::internal(format!("cache lookup failed for constraint {}", c.oid)))?;
    let (fk_schema, fk_table_name) = qualified_rel_name(snap, c.table)?;
    let (ref_schema, ref_table_name) = qualified_rel_name(snap, fk.ref_table)?;
    Ok(FkDesc {
        oid: c.oid,
        name: c.name.clone(),
        fk_table: c.table,
        fk_schema,
        fk_table_name,
        cols: c.columns.clone(),
        ref_table: fk.ref_table,
        ref_schema,
        ref_table_name,
        ref_cols: fk.ref_columns.clone(),
        ref_index: fk.ref_index,
        on_update: fk.on_update,
        on_delete: fk.on_delete,
        match_type: fk.match_type,
        deferrable: c.deferrable,
        initially_deferred: c.initially_deferred,
        validated: c.validated,
        delete_set_columns: fk.delete_set_columns.clone(),
        period: c.period,
    })
}

/// Bind stored text and rewrite its column references to table-row inputs.
fn bound_row_expr(se: &SessionEnv, stored: &StoredExpr, rel_oid: Oid) -> Result<BoundExpr> {
    columns_to_input_refs(bind_stored_text(se, stored, rel_oid)?)
}
