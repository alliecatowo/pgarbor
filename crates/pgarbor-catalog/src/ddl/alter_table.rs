//! ALTER TABLE column structure: ADD COLUMN, DROP COLUMN, RENAME COLUMN, ALTER COLUMN TYPE.
//! Lease CAT-14 (sonnet). PG sources: `commands/tablecmds.c` (`ATExecAddColumn`,
//! `ATExecDropColumn`, `renameatt`, `ATPrepAlterColumnType`/`ATExecAlterColumnType`,
//! `ATRewriteTables` decision in `ATRewriteCatalogs`), `catalog/heap.c` (`AddRelationNewConstraints`,
//! `RemoveAttrDefault`), `catalog/dependency.c` (column drops via `performDeletion`).
//!
//! All four require the relation to be owned by the current user (`require_owner`) and of an
//! acceptable kind; otherwise `errors::alter_action_not_supported("ADD COLUMN", "v", "views")`
//! (42809 `ALTER action ADD COLUMN cannot be performed on relation "v"` DETAIL `This operation is
//! not supported for views.`) - action words `ADD COLUMN`, `DROP COLUMN`, `ALTER COLUMN TYPE`;
//! RENAME COLUMN is allowed on tables, views, matviews and composite types (not indexes/sequences:
//! `"s" is not a table, view, materialized view, composite type, or foreign table`).
//! System catalogs: 42501 `permission denied: "pg_class" is a system catalog`.
//!
//! ## ADD COLUMN ([`CatalogTxn::add_column`])
//! Same column semantics as CREATE TABLE (collation, serial -> sequence + nextval default,
//! identity, generated, NOT NULL constraint `t_a_not_null`) with attnum = `next_attnum()`.
//! - existing name (visible columns) -> 42701 `column "a" of relation "t" already exists`, or NOTICE
//!   `column "a" of relation "t" already exists, skipping` + `Ok(None)` with `if_not_exists`;
//!   system-column names -> 42701 `column name "xmin" conflicts with a system column name`;
//!   > 1600 columns -> 54011 `tables can have at most 1600 columns`.
//! - Data consequences (existing rows):
//!   * constant/non-volatile default (`spec.fast_default = Some(text)`): stored in
//!     `Column::missing_value`; no follow-up (rows read the missing value).
//!   * default present but `default_is_volatile` (serial, `random()`, `nextval()`), identity, or
//!     STORED generated column: `FollowUp::RewriteTable{table}`.
//!   * `generated` VIRTUAL: nothing stored.
//!   * no default: existing rows read NULL; with NOT NULL queue `FollowUp::ValidateNotNull`
//!     (executor raises 23502 `column "a" of relation "t" contains null values` if rows exist).
//! - Records created sequences (`CreateSequenceState`) like CREATE TABLE.
//! - Returns the new attnum.
//!
//! ## DROP COLUMN ([`CatalogTxn::drop_column`])
//! - unknown column -> 42703 `column "x" of relation "t" does not exist` or NOTICE `... does not
//!   exist, skipping` + `Ok(false)` with `missing_ok`; system column -> 0A000 `errors::cannot_drop_system_column`.
//! - Dependency-driven through `drop_objects(&[ObjectAddress::column(table, attnum)], behavior)`:
//!   constraints and indexes involving the column (AUTO) vanish silently - also multi-column
//!   PRIMARY KEY/UNIQUE/CHECK (oracle) -; defaults, serial sequences (AUTO), identity sequences
//!   (INTERNAL) vanish; views, FKs from other tables, generated columns using it (NORMAL) block with
//!   2BP01 `cannot drop column a of table t because other objects depend on it` DETAIL
//!   `view v depends on column a of table t` ... HINT `Use DROP ... CASCADE ...` (RESTRICT) or are
//!   dropped with the CASCADE NOTICE (`drop cascades to view v`). Dropping the column of a rowtype used
//!   as column type elsewhere is the NORMAL dependency of that column on the type.
//! - Effect on the relation (done by `drop.rs` when the column address is executed; this function
//!   only validates and delegates): the `Column` is rewritten as dropped (`Column::dropped_name`,
//!   `type_id` oid 0 typmod -1, not_null false, default None, identity None, generated None,
//!   missing_value None). The slot stays so row tuples keep decoding.
//! - Dropping the last visible column is allowed (zero-column table).
//!
//! Composite types (`RelKind::CompositeType`, reached through ALTER TYPE ... ATTRIBUTE) are accepted by
//! all four functions; ALTER ATTRIBUTE TYPE refuses while a column stores the type and ADD/DROP ATTRIBUTE may queue
//! `FollowUp::ConformComposite` for each table column that stores the composite type (see `typedef.rs`).
//!
//! ## RENAME COLUMN ([`CatalogTxn::rename_column`])
//! - unknown -> 42703 `column "x" does not exist` (note: no `of relation` here, oracle);
//!   system column -> 0A000 `cannot rename system column "ctid"`; new name taken -> 42701
//!   `column "c" of relation "t" already exists`; renaming to the same name is a no-op error-free?
//!   (PG: 42701 as well - `column "a" of relation "t" already exists`).
//! - Stored text that mentions the column must change (CHECK bodies, defaults, generation
//!   expressions, index expressions/predicates, view queries, ...): collect every `StoredExpr`
//!   whose `depends_on` contains `ObjectAddress::column(table, attnum)` and replace it with
//!   `rewriter.rewrite(expr, &NameChange::Column{..}, env)`. Oracle: after `rename b to bb`,
//!   `pg_get_constraintdef` prints `CHECK ((bb <> ''::text))`, `pg_get_indexdef(ib)` prints `(bb)` -
//!   but the INDEX ATTRIBUTE NAME (`IndexKey::name`) stays `b`, as in PG.
//! - Renaming a column of a VIEW changes the view's output name: the view definition text must be
//!   re-deparsed too (` SELECT a AS aa,\n    bb AS b\n   FROM t;`): for views the dependency list of
//!   the VIEW's own query is not enough (the column is an output of the view, not a dependency), so
//!   views ALWAYS get `rewriter.rewrite(view.query, NameChange::Column{table: view, ...})`; views that
//!   SELECT FROM this view are rewritten through their `depends_on` as usual.
//! - Composite type attribute rename (`ALTER TYPE c RENAME ATTRIBUTE a TO b`) uses this function
//!   (`RelKind::CompositeType`); stored data of composite columns is positional so nothing else.
//!
//! ## ALTER COLUMN TYPE ([`CatalogTxn::alter_column_type`])
//! The binder has already decided what PG's `ATPrepAlterColumnType` decides: it resolved the
//! `USING` expression (or the implicit/assignment cast), checked coercibility (42804 `column "bb"
//! cannot be cast automatically to type integer` HINT `You might need to specify "USING bb::integer".`),
//! and whether the stored representation changes (`needs_rewrite`: int4 -> int8 yes; varchar(10) ->
//! varchar(20), varchar -> text, numeric precision widening no). The catalog:
//! - rejects system columns (`errors::cannot_alter_system_column`), dropped/unknown columns (42703);
//! - rejects columns used by views/matviews: 0A000 `errors::cannot_alter_type_used_by_view(view, col)`
//!   (any view/matview whose `depends_on` lists this column), by generated columns of the same table:
//!   0A000 `errors::cannot_alter_type_used_by_generated`, and by partition keys (later);
//! - re-derives index keys that are plain references to the column (`IndexKey::type_id`, `collation`,
//!   `opclass` = default btree opclass of the new type, 42704 `errors::no_default_opclass` if none);
//!   indexes with expression/predicate on the column: rebuilt when the collation of the column changes;
//! - re-validates FKs on both sides (referencing column type changed, or referenced column type
//!   changed): pair compatibility as in `add_constraint`, else 42804 `errors::fk_cannot_be_implemented`;
//!   `ForeignKey::*_eq_ops` recomputed or cleared;
//! - applies `new_default` (the binder re-coerced the default to the new type;
//!   `Some(Some(e))` replaces, `Some(None)` removes, `None` keeps) ;
//! - updates the column: `type_id`, `collation` (explicit or the new type's), `ndims`, clears
//!   `missing_value` when `needs_rewrite`; identity column: the identity sequence's `type_oid` and
//!   default bounds follow the column type (bounds that were the old type's defaults become the
//!   new type's defaults; custom bounds out of range -> 22023 `MAXVALUE (...) is out of range for
//!   sequence data type smallint`);
//! - queues `FollowUp::RewriteTable{table}` when `needs_rewrite` (indexes are rebuilt by the rewrite).
use std::collections::BTreeSet;

