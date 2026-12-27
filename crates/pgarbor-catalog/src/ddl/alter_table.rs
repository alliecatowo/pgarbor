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

impl<'a> CatalogTxn<'a> {
    /// Ownership, system-catalog and relkind checks shared by ADD / DROP / ALTER TYPE (PG
    /// `RangeVarCallbackForAlterRelation` + `ATSimplePermissions`). Returns a copy of the relation.
    fn alterable_relation(&mut self, oid: Oid, action: &str) -> Result<Relation> {
        let snap = self.snapshot()?;
        match snap.class(oid) {
            None => Err(errors::cache_lookup_failed("relation", oid)),
            Some(ClassRef::Relation(_)) => {
                let rel = snap.relation(oid).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
                self.require_owner(&ObjectAddress::relation(oid))?;
                if !self.data.relations.contains_key(&oid) {
                    return Err(errors::system_catalog_permission(&rel.name));
                }
                if !structure_alterable(rel.kind) {
                    return Err(errors::alter_action_not_supported(action, &rel.name, kind_plural(rel.kind)));
                }
                Ok(rel)
            }
            Some(_) => {
                let (name, kind) = match snap.class_identity(oid) {
                    Some((_, n, k)) => (n.to_string(), k),
                    None => return Err(errors::cache_lookup_failed("relation", oid)),
                };
                self.require_owner(&ObjectAddress::relation(oid))?;
                Err(errors::alter_action_not_supported(action, &name, kind_plural(kind)))
            }
        }
    }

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

    /// The row type of `composite` and every type that holds values of it: arrays, domains, ranges,
    /// multiranges, composite types and the row types of tables and views.
    fn types_containing(&mut self, composite: &Relation) -> Result<BTreeSet<Oid>> {
        let snap = self.snapshot()?;
        let mut containing = BTreeSet::from([composite.rowtype]);
        if composite.array_type != 0 {
            containing.insert(composite.array_type);
        }
        loop {
            let before = containing.len();
            for ty in self.data().types.values() {
                let holds = match &ty.def {
                    TypeDef::Domain { base, .. } => containing.contains(&base.oid),
                    TypeDef::Range(range) => containing.contains(&range.subtype),
                    TypeDef::Multirange { range, .. } => containing.contains(range),
                    _ => false,
                };
                if holds {
                    containing.insert(ty.oid);
                    if ty.array_type != 0 {
                        containing.insert(ty.array_type);
                    }
                }
            }
            for r in snap.user_relations().filter(|r| r.rowtype != 0) {
                if r.visible_columns().any(|c| containing.contains(&c.type_id.oid)) {
                    containing.insert(r.rowtype);
                    if r.array_type != 0 {
                        containing.insert(r.array_type);
                    }
                }
            }
            if containing.len() == before {
                break;
            }
        }
        Ok(containing)
    }

    /// Every table column that stores values of `composite` (see [`Self::types_containing`]).
    fn columns_storing(&mut self, composite: &Relation) -> Result<Vec<(Oid, i16)>> {
        let containing = self.types_containing(composite)?;
        Ok(self
            .snapshot()?
            .user_relations()
            .filter(|r| matches!(r.kind, RelKind::Table | RelKind::PartitionedTable | RelKind::MatView))
            .flat_map(|r| r.visible_columns().filter(|c| containing.contains(&c.type_id.oid)).map(|c| (r.oid, c.attnum)))
            .collect())
    }

    /// The first column, `table.column`, whose stored values are or hold rows of `composite`; the columns of
    /// an index with key expressions count (PG `find_composite_type_dependencies`).
    fn row_type_use(&mut self, composite: &Relation) -> Result<Option<String>> {
        let name = |relation: &str, column: &str| format!("{relation}.{column}");
        if let Some(&(user, attnum)) = self.columns_storing(composite)?.first() {
            let table = self.data().relations.get(&user);
            let column = table.and_then(|t| t.column(attnum).map(|c| name(&t.name, &c.name)));
            return column.map(Some).ok_or_else(|| errors::cache_lookup_failed("relation", user));
        }
        let containing = self.types_containing(composite)?;
        Ok(self.data().indexes.values().find_map(|i| {
            let key = i.keys.iter().find(|k| k.expr.is_some() && containing.contains(&k.type_id.oid));
            key.map(|k| name(&i.name, &k.name))
        }))
    }

    /// A change of `composite` that rewrites its rows is refused while a column stores such rows, whether or
    /// not there are any. For a table PostgreSQL finds this out when it rewrites the table.
    pub(crate) fn refuse_row_type_use(&mut self, composite: &Relation) -> Result<()> {
        let Some(refusal) = self.row_type_refusal(composite)? else { return Ok(()) };
        if composite.kind == RelKind::CompositeType {
            return Err(refusal);
        }
        self.follow_up(FollowUp::Refuse(Box::new(refusal)));
        Ok(())
    }