use super::common::{is_system_column_name, validate_column_specs, MAX_COLUMNS};
use super::spec::*;
use crate::env::CatalogEnv;
use crate::errors;
use crate::index_am;
use crate::model::*;
use crate::naming;
use crate::snapshot::ClassRef;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::cast::lookup::is_binary_coercible;
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::TypeId;

/// Plural kind word used in `This operation is not supported for <plural>.`
pub(crate) fn kind_plural(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table => "tables",
        RelKind::Index => "indexes",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::Sequence => "sequences",
        RelKind::View => "views",
        RelKind::MatView => "materialized views",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        RelKind::PartitionedTable => "partitioned tables",
        RelKind::Toast => "TOAST tables",
    }
}

/// Kinds on which ADD / DROP / ALTER TYPE of a column are allowed.
fn structure_alterable(kind: RelKind) -> bool {
    matches!(kind, RelKind::Table | RelKind::PartitionedTable | RelKind::CompositeType | RelKind::ForeignTable)
}

/// (min, max) of a sequence data type OID (smallint / integer / bigint).
fn seq_type_bounds(type_oid: Oid) -> Option<(i64, i64)> {
    match type_oid {
        21 => Some((i16::MIN as i64, i16::MAX as i64)),
        23 => Some((i32::MIN as i64, i32::MAX as i64)),
        20 => Some((i64::MIN, i64::MAX)),
        _ => None,
    }
}

fn seq_type_name(type_oid: Oid) -> &'static str {
    match type_oid {
        21 => "smallint",
        23 => "integer",
        _ => "bigint",
    }
}

/// New `(min, max)` of an identity sequence whose column type changes to `new_type` (PG
/// `init_params` handling of `AS type`: bounds equal to the old type's limits follow the new type,
/// custom bounds must fit it). Also re-checks MINVALUE < MAXVALUE and the START value.
fn retarget_sequence_bounds(seq: &Sequence, new_type: Oid) -> Result<(i64, i64)> {
    let (new_min, new_max) = seq_type_bounds(new_type).ok_or_else(errors::identity_bad_type)?;
    let (old_min, old_max) = seq_type_bounds(seq.type_oid).unwrap_or((i64::MIN, i64::MAX));
    let max = if seq.max == old_max { new_max } else { seq.max };
    let min = if seq.min == old_min { new_min } else { seq.min };
    let tname = seq_type_name(new_type);
    if max < new_min || max > new_max {
        return Err(errors::sequence_bound_out_of_range("MAXVALUE", max, tname));
    }
    if min < new_min || min > new_max {
        return Err(errors::sequence_bound_out_of_range("MINVALUE", min, tname));
    }
    if min >= max {
        return Err(errors::sequence_min_not_less_than_max(min, max));
    }
    if seq.start < min {
        return Err(errors::sequence_start_below_min(seq.start, min));
    }
    if seq.start > max {
        return Err(errors::sequence_start_above_max(seq.start, max));
    }
    Ok((min, max))
}

/// Foreign-key column pair compatibility (same rule family as `add_constraint`: identical types,
/// an `=` operator resolves for the pair, or an implicit cast fk -> pk exists).
fn fk_types_compatible(env: &CatalogEnv, fk: Oid, pk: Oid) -> bool {
    if fk == pk {
        return true;
    }
    if pgarbor_types::ops::resolve_builtin_operator(env, "=", Some(pk), fk).is_ok() {
        return true;
    }
    pgarbor_types::resolve::coerce::can_coerce_type(env, &[fk], &[pk], CastContext::Implicit).unwrap_or(false)
}

/// OID of the `=` operator for `(l, r)`, if one resolves.
fn eq_operator(env: &CatalogEnv, l: Oid, r: Oid) -> Option<Oid> {
    pgarbor_types::ops::resolve_builtin_operator(env, "=", Some(l), r).ok().map(|o| o.oid)
}

/// Re-deparse `expr` if it depends on the renamed column (or `force`).
fn rewrite_if(
    expr: &StoredExpr,
    force: bool,
    addr: &ObjectAddress,
    change: &NameChange,
    rewriter: &dyn ExprRewriter,
    env: &CatalogEnv,
) -> Result<Option<StoredExpr>> {
    if !force && !expr.depends_on.contains(addr) {
        return Ok(None);
    }
    let new = rewriter.rewrite(expr, change, env)?;
    Ok(if new != *expr { Some(new) } else { None })
}