    /// Why the rows of `composite` cannot change: a column stores them, or a stored expression over them was
    /// built for the present columns (18.7 `check_composite_type_dependency`).
    fn row_type_refusal(&mut self, composite: &Relation) -> Result<Option<PgError>> {
        let (name, is_type) = (&composite.name, composite.kind == RelKind::CompositeType);
        // 18.7 `find_composite_type_dependencies` names the kind of a foreign table.
        let table = match composite.kind {
            RelKind::ForeignTable => "foreign table",
            _ => "table",
        };
        if let Some(column) = self.row_type_use(composite)? {
            return Ok(Some(match is_type {
                true => errors::cannot_alter_type_column_uses_it(name, &column),
                false => errors::cannot_alter_table_column_uses_row_type(table, name, &column),
            }));
        }
        let Some(object) = self.row_type_expression_use(composite)? else { return Ok(None) };
        let message = match is_type {
            true => format!("cannot alter type \"{name}\" because {object} uses it"),
            false => format!("cannot alter {table} \"{name}\" because {object} uses its row type"),
        };
        Ok(Some(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message)))
    }

    /// The description of the first object with an expression that depends on a type that holds rows of
    /// `composite`. Column types are [`Self::row_type_use`]'s business; signatures of functions, operators and
    /// casts stay good, since they hold no values.
    fn row_type_expression_use(&mut self, composite: &Relation) -> Result<Option<String>> {
        // PG `check_composite_type_dependency`: a partition key of the table's own row is a dependency of the table.
        if keys_by_own_row(composite) {
            return Ok(Some(format!("table {}", composite.name)));
        }
        let containing = self.types_containing(composite)?;
        let env = self.env()?;
        let snapshot = env.snapshot();
        let graph = crate::depend::graph_for(&env)?;
        let uses = |expr: &StoredExpr, ty: Oid| expr.depends_on.contains(&ObjectAddress::type_(ty));
        for &ty in &containing {
            for edge in graph.dependents_of(&ObjectAddress::type_(ty)) {
                let dependent = edge.dependent;
                let mut rule = "";
                match dependent.class {
                    ObjClass::Relation if dependent.sub_id != 0 => continue,
                    ObjClass::Relation => match snapshot.relation(dependent.oid) {
                        // A typed table's columns follow the type, and so does a composite's row.
                        Some(r) if r.rowtype == ty || r.of_type == Some(ty) || r.kind == RelKind::CompositeType => continue,
                        Some(r) if matches!(r.kind, RelKind::View | RelKind::MatView) => rule = "rule _RETURN on ",
                        _ => {}
                    },
                    ObjClass::Proc => {
                        let found = snapshot.function(dependent.oid).is_some_and(|f| {
                            let defaults = f.args.iter().filter_map(|a| a.default.as_ref());
                            defaults.chain(f.sql_body.as_ref()).any(|e| uses(e, ty))
                        });
                        if !found {
                            continue;
                        }
                    }
                    // A type made of rows of `composite` is in `containing` itself; only its default counts.
                    ObjClass::Type => {
                        let found = snapshot.type_obj(dependent.oid).is_some_and(|t| match &t.def {
                            TypeDef::Domain { default: Some(default), .. } => uses(default, ty),
                            _ => false,
                        });
                        if !found {
                            continue;
                        }
                    }
                    // A constraint also depends on its domain; only its expression counts.
                    ObjClass::Constraint => {
                        let check = snapshot.constraint(dependent.oid).and_then(|c| c.check.as_ref());
                        if !check.is_some_and(|e| uses(e, ty)) {
                            continue;
                        }
                    }
                    ObjClass::Operator | ObjClass::Cast => continue,
                    _ => {}
                }
                if let Some(object) = crate::describe::describe(&env, &dependent)? {
                    return Ok(Some(format!("{rule}{object}")));
                }
            }
        }
        // PG `find_missing_composite_type_dependencies`: a partition key, or a statistics object, whose expression
        // yields one of these types is not in the dependency graph as a use of it.
        for &ty in &containing {
            let partitioned = snapshot.user_relations().filter(|r| {
                r.partition_key.as_ref().is_some_and(|k| k.expr_types.iter().any(|t| t.oid == ty))
            });
            if let Some(r) = partitioned.map(|r| r.oid).next() {
                if let Some(object) = crate::describe::describe(&env, &ObjectAddress::relation(r))? {
                    return Ok(Some(object));
                }
            }
            let statistic = self.data().statistics_objects().find(|s| s.expr_types.iter().any(|t| t.oid == ty));
            if let Some(s) = statistic {
                if let Some(object) = crate::describe::describe(&env, &ObjectAddress::new(ObjClass::Statistic, s.oid))? {
                    return Ok(Some(object));
                }
            }
        }
        Ok(None)
    }

    /// A relation other than an index or sequence that depends directly on `column` (a partition key reading a
    /// field of it). PG `RememberAllDependentForRebuilding` cannot rebuild such a relation, so it fails with an
    /// internal error rather than a refusal. Indexes are rebuilt and sequences do not care.
    fn refuse_column_relation_dependents(&mut self, column: &ObjectAddress) -> Result<()> {
        let env = self.env()?;
        let graph = crate::depend::graph_for(&env)?;
        let snapshot = env.snapshot();
        for edge in graph.dependents_of(column) {
            let dependent = edge.dependent;
            if dependent.class != ObjClass::Relation || dependent.sub_id != 0 {
                continue;
            }
            // Indexes and sequences are not relations of the snapshot's table map; only tables and views are.
            let Some(r) = snapshot.relation(dependent.oid) else { continue };
            if matches!(r.kind, RelKind::Index | RelKind::Sequence) {
                continue;
            }
            if let Some(object) = crate::describe::describe(&env, &dependent)? {
                return Err(PgError::internal(format!("unexpected object depending on column: {object}")));
            }
        }
        Ok(())
    }

    /// `ty`, the type of a column of `rel`, may not hold rows of `rel` (PG `CheckAttributeType`).
    fn check_not_member_of_itself(&mut self, rel: &Relation, ty: Oid) -> Result<()> {
        let containing = self.types_containing(rel)?;
        if rel.rowtype == 0 || !containing.contains(&ty) {
            return Ok(());
        }
        let name = pgarbor_types::names::display_name(&self.env()?, rel.rowtype);
        Err(PgError::new(
            SqlState::INVALID_TABLE_DEFINITION,
            format!("composite type {name} cannot be made a member of itself"),
        ))
    }

    /// A composite type, or a table's row type, gained or lost an attribute: rewrite the stored values that do not say with which
    /// attributes they were made, and the index entries, whose keys have a part for each attribute.
    pub(crate) fn queue_composite_conform(&mut self, before: &Relation) -> Result<()> {
        let old_dropped = dropped_flags(before);
        let new_dropped = match self.snapshot()?.relation(before.oid) {
            Some(after) => dropped_flags(after),
            None => return Err(PgError::internal(format!("composite type relation {} vanished", before.oid))),
        };
        let stored = self.columns_storing(before)?;
        // PostgreSQL compares an index entry with the attributes it lacks as NULLs; the keys here have a
        // part for each attribute, also those of values an expression made.
        let containing = self.types_containing(before)?;
        let made: BTreeSet<Oid> = self
            .data()
            .indexes
            .values()
            .filter(|i| i.keys.iter().any(|k| k.expr.is_some() && containing.contains(&k.type_id.oid)))
            .map(|i| i.table)
            .filter(|table| !stored.iter().any(|(t, _)| t == table))
            .collect();
        for table in made {
            self.follow_up(FollowUp::RebuildIndexes { table });
        }
        for (table, attnum) in stored {
            // Without a dropped attribute a short value is unambiguous: it lacks trailing attributes.
            if !new_dropped.contains(&true) && self.snapshot()?.indexes_of(table).is_empty() {
                continue;
            }
            // One statement can change the attributes more than once, and the values are rewritten after the
            // last change: from the layout they had before the first one.
            let queued = self.outcome.follow_ups.iter().position(|f| {
                matches!(f, FollowUp::ConformComposite { table: t, attnum: a, type_oid, .. }
                    if (*t, *a, *type_oid) == (table, attnum, before.rowtype))
            });
            let old_dropped = match queued.map(|i| self.outcome.follow_ups.remove(i)) {
                Some(FollowUp::ConformComposite { old_dropped: first, .. }) => first,
                _ => old_dropped.clone(),
            };
            self.follow_up(FollowUp::ConformComposite {
                table,
                attnum,
                type_oid: before.rowtype,
                old_dropped,
                new_dropped: new_dropped.clone(),
            });
        }
        Ok(())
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
        if !composite {
            if let Some(idn) = &column.identity {
                let t = idn.options.type_oid.unwrap_or(column.type_id.oid);
                if seq_type_bounds(column.type_id.oid).is_none() || seq_type_bounds(t).is_none() {
                    return Err(errors::identity_bad_type());
                }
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
                let seq = self.create_column_sequence(
                    rel.namespace,
                    &seq_name,
                    rel.owner,
                    rel.persistence,
                    kind.type_oid(),
                    &SequenceOptions::default(),
                    (table, attnum),
                    false,
                )?;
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
                let seq = self.create_column_sequence(
                    rel.namespace,
                    &seq_name,
                    rel.owner,
                    rel.persistence,
                    seq_type,
                    &idn.options,
                    (table, attnum),
                    true,
                )?;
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
        let before = self.env()?;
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
                if let Some(d) = &c.default {
                    if let Some(n) = rewrite_if(&d.expr, own, &addr, &change, rewriter, &env)? {
                        def_edits.push((i, n));
                    }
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
            if let Some(chk) = &c.check {
                if let Some(n) = rewrite_if(chk, c.table == rel, &addr, &change, rewriter, &env)? {
                    let mut nc = c.clone();
                    nc.check = Some(n);
                    puts.push(CatalogObject::Constraint(nc));
                }
            }
        }

        for ix in self.data.indexes.values() {
            let mut key_edits: Vec<(usize, StoredExpr)> = Vec::new();
            for (i, k) in ix.keys.iter().enumerate() {
                if let Some(e) = &k.expr {
                    if let Some(n) = rewrite_if(e, ix.table == rel, &addr, &change, rewriter, &env)? {
                        key_edits.push((i, n));
                    }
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
        let entry = super::index::entry_collation(&env, collation, key.opclass);
        if ix.method == IndexMethod::Btree && pos < ix.n_key_columns as usize {
            index_am::require_key_order(&env, entry, key.type_id)?;
            super::index::require_deterministic_pattern(&env, collation, key.opclass)?;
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

    /// ALTER TABLE ALTER COLUMN TYPE (module docs).
    // CONTRACT
    #[allow(clippy::too_many_arguments)]
    pub fn alter_column_type(
        &mut self,
        table: Oid,
        column: &str,
        new_type: TypeId,
        new_collation: Option<Oid>,
        new_ndims: i32,
        new_default: Option<Option<StoredExpr>>,
        needs_rewrite: bool,
    ) -> Result<()> {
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
        if !rel.kind.has_storage() || old_col.generated == Some(GeneratedKind::Virtual) {
            if let Some(refusal) = self.row_type_refusal(&rel)? {
                return Err(refusal);
            }
        }
        // Views / matviews reading the column.
        for r in snap.user_relations() {
            if let Some(v) = &r.view {
                if v.query.depends_on.contains(&addr) && !snap.dependency_removed(ObjectAddress::relation(r.oid), addr) {
                    let vname = env.qualified_class_name(r.oid)?;
                    return Err(errors::cannot_alter_type_used_by_view(&vname, column));
                }
            }
        }
        self.check_column_free_of_triggers(table, attnum, column)?;
        self.check_column_free_of_policies(table, attnum, column)?;
        // Generated columns of the same table reading the column.
        for c in rel.columns.iter() {
            if c.dropped || c.attnum == attnum || c.generated.is_none() {
                continue;
            }
            if let Some(d) = &c.default {
                if d.expr.depends_on.contains(&addr) {
                    return Err(errors::cannot_alter_type_used_by_generated(column, &c.name));
                }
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

        // Foreign keys on either side.
        let type_of = |r: Oid, a: i16| -> Option<Oid> {
            if r == table && a == attnum {
                return Some(new_type.oid);
            }
            snap.relation(r).and_then(|x| x.column(a)).map(|c| c.type_id.oid)
        };
        let col_name_of = |r: Oid, a: i16| -> String {
            snap.relation(r).and_then(|x| x.column(a)).map(|c| c.name.clone()).unwrap_or_default()
        };
        let mut fk_updates: Vec<(Oid, Vec<Oid>, Vec<Oid>, Vec<Oid>)> = Vec::new();
        for c in snap.constraints_of(table).into_iter().chain(snap.foreign_keys_referencing(table)) {
            let fk = match (&c.kind, &c.fk) {
                (ConstraintKind::ForeignKey, Some(fk)) => fk,
                _ => continue,
            };
            let touches_fk_side = c.table == table && c.columns.contains(&attnum);
            let touches_pk_side = fk.ref_table == table && fk.ref_columns.contains(&attnum);
            if !touches_fk_side && !touches_pk_side {
                continue;
            }
            if fk_updates.iter().any(|u| u.0 == c.oid) {
                continue;
            }
            let (mut pf, mut pp, mut ff) = (Vec::new(), Vec::new(), Vec::new());
            let mut all_ops = true;
            for (fa, pa) in c.columns.iter().zip(fk.ref_columns.iter()) {
                let ft = type_of(c.table, *fa).ok_or_else(|| errors::cache_lookup_failed("column", c.table))?;
                let pt = type_of(fk.ref_table, *pa).ok_or_else(|| errors::cache_lookup_failed("column", fk.ref_table))?;
                if !fk_types_compatible(&env, ft, pt) {
                    let fts = pgarbor_types::names::display_name(&env, ft);
                    let pts = pgarbor_types::names::display_name(&env, pt);
                    return Err(errors::fk_cannot_be_implemented(
                        &c.name,
                        &col_name_of(c.table, *fa),
                        &col_name_of(fk.ref_table, *pa),
                        &fts,
                        &pts,
                    ));
                }
                if c.period && pf.len() + 1 == c.columns.len() {
                    // The two sides have the same type, so `&&` is that of the referenced index.
                    let class = index_am::default_opclass(&env, pt, IndexMethod::Gist);
                    let class = class.ok_or_else(|| errors::no_default_opclass(&pt.to_string(), "gist"))?;
                    let overlaps = index_am::compare_operator(&env, class, index_am::Compare::Overlap)?;
                    for operators in [&mut pf, &mut pp, &mut ff] {
                        operators.push(overlaps);
                    }
                    continue;
                }
                match (eq_operator(&env, pt, ft), eq_operator(&env, pt, pt), eq_operator(&env, ft, ft)) {
                    (Some(a), Some(b), Some(d)) => {
                        pf.push(a);
                        pp.push(b);
                        ff.push(d);
                    }
                    _ => all_ops = false,
                }
            }
            if !all_ops {
                pf.clear();
                pp.clear();
                ff.clear();
            }
            fk_updates.push((c.oid, pf, pp, ff));
        }

        // Plain index keys on the column. Expression keys take their collations from the expression as it
        // binds to the altered table, which the caller does ([`Self::set_index_key_collation`]).
        let mut index_updates: Vec<(Oid, Vec<usize>, bool)> = Vec::new();
        for ix in snap.indexes_of(table) {
            let positions: Vec<usize> =
                ix.keys.iter().enumerate().filter(|(_, k)| k.column == Some(attnum)).map(|(i, _)| i).collect();
            // Another collation can change what an expression or predicate over the column says of a row,
            // even where the entries stay in the same order (`a = 'x'`).
            let reads = |e: &StoredExpr| e.depends_on.contains(&addr);
            let reevaluate = collation != old_col.collation
                && (ix.predicate.as_ref().is_some_and(reads)
                    || ix.keys.iter().any(|k| k.expr.as_ref().is_some_and(reads)));
            if !positions.is_empty() || reevaluate {
                index_updates.push((ix.oid, positions, reevaluate));
            }
        }
        // Each index is rebuilt for the new type, under its own access method (PG `ResolveOpClass`
        // over the definition `pg_get_indexdef` prints, which omits a default operator class).
        let tid = TypeId::new(new_type.oid, new_type.typmod);
        let mut new_opclasses: Vec<(Oid, usize, Oid)> = Vec::new();
        for (ix_oid, positions, ..) in &index_updates {
            let Some(ix) = snap.index(*ix_oid) else { continue };
            let constraint = ix.constraint.filter(|_| ix.exclusion).and_then(|c| snap.constraint(c));
            if constraint.is_some_and(|c| c.period) && positions.contains(&(usize::from(ix.n_key_columns) - 1)) {
                let base = env.type_info(pgarbor_types::registry::base_type(&env, new_type.oid));
                if !base.is_some_and(|t| t.is_range() || t.is_multirange()) {
                    return Err(PgError::new(
                        SqlState::DATATYPE_MISMATCH,
                        format!("column \"{}\" in WITHOUT OVERLAPS is not a range or multirange type", old_col.name),
                    ));
                }
            }
            for &p in positions.iter().filter(|p| **p < ix.n_key_columns as usize) {
                let Some(key) = ix.keys.get(p) else { continue };
                let was_default = Some(key.opclass) == index_am::default_opclass_of(&env, old_col.type_id.oid, ix.am_oid());
                let opclass = if was_default {
                    match index_am::default_opclass_of(&env, new_type.oid, ix.am_oid()) {
                        Some(o) => o,
                        None => {
                            let tn = pgarbor_types::names::display_name(&env, new_type.oid);
                            let am = env.access_method_display_name(ix.am_oid()).unwrap_or_default();
                            return Err(errors::no_default_opclass(&tn, &am));
                        }
                    }
                } else {
                    // A class that was named stays, if it takes the new type.
                    if let Some(class) = env.opclass_info(key.opclass) {
                        if !is_binary_coercible(&env, new_type.oid, class.input_type)? {
                            let tn = pgarbor_types::names::display_name(&env, new_type.oid);
                            return Err(PgError::new(
                                SqlState::DATATYPE_MISMATCH,
                                format!("operator class \"{}\" does not accept data type {tn}", class.name),
                            ));
                        }
                    }
                    key.opclass
                };
                if ix.method != IndexMethod::Btree {
                    index_am::require_key_rule(&env, opclass, tid)?;
                }
                new_opclasses.push((*ix_oid, p, opclass));
            }
        }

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
        for (ix_oid, positions, reevaluate) in index_updates {
            let classes: Vec<(usize, Oid)> =
                new_opclasses.iter().filter(|(i, _, _)| *i == ix_oid).map(|(_, p, o)| (*p, *o)).collect();
            let old_collation = old_col.collation;
            let orders: Vec<(Oid, Oid)> = match self.data.indexes.get(&ix_oid) {
                Some(ix) => ix.keys.iter().map(|k| (k.collation, k.opclass)).collect(),
                None => return Err(errors::cache_lookup_failed("index", ix_oid)),
            };
            let env = self.env()?;
            let declared: Vec<(Oid, Oid)> = orders
                .iter()
                .enumerate()
                .map(|(p, (own, opclass))| {
                    let follows = positions.contains(&p) && (*own == old_collation || collation == 0);
                    let own = if follows { collation } else { *own };
                    (own, classes.iter().find(|(at, _)| *at == p).map_or(*opclass, |(_, o)| *o))
                })
                .collect();
            let entry_collations: Vec<Oid> =
                declared.iter().map(|&(own, opclass)| super::index::entry_collation(&env, own, opclass)).collect();
            if let Some(ix) = self.data.indexes.get(&ix_oid).filter(|ix| ix.method == IndexMethod::Btree) {
                for &p in positions.iter().filter(|p| **p < ix.n_key_columns as usize) {
                    if let Some(entry) = entry_collations.get(p) {
                        index_am::require_key_order(&env, *entry, tid)?;
                    }
                    if let Some(&(own, opclass)) = declared.get(p) {
                        super::index::require_deterministic_pattern(&env, own, opclass)?;
                    }
                }
            }
            // The entries are no longer right or in order: write them again (a rewrite does it anyway).
            let stale = |ix: &Index| ix.keys.iter().zip(&entry_collations).any(|(k, c)| k.entry_collation != *c);
            let rebuild_oid = self
                .data
                .indexes
                .get(&ix_oid)
                .is_some_and(|ix| rel.kind == RelKind::PartitionedTable || ix.parent != 0);
            if !rebuild_oid
                && !needs_rewrite
                && rel.kind.has_storage()
                && self.data.indexes.get(&ix_oid).is_some_and(|ix| reevaluate || stale(ix))
            {
                self.follow_up(FollowUp::DropRelationData { relation: ix_oid });
                self.follow_up(FollowUp::BuildIndex { index: ix_oid, table });
            }
            self.update_index(ix_oid, move |ix| {
                for (k, c) in ix.keys.iter_mut().zip(&entry_collations) {
                    k.entry_collation = *c;
                }
                for p in positions {
                    if let Some(k) = ix.keys.get_mut(p) {
                        k.type_id = tid;
                        // A key written with its own COLLATE keeps it.
                        if k.collation == old_collation || collation == 0 {
                            k.collation = collation;
                        }
                        if let Some((_, o)) = classes.iter().find(|(at, _)| *at == p) {
                            k.opclass = *o;
                        }
                    }
                }
                Ok(())
            })?;
            if rebuild_oid {
                self.recreate_partition_index_oid(table, ix_oid, rel.kind.has_storage(), needs_rewrite)?;
            }
        }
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

    /// Recreate a partitioned index or child partition index (and its owning constraint, if any)
    /// under fresh OIDs during `ALTER COLUMN TYPE`, matching PG `ATPostAlterTypeCleanup`.
    /// Local/parent comments (`parent == 0`) are preserved; child partition comments (`parent != 0`)
    /// are cleared.
    fn recreate_partition_index_oid(
        &mut self,
        table: Oid,
        old_ix: Oid,
        has_storage: bool,
        needs_rewrite: bool,
    ) -> Result<()> {
        let Some(src_ix) = self.data.indexes.get(&old_ix).cloned() else {
            return Err(errors::cache_lookup_failed("index", old_ix));
        };
        let new_ix = self.new_oid()?;
        let old_con = src_ix.constraint;
        let new_con = match old_con {
            Some(_) => Some(self.new_oid()?),
            None => None,
        };
        let ix_class = ObjClass::Relation.classid();
        let con_class = ObjClass::Constraint.classid();

        let ix_comments: Vec<(DescriptionKey, String)> = self
            .data
            .descriptions
            .iter()
            .filter(|(k, _)| k.classoid == ix_class && k.objoid == old_ix)
            .map(|(k, text)| (*k, text.clone()))
            .collect();
        for (key, _) in &ix_comments {
            self.set_description(*key, None)?;
        }
        if src_ix.parent == 0 {
            for (key, text) in ix_comments {
                self.set_description(DescriptionKey { objoid: new_ix, ..key }, Some(&text))?;
            }
        }

        let new_index = Index {
            oid: new_ix,
            constraint: new_con,
            filenode: 0,
            ..src_ix.clone()
        };
        self.remove(ObjKind::Index, old_ix)?;
        self.put(CatalogObject::Index(new_index))?;

        // Repoint child partition indexes and REINDEX followers.
        let child_ixs: Vec<Index> = self
            .data
            .indexes
            .values()
            .filter(|i| i.parent == old_ix || i.checked_with == old_ix)
            .cloned()
            .collect();
        for mut ci in child_ixs {
            if ci.parent == old_ix {
                ci.parent = new_ix;
            }
            if ci.checked_with == old_ix {
                ci.checked_with = new_ix;
            }
            self.put(CatalogObject::Index(ci))?;
        }

        // Repoint constraints referencing old_ix (and recreate owning constraint if present).
        let ref_cons: Vec<Oid> = self
            .data
            .constraints
            .values()
            .filter(|c| c.index == old_ix || c.fk.as_ref().is_some_and(|fk| fk.ref_index == old_ix))
            .map(|c| c.oid)
            .collect();
        for coid in ref_cons {
            if Some(coid) == old_con {
                continue;
            }
            self.update_constraint(coid, |c| {
                if c.index == old_ix {
                    c.index = new_ix;
                }
                if let Some(fk) = c.fk.as_mut().filter(|fk| fk.ref_index == old_ix) {
                    fk.ref_index = new_ix;
                }
                Ok(())
            })?;
        }
        self.replace_dependent(&ObjectAddress::relation(old_ix), &ObjectAddress::relation(new_ix))?;

        if let (Some(old_c), Some(new_c)) = (old_con, new_con) {
            if let Some(src_c) = self.data.constraints.get(&old_c).cloned() {
                let con_comments: Vec<(DescriptionKey, String)> = self
                    .data
                    .descriptions
                    .iter()
                    .filter(|(k, _)| k.classoid == con_class && k.objoid == old_c)
                    .map(|(k, text)| (*k, text.clone()))
                    .collect();
                for (key, _) in &con_comments {
                    self.set_description(*key, None)?;
                }
                if src_c.parent == 0 {
                    for (key, text) in con_comments {
                        self.set_description(DescriptionKey { objoid: new_c, ..key }, Some(&text))?;
                    }
                }
                let new_constraint = Constraint {
                    oid: new_c,
                    index: new_ix,
                    ..src_c
                };
                self.remove(ObjKind::Constraint, old_c)?;
                self.put(CatalogObject::Constraint(new_constraint))?;

                let child_cons: Vec<Oid> = self
                    .data
                    .constraints
                    .values()
                    .filter(|c| c.parent == old_c)
                    .map(|c| c.oid)
                    .collect();
                for coid in child_cons {
                    self.update_constraint(coid, |c| {
                        c.parent = new_c;
                        Ok(())
                    })?;
                }
                self.replace_dependent(&ObjectAddress::constraint(old_c), &ObjectAddress::constraint(new_c))?;
            }
        }

        if self.data.stats.contains_key(&table) {
            self.update_stats(table, |s| {
                for ix_stat in &mut s.indexes {
                    if ix_stat.index == old_ix {
                        ix_stat.index = new_ix;
                    }
                }
            })?;
        }

        if has_storage {
            self.follow_up(FollowUp::DropRelationData { relation: old_ix });
            if !needs_rewrite {
                self.follow_up(FollowUp::BuildIndex { index: new_ix, table });
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtin::{BOOTSTRAP_SUPERUSER, PUBLIC_NAMESPACE};
    use crate::testing;
    use pgarbor_common::MemKv;

    fn create(kv: &mut MemKv, env: &CatalogEnv, name: &str, cols: Vec<ColumnSpec>) -> Result<(Oid, CatalogEnv)> {
        let spec = CreateTableSpec {
            namespace: PUBLIC_NAMESPACE,
            name: name.to_string(),
            owner: BOOTSTRAP_SUPERUSER,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: cols,
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let mut oid = 0;
        let (_, env) = testing::run(kv, env, |t| {
            oid = t.create_table(&spec)?.map(|c| c.table).unwrap_or(0);
            Ok(())
        })?;
        Ok((oid, env))
    }

    #[test]
    fn sequence_bounds_follow_type() {
        let seq = Sequence {
            oid: 1,
            name: "s".into(),
            namespace: PUBLIC_NAMESPACE,
            owner: BOOTSTRAP_SUPERUSER,
            persistence: Persistence::Permanent,
            type_oid: 23,
            start: 1,
            increment: 1,
            min: 1,
            max: i32::MAX as i64,
            cache: 1,
            cycle: false,
            owned_by: None,
            identity: true,
            acl: None,
        };
        assert_eq!(retarget_sequence_bounds(&seq, 20).unwrap(), (1, i64::MAX));
        let mut custom = seq.clone();
        custom.max = 100_000;
        let e = retarget_sequence_bounds(&custom, 21).unwrap_err();
        assert_eq!(e.sqlstate.code(), "22023");
        assert_eq!(e.message, "MAXVALUE (100000) is out of range for sequence data type smallint");
        assert!(retarget_sequence_bounds(&seq, 25).is_err());
    }

    #[test]
    fn plural_words() {
        assert_eq!(kind_plural(RelKind::View), "views");
        assert_eq!(kind_plural(RelKind::MatView), "materialized views");
        assert!(!structure_alterable(RelKind::View));
        assert!(structure_alterable(RelKind::CompositeType));
    }

    #[test]
    fn add_column_fast_default_and_volatile() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (t, env) = create(&mut kv, &env, "t", vec![ColumnSpec::new("a", TypeId::INT4)])?;

        let mut c = ColumnSpec::new("b", TypeId::INT4);
        c.default = Some(StoredExpr::new("5"));
        c.fast_default = Some("5".into());
        let (res, env) = testing::run(&mut kv, &env, |x| {
            assert_eq!(x.add_column(t, &c, false)?, Some(2));
            Ok(())
        })?;
        assert!(res.outcome.follow_ups.iter().all(|f| !matches!(f, FollowUp::RewriteTable { .. })));
        let col = res.snapshot.relation(t).unwrap().column(2).unwrap().clone();
        assert_eq!(col.missing_value.as_deref(), Some("5"));

        let mut v = ColumnSpec::new("c", TypeId::FLOAT8);
        v.default = Some(StoredExpr::new("random()"));
        v.default_is_volatile = true;
        let (res, env) = testing::run(&mut kv, &env, |x| x.add_column(t, &v, false).map(|_| ()))?;
        assert!(res.outcome.follow_ups.contains(&FollowUp::RewriteTable { table: t }));

        // Duplicate name.
        let dup = ColumnSpec::new("a", TypeId::INT4);
        let err = testing::run(&mut kv, &env, |x| x.add_column(t, &dup, false).map(|_| ())).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42701");
        assert_eq!(err.message, "column \"a\" of relation \"t\" already exists");
        let (res, _) = testing::run(&mut kv, &env, |x| {
            assert_eq!(x.add_column(t, &dup, true)?, None);
            Ok(())
        })?;
        assert_eq!(res.outcome.notices.len(), 1);
        Ok(())
    }

    #[test]
    fn drop_and_rename_column() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (t, env) = create(
            &mut kv,
            &env,
            "t",
            vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::TEXT)],
        )?;
        let (res, env) = testing::run(&mut kv, &env, |x| x.rename_column(t, "b", "bb", &NoRewrite))?;
        assert_eq!(res.snapshot.relation(t).unwrap().column(2).unwrap().name, "bb");

        let err = testing::run(&mut kv, &env, |x| x.rename_column(t, "ctid", "z", &NoRewrite)).unwrap_err();
        assert_eq!(err.message, "cannot rename system column \"ctid\"");
        let err = testing::run(&mut kv, &env, |x| x.rename_column(t, "nope", "z", &NoRewrite)).unwrap_err();
        assert_eq!(err.message, "column \"nope\" does not exist");
        let err = testing::run(&mut kv, &env, |x| x.rename_column(t, "a", "bb", &NoRewrite)).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42701");

        let (res, env) = testing::run(&mut kv, &env, |x| {
            assert!(x.drop_column(t, "a", DropBehavior::Restrict, false)?);
            Ok(())
        })?;
        let c = res.snapshot.relation(t).unwrap().column(1).unwrap().clone();
        assert!(c.dropped);
        assert_eq!(c.name, Column::dropped_name(1));
        assert_eq!(c.type_id.oid, 0);
        let (res, _) = testing::run(&mut kv, &env, |x| {
            assert!(!x.drop_column(t, "a", DropBehavior::Restrict, true)?);
            Ok(())
        })?;
        assert_eq!(res.outcome.notices.len(), 1);
        Ok(())
    }

    #[test]
    fn alter_type_int4_to_int8() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (t, env) = create(&mut kv, &env, "t", vec![ColumnSpec::new("a", TypeId::INT4)])?;
        let (res, env) = testing::run(&mut kv, &env, |x| x.alter_column_type(t, "a", TypeId::INT8, None, 0, None, true))?;
        assert_eq!(res.snapshot.relation(t).unwrap().column(1).unwrap().type_id, TypeId::INT8);
        assert!(res.outcome.follow_ups.contains(&FollowUp::RewriteTable { table: t }));
        let err = testing::run(&mut kv, &env, |x| x.alter_column_type(t, "xmin", TypeId::INT8, None, 0, None, true))
            .unwrap_err();
        assert_eq!(err.message, "cannot alter system column \"xmin\"");
        Ok(())
    }
}