/// "Is dropped" per attribute, in attnum order.
fn dropped_flags(rel: &Relation) -> Vec<bool> {
    let mut cols: Vec<_> = rel.columns.iter().filter(|c| c.attnum > 0).collect();
    cols.sort_by_key(|c| c.attnum);
    cols.iter().map(|c| c.dropped).collect()
}

/// New column definition passed to [`CatalogTxn::alter_column_type`].
pub struct AlterColumnTypeSpec {
    pub new_type: TypeId,
    pub new_collation: Option<Oid>,
    pub new_ndims: i32,
    pub new_default: Option<Option<StoredExpr>>,
    pub needs_rewrite: bool,
}

impl<'a> CatalogTxn<'a> {
    /// ALTER TABLE ALTER COLUMN TYPE (module docs).
    // CONTRACT
    pub fn alter_column_type(
        &mut self,
        table: Oid,
        column: &str,
        spec: AlterColumnTypeSpec,
    ) -> Result<()> {
        let AlterColumnTypeSpec { new_type, new_collation, new_ndims, new_default, needs_rewrite } = spec;
        let rel = self.alterable_relation(table, "ALTER COLUMN TYPE")?;
        let attnum = match rel.column_by_name(column) {
            Some(c) => c.attnum,
            None => {
                if rel.kind.has_system_columns() && is_system_column_name(column) {
                    return Err(errors::cannot_alter_system_column(column));
                }
                return Err(errors::column_of_relation_does_not_exist(column, &rel.name));
            }
        };
        if in_partition_key(&rel, attnum) {
            return Err(errors::column_in_partition_key("alter", column, &rel.name));
        }
        self.require_type_usage(new_type.oid)?;
        let old_col = rel.columns[(attnum - 1) as usize].clone();
        let addr = ObjectAddress::column(table, attnum);
        let snap = self.snapshot()?;
        let env = self.env()?;

        // Where nothing is stored PG looks for users of the row type before it looks at what reads the column;
        // a table with rows is checked when it is rewritten (PG `ATPrepAlterColumnType`).
        if (!rel.kind.has_storage() || old_col.generated == Some(GeneratedKind::Virtual))
            && let Some(refusal) = self.row_type_refusal(&rel)? {
                return Err(refusal);
            }
        // Views / matviews reading the column.
        for r in snap.user_relations() {
            if let Some(v) = &r.view
                && v.query.depends_on.contains(&addr) && !snap.dependency_removed(ObjectAddress::relation(r.oid), addr) {
                    let vname = env.qualified_class_name(r.oid)?;
                    return Err(errors::cannot_alter_type_used_by_view(&vname, column));
                }
        }
        self.check_column_free_of_triggers(table, attnum, column)?;
        self.check_column_free_of_policies(table, attnum, column)?;
        // Generated columns of the same table reading the column.
        for c in rel.columns.iter() {
            if c.dropped || c.attnum == attnum || c.generated.is_none() {
                continue;
            }
            if let Some(d) = &c.default
                && d.expr.depends_on.contains(&addr) {
                    return Err(errors::cannot_alter_type_used_by_generated(column, &c.name));
                }
        }


        self.refuse_column_relation_dependents(&addr)?;
        if old_col.type_id.oid != new_type.oid {
            self.record_lost_column(table, attnum)?;
        }

        // New type metadata.
        let info = env
            .type_info(new_type.oid)
            .ok_or_else(|| errors::cache_lookup_failed("type", new_type.oid))?;
        if info.typtype == b'p' {
            return Err(errors::column_has_pseudo_type(column, &info.name));
        }
        self.check_not_member_of_itself(&rel, new_type.oid)?;
        let collation = new_collation.unwrap_or(info.collation);

        // Identity sequence follows the column type.
        let mut seq_update: Option<(Oid, i64, i64)> = None;
        if let Some(idn) = &old_col.identity {
            if seq_type_bounds(new_type.oid).is_none() {
                return Err(errors::identity_bad_type());
            }
            if let Some(seq) = snap.sequence(idn.sequence) {
                let (min, max) = retarget_sequence_bounds(seq, new_type.oid)?;
                seq_update = Some((seq.oid, min, max));
            }
        }

        let fk_updates = alter_table_type::plan_fk_type_updates(&snap, &env, table, attnum, new_type)?;
        let target = alter_table_type::ColumnTypeTarget { rel: &rel, attnum, old_col: &old_col, new_type, collation };
        let index_plan = alter_table_type::plan_index_type_updates(&snap, &env, &target)?;

        // New default.
        let default_edit: Option<Option<ColumnDefault>> = match new_default {
            None => None,
            Some(None) => {
                if old_col.generated.is_some() {
                    return Err(PgError::internal("cannot remove the expression of a generated column"));
                }
                Some(None)
            }
            Some(Some(e)) => {
                let oid = match &old_col.default {
                    Some(d) => d.oid,
                    None => self.new_oid()?,
                };
                Some(Some(ColumnDefault { oid, expr: Self::bind_self_deps(&e, table) }))
            }
        };

        // ---- writes ----
        self.apply_index_type_updates(&target, needs_rewrite, index_plan)?;
        self.retype_exclusion_operators(table, attnum, new_type.oid)?;
        // PG adds each CHECK constraint on the column again, down the inheritance tree: what a child declares
        // itself and also inherits is merged into the parent's once more.
        for c in snap.constraints_of(table) {
            if c.kind == ConstraintKind::Check && c.columns.contains(&attnum) && c.is_local && c.inh_count > 0 {
                self.notice(PgError::notice(format!("merging constraint \"{}\" with inherited definition", c.name)));
            }
        }
        for (coid, pf, pp, ff) in fk_updates {
            self.update_constraint(coid, move |c| {
                if let Some(fk) = c.fk.as_mut() {
                    fk.pf_eq_ops = pf;
                    fk.pp_eq_ops = pp;
                    fk.ff_eq_ops = ff;
                }
                Ok(())
            })?;
        }
        if let Some((seq, min, max)) = seq_update {
            let t = new_type.oid;
            self.update_sequence(seq, move |s| {
                s.type_oid = t;
                s.min = min;
                s.max = max;
                Ok(())
            })?;
        }
        let idx = (attnum - 1) as usize;
        self.update_relation(table, move |r| {
            let c = r.columns.get_mut(idx).ok_or_else(|| PgError::internal("column vanished"))?;
            c.type_id = new_type;
            c.collation = collation;
            c.ndims = new_ndims;
            if needs_rewrite {
                c.missing_value = None;
            }
            if let Some(d) = default_edit {
                c.default = d;
            }
            Ok(())
        })?;
        self.renew_attribute_versions(table, attnum)?;
        self.stats_after_type_change(table, attnum, needs_rewrite)?;

        // Even a change that keeps the stored bytes counts, as in PostgreSQL.
        self.refuse_row_type_use(&rel)?;
        if rel.kind != RelKind::CompositeType && needs_rewrite && rel.kind.has_storage() {
            // The new TOAST relations take the names that follow the table's OID (PG `finish_heap_swap`).
            self.update_relation(table, |r| {
                if let Some(toast) = &mut r.toast {
                    (toast.name, toast.index_name) = (None, None);
                }
                Ok(())
            })?;
            self.follow_up(FollowUp::RewriteTable { table });
        }
        Ok(())
    }
}

/// Whether `rel` keys itself by its own row (`PARTITION BY LIST ((rel))`): its partition bounds are row literals
/// of its rowtype.
fn keys_by_own_row(rel: &Relation) -> bool {
    rel.rowtype != 0 && rel.partition_key.as_ref().is_some_and(|k| k.expr_types.iter().any(|t| t.oid == rel.rowtype))
}

/// Whether a column is a partition key column of `rel`, directly or inside a key expression.
pub fn in_partition_key(rel: &Relation, attnum: i16) -> bool {
    let addr = ObjectAddress::column(rel.oid, attnum);
    rel.partition_key
        .as_ref()
        .is_some_and(|pk| pk.columns.contains(&attnum) || pk.exprs.iter().any(|e| e.depends_on.contains(&addr)))
}

#[path = "alter_table_deps.rs"]
mod alter_table_deps;
#[path = "alter_table_ops.rs"]
mod alter_table_ops;
#[path = "alter_table_type.rs"]
mod alter_table_type;
#[cfg(test)]
#[path = "alter_table_tests.rs"]
mod tests;
