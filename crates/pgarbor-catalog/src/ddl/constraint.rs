//! Table constraints: ADD / DROP / RENAME / VALIDATE / ALTER CONSTRAINT, NOT NULL constraints and
//! referenced-key lookup. Lease CAT-12 (sonnet). PG sources: `commands/tablecmds.c`
//! (`ATExecAddConstraint`, `ATAddCheckNNConstraint`, `ATAddForeignKeyConstraint`,
//! `ATExecDropConstraint`, `ATExecValidateConstraint`, `ATExecAlterConstraint`,
//! `transformIndexConstraint` in parse_utilcmd.c, `ChooseConstraintName` in pg_constraint.c),
//! `catalog/heap.c` (`StoreRelCheck`, `AddRelationNotNullConstraints`), `catalog/index.c`
//! (`index_constraint_create`), `catalog/pg_constraint.c` (`CreateConstraintEntry`).
//!
//! ## What each constraint kind creates
//! | spec kind | objects written |
//! |---|---|
//! | PrimaryKey | NOT NULL constraints for key columns lacking one (`t_id_not_null`), `Index{primary, unique}` named `t_pkey` (or the constraint name), `Constraint{kind PrimaryKey, columns = key attnums, index}` named `t_pkey`; sets `Column::not_null` |
//! | Unique | `Index{unique}` + `Constraint{Unique}` named `t_a_b_key` |
//! | Check | `Constraint{Check, check: StoredExpr, columns = referenced attnums}` named `t_<col>_check` for one distinct referenced column, otherwise `t_check` |
//! | NotNull | `Constraint{NotNull, columns=[attnum]}` named `t_a_not_null`; sets `Column::not_null` |
//! | ForeignKey | `Constraint{ForeignKey, columns, fk: ForeignKey{ref_table, ref_columns, ref_index, actions, match}}` named `t_a_fkey` |
//! | Exclusion | `Err(PgError::unimplemented("CAT-12", "EXCLUDE constraints"))` |
//! The constraint's `namespace` is the table's. Names: `naming::choose_constraint_name` for
//! automatic ones, checked against ALL constraints of the namespace (PG's pg_constraint unique
//! index is (conrelid, contypid, conname) for table constraints, but ChooseConstraintName avoids
//! clashes namespace-wide). Explicit name clash on the same table -> 42710 `constraint "c" for
//! relation "t" already exists` (`errors::constraint_already_exists`) - EXCEPT inside CREATE TABLE
//! where two CHECKs with one name give `check constraint "c" already exists`. An explicit
//! PK/UNIQUE constraint name that equals an existing RELATION name in the namespace (its index
//! would clash) -> 42P07 `relation "x" already exists`.
//!
//! ## Validation rules (oracle-verified messages)
//! - key columns must exist: 42703 `column "nosuch" named in key does not exist`;
//!   duplicated key column: 42701 `column "a" appears twice in unique constraint` /
//!   `primary key constraint`.
//! - second PRIMARY KEY: 42P16 `multiple primary keys for table "t" are not allowed`.
//! - NOT NULL on a view/index/... is rejected earlier by the table-kind check
//!   (`errors::alter_action_not_supported`).
//! - **Foreign keys** (`ATAddForeignKeyConstraint`):
//!   referencing and referenced column COUNTS must match: 42830 `number of referencing and
//!   referenced columns for foreign key disagree`; > 32 columns: 54011 `cannot have more than 32
//!   keys in a foreign key`; referenced column duplicates: 42701 `foreign key referenced-columns
//!   list must not contain duplicates`; empty `ref_columns` -> the referenced table's PRIMARY KEY
//!   columns, else 42704 `there is no primary key for referenced table "t"`; the referenced
//!   columns must be exactly (as a set, any order) the key of a non-partial, non-expression UNIQUE
//!   index (`find_referenced_index`), else 42830 `there is no unique constraint matching given keys
//!   for referenced table "t"`. Column type compatibility per pair: identical types, or an `=`
//!   operator resolves for (fk type, pk type) (`pgarbor_types::ops`), or an implicit cast exists;
//!   otherwise 42804 `foreign key constraint "f_x_fkey" cannot be implemented` DETAIL `Key columns
//!   "x" of the referencing table and "a" of the referenced table are of incompatible types: text and integer.`
//!   (`errors::fk_cannot_be_implemented`, types via `pgarbor_types::names::format_type`).
//!   MATCH PARTIAL -> 0A000 `MATCH PARTIAL not yet implemented`. `SET NULL/DEFAULT (cols)` columns
//!   must be among the FK columns (42P10 `column "x" referenced in ON DELETE SET action must be part
//!   of foreign key`). Referenced table must be a table (42809 `referenced relation "v" is not a
//!   table`). Privilege: REFERENCES on the referenced table (owner check suffices in v1).
//!   `ForeignKey::pf_eq_ops/pp_eq_ops/ff_eq_ops`: fill with the `=` operator OIDs when found, else leave empty.
//! - CHECK: `columns` from the spec; `enforced = false` (`NOT ENFORCED`) allowed for CHECK and FK.
//! - `not_valid` is only grammatical for CHECK and FOREIGN KEY (the parser rejects it elsewhere);
//!   on any other kind return `PgError::syntax("NOT VALID is only supported for CHECK and FOREIGN KEY constraints", None)`.
//!
//! ## Follow-ups for ALTER TABLE ADD (`creating = false`)
//! A new index -> `FollowUp::BuildIndex`; NOT NULL / PRIMARY KEY columns -> `ValidateNotNull` per
//! newly NOT NULL column; CHECK (validated) -> `ValidateCheck`; FK (validated) ->
//! `ValidateForeignKey`. `NOT VALID` constraints get `validated = false` and no validation
//! follow-up (VALIDATE CONSTRAINT queues it later). For `add_constraints_to_new_table` (empty
//! table) none are queued.
use super::common::SYSTEM_COLUMNS;
use super::spec::*;
use crate::builtin;
use crate::data::CatalogData;
use crate::env::CatalogEnv;
use crate::index_am;
use crate::errors;
use crate::model::*;
use crate::naming::{self, IndexKeySource};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::ops::{self, OperCandidate};
use pgarbor_types::catalog_data::{builtin_operator, CastContext};
use pgarbor_types::{names, oids, registry, TypeEnv};

/// PG `INDEX_MAX_KEYS`.
const INDEX_MAX_KEYS: usize = 32;

/// Plural relation-kind word of PG's `alter_table_type_to_string` / `errdetail_relkind_not_supported`.
fn kind_plural(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table => "tables",
        RelKind::Index => "indexes",
        RelKind::Sequence => "sequences",
        RelKind::View => "views",
        RelKind::MatView => "materialized views",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        RelKind::PartitionedTable => "partitioned tables",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::Toast => "TOAST tables",
    }
}

/// 54011 `cannot have more than 32 keys in a foreign key`.
struct ExclusionParams<'a> {
    method: IndexMethod,
    user_am: Oid,
    keys: &'a [IndexKeySpec],
    operators: &'a [Oid],
    include: &'a [String],
    predicate: Option<&'a StoredExpr>,
}

/// The operator of an exclusion element must be commutative and searchable by the key's index.
pub(super) fn check_exclusion_operator(env: &CatalogEnv, opclass: Oid, operator: Oid) -> Result<()> {
    let op = env.operator_info(operator).ok_or_else(|| errors::cache_lookup_failed("operator", operator))?;
    let type_name = |oid: Oid| env.type_info(oid).map(|t| t.name.to_string()).unwrap_or_else(|| oid.to_string());
    let signature = format!("{}({},{})", op.name, type_name(op.left), type_name(op.right));
    if op.commutator != operator {
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("operator {signature} is not commutative"))
            .with_detail("Only commutative operators can be used in exclusion constraints."));
    }
    if index_am::search_strategy(env, opclass, operator).is_none() {
        let family = index_am::opclass_family(env, opclass)
            .and_then(|f| env.opfamily_info(f))
            .map_or_else(|| "?".to_string(), |f| f.name);
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("operator {signature} is not a member of operator family \"{family}\""),
        )
        .with_detail("The exclusion operator must be related to the index operator class for the constraint."));
    }
    Ok(())
}

fn too_many_fk_keys() -> PgError {
    PgError::new(SqlState(*b"54011"), "cannot have more than 32 keys in a foreign key")
}

/// 42703 `column "x" referenced in foreign key constraint does not exist`.
fn fk_column_missing(col: &str) -> PgError {
    PgError::new(
        SqlState::UNDEFINED_COLUMN,
        format!("column \"{col}\" referenced in foreign key constraint does not exist"),
    )
}

/// Name of a system column by attnum (for error messages).
fn system_column_name(attnum: i16) -> &'static str {
    SYSTEM_COLUMNS.iter().find(|(_, a)| *a == attnum).map(|(n, _)| *n).unwrap_or("?")
}

/// Input type of a builtin operator class (`pg_opclass.opcintype`).
fn opclass_intype(opclass: Oid) -> Option<Oid> {
    let key = opclass.to_string();
    crate::builtin::OPCLASSES
        .rows
        .iter()
        .find(|r| r.first().copied().flatten() == Some(key.as_str()))
        .and_then(|r| r.get(6).copied().flatten())
        .and_then(|s| s.parse::<Oid>().ok())
}

/// Operator class input types that stand for a whole family of concrete types.
fn is_pseudo_opcintype(t: Oid) -> bool {
    t == 0
        || matches!(
            t,
            oids::ANYARRAY
                | oids::ANYENUM
                | oids::ANYRANGE
                | oids::ANYMULTIRANGE
                | oids::ANYELEMENT
                | oids::ANYNONARRAY
                | oids::RECORD
        )
}

/// The `=` operator taking exactly (`l`, `r`), if any.
fn eq_operator(env: &dyn TypeEnv, cands: &[OperCandidate], l: Oid, r: Oid) -> Option<Oid> {
    let res = ops::resolve_operator(env, "=", Some(l), r, cands).ok()?;
    if res.left == Some(l) && res.right == r {
        Some(res.oid)
    } else {
        None
    }
}

/// The `&&` for the `PERIOD` column `attnum` of the referenced index, from its operator class.
fn period_operator(env: &CatalogEnv, index: Option<&Index>, attnum: i16) -> Result<Oid> {
    let index = index.ok_or_else(|| PgError::internal("foreign key without a referenced index"))?;
    let key = index
        .key_columns()
        .iter()
        .find(|k| k.column == Some(attnum))
        .ok_or_else(|| PgError::internal(format!("index \"{}\" does not have the referenced column", index.name)))?;
    if index.method == IndexMethod::Gist {
        return index_am::compare_operator(env, key.opclass, index_am::Compare::Overlap);
    }
    let family = index_am::opclass_family(env, key.opclass).and_then(|f| env.opfamily_info(f)).map(|f| f.name);
    let method = env.access_method_display_name(index.am_oid()).unwrap_or_default();
    Err(PgError::new(SqlState::UNDEFINED_OBJECT, "could not identify an overlaps operator for foreign key").with_detail(format!(
        "Could not translate compare type 7 for operator family \"{}\" of access method \"{method}\".",
        family.unwrap_or_default()
    )))
}

/// `from` converts to `to` implicitly (identical, binary-coercible or an implicit cast).
fn implicit_ok(env: &dyn TypeEnv, from: Oid, to: Oid) -> bool {
    from == to || matches!(pgarbor_types::cast::find_cast(env, from, to, CastContext::Implicit), Ok(Some(_)))
}

/// PG `transformFkeyCheckAttrs` index search: the UNIQUE/PRIMARY btree index of `ref_table` whose
/// key column set equals `attnums` (non-partial, no expression keys, valid, immediate). PG walks the
/// index list in OID order and takes the first match, primary or not. With `period`, any index of an
/// exclusion constraint whose last key is the last column.
fn find_unique_index(data: &CatalogData, ref_table: Oid, attnums: &[i16], require_immediate: bool, period: bool) -> Option<Oid> {
    let mut want: Vec<i16> = attnums.to_vec();
    want.sort_unstable();
    want.dedup();
    if want.len() != attnums.len() || want.is_empty() {
        return None;
    }
    let mut best: Option<Oid> = None;
    for idx in data.indexes.values() {
        let enforces = if period { idx.exclusion } else { idx.unique };
        if idx.table != ref_table || !enforces || !idx.valid || (require_immediate && !idx.immediate) || idx.predicate.is_some() {
            continue;
        }
        let keys = idx.key_columns();
        if keys.len() != want.len() {
            continue;
        }
        let mut cols: Vec<i16> = Vec::with_capacity(keys.len());
        let mut plain = true;
        for k in keys {
            match k.column {
                Some(c) if k.expr.is_none() => cols.push(c),
                _ => {
                    plain = false;
                    break;
                }
            }
        }
        if !plain || (period && cols.last() != attnums.last()) {
            continue;
        }
        cols.sort_unstable();
        if cols != want {
            continue;
        }
        if best.is_none_or(|b| idx.oid < b) {
            best = Some(idx.oid);
        }
    }
    best
}

/// Does `acl` (None = owner-only default) grant `bit` to `user` or PUBLIC directly?
fn acl_grants(acl: &Option<Acl>, user: Oid, bit: u32) -> bool {
    match acl {
        Some(items) => items.iter().any(|i| (i.grantee == user || i.grantee == 0) && i.privileges & bit != 0),
        None => false,
    }
}

/// The CHECK constraint [`CatalogTxn::merge_with_existing_check`] merges into an existing one.
pub(crate) struct NewCheck<'a> {
    /// Its expression, over the columns of the relation.
    pub sql: &'a str,
    /// Declared on the relation itself, not inherited.
    pub local: bool,
    pub enforced: bool,
    pub validated: bool,
    pub no_inherit: bool,
}

/// The parts of a FOREIGN KEY spec.
struct FkParams<'a> {
    columns: &'a [String],
    ref_table: Oid,
    ref_columns: &'a [String],
    on_update: FkAction,
    on_delete: FkAction,
    match_type: FkMatch,
    delete_set_columns: &'a [String],
}

impl<'a> CatalogTxn<'a> {
    /// The operators of exclusion constraints keyed on a column that now has type `type_oid`. PostgreSQL
    /// makes the constraint again from its definition, so the operator name is looked up for the new type.
    pub(super) fn retype_exclusion_operators(&mut self, table: Oid, attnum: i16, type_oid: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let env = self.env()?;
        for con in snap.constraints_of(table) {
            // Keys WITHOUT OVERLAPS have operators like exclusion constraints.
            let temporal_key = con.period && matches!(con.kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique);
            if !(con.kind == ConstraintKind::Exclusion || temporal_key) || !con.columns.contains(&attnum) {
                continue;
            }
            let index = snap.index(con.index).ok_or_else(|| errors::cache_lookup_failed("index", con.index))?;
            let mut operators = con.exclusion_ops.clone();
            for ((column, op), key) in con.columns.iter().zip(operators.iter_mut()).zip(index.key_columns()) {
                if *column != attnum {
                    continue;
                }
                let old = env.operator_info(*op).ok_or_else(|| errors::cache_lookup_failed("operator", *op))?;
                // PostgreSQL rebuilds the constraint from deparsed text, which names an operator by
                // search path when it is visible and by `OPERATOR(schema.op)` otherwise.
                let candidates = if env.operator_is_visible(*op) {
                    env.operator_candidates(None, &old.name)?
                } else {
                    let schema = snap.namespace(old.namespace).ok_or_else(|| errors::cache_lookup_failed("schema", old.namespace))?;
                    env.operator_candidates(Some(&schema.name), &old.name)?
                };
                *op = pgarbor_types::ops::resolve_operator(&env, &old.name, Some(type_oid), type_oid, &candidates)?.oid;
                check_exclusion_operator(&env, key.opclass, *op)?;
            }
            self.update_constraint(con.oid, move |c| {
                c.exclusion_ops = operators;
                Ok(())
            })?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ private helpers

    /// Current relation row (user or builtin) by OID.
    fn con_rel(&mut self, oid: Oid) -> Result<Relation> {
        if let Some(r) = self.data.relations.get(&oid) {
            return Ok(r.clone());
        }
        let snap = self.snapshot()?;
        snap.relation(oid).cloned().ok_or_else(|| errors::cache_lookup_failed("relation", oid))
    }

    /// Owner + table-kind checks shared by every ALTER TABLE constraint action.
    fn con_check_target(&mut self, table: Oid, action: &str) -> Result<Relation> {
        let rel = self.con_rel(table)?;
        self.require_owner(&ObjectAddress::relation(table))?;
        // PG allows dropping and renaming the (check, not-null) constraints of a foreign table; a key
        // or an ADD is refused before this point.
        let foreign_ok = rel.kind == RelKind::ForeignTable && matches!(action, "DROP CONSTRAINT" | "RENAME CONSTRAINT");
        if rel.kind != RelKind::Table && rel.kind != RelKind::PartitionedTable && !foreign_ok {
            return Err(errors::alter_action_not_supported(action, &rel.name, kind_plural(rel.kind)));
        }
        if rel.is_virtual() {
            return Err(errors::system_catalog_permission(&rel.name));
        }
        Ok(rel)
    }

    /// The constraint `name` of `table`.
    fn con_find(&self, table: Oid, name: &str) -> Option<Constraint> {
        self.data.constraints.values().find(|c| c.table == table && c.name == name).cloned()
    }

    /// Record an index as created unless the index builder already did.
    pub(crate) fn con_record_index_created(&mut self, index: Oid) {
        let addr = ObjectAddress::relation(index);
        if !self.outcome.created.contains(&addr) {
            self.record_created(addr);
        }
    }

    /// Dispatch one constraint spec (`creating` = inside CREATE TABLE of an empty table).
    fn con_add(&mut self, table: Oid, spec: &ConstraintSpec, creating: bool) -> Result<Vec<Oid>> {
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
                self.con_add_index_constraint(table, spec, columns, include, true, false, None, creating)
            }
            ConstraintSpecKind::Unique { columns, include, nulls_not_distinct } => {
                self.con_add_index_constraint(table, spec, columns, include, false, *nulls_not_distinct, None, creating)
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
        let snap = self.snapshot()?;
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
        self.con_add_index_constraint(table, spec, &columns, &include, primary, nulls_not_distinct, Some(index), creating)
    }

    /// PRIMARY KEY / UNIQUE: NOT NULL constraints (PK), the backing index and the constraint row.
    #[allow(clippy::too_many_arguments)]
    fn con_add_index_constraint(
        &mut self,
        table: Oid,
        spec: &ConstraintSpec,
        columns: &[String],
        include: &[String],
        primary: bool,
        nulls_not_distinct: bool,
        existing: Option<Oid>,
        creating: bool,
    ) -> Result<Vec<Oid>> {
        let rel = self.con_rel(table)?;
        let what = if primary { "primary key constraint" } else { "unique constraint" };

        if primary && self.data.constraints.values().any(|c| c.table == table && c.kind == ConstraintKind::PrimaryKey) {
            return Err(errors::multiple_primary_keys(&rel.name));
        }
        // PG `index_check_primary_key`: only an adopted index can carry the flag.
        if primary && nulls_not_distinct {
            return Err(PgError::new(
                SqlState::INVALID_TABLE_DEFINITION,
                "primary keys cannot use NULLS NOT DISTINCT indexes",
            ));
        }
        if columns.is_empty() {
            return Err(PgError::syntax(format!("{what} requires at least one column"), None));
        }

        // Key columns.
        let mut attnums: Vec<i16> = Vec::with_capacity(columns.len());
        for name in columns {
            let col = rel.column_by_name(name).ok_or_else(|| errors::key_column_does_not_exist(name))?;
            if attnums.contains(&col.attnum) {
                return Err(errors::column_appears_twice(name, what));
            }
            attnums.push(col.attnum);
        }
        for name in include {
            if rel.column_by_name(name).is_none() {
                return Err(errors::key_column_does_not_exist(name));
            }
        }
        if columns.len() + include.len() > INDEX_MAX_KEYS {
            return Err(errors::too_many_index_columns());
        }

        // Name: the constraint and its index share it.
        let snap = self.snapshot()?;
        let current = existing.and_then(|i| snap.index(i)).map(|i| i.name.clone());
        let name = match spec.name.as_ref().or(current.as_ref()) {
            Some(n) => {
                if current.as_ref() != Some(n) && snap.class_in_namespace(rel.namespace, n).is_some() {
                    return Err(errors::relation_already_exists(n));
                }
                if self.con_find(table, n).is_some() {
                    return Err(errors::constraint_already_exists(n, &rel.name));
                }
                n.clone()
            }
            None => {
                let sources: Vec<IndexKeySource> =
                    columns.iter().chain(include.iter()).map(|c| IndexKeySource::Column(c.clone())).collect();
                let col_names = naming::choose_index_column_names(&sources)?;
                naming::choose_index_name(&snap, rel.namespace, &rel.name, &col_names, primary, !primary, &[])?
            }
        };

        let mut created: Vec<Oid> = Vec::new();

        // PRIMARY KEY columns become NOT NULL (constraint `t_id_not_null`).
        if primary {
            for a in &attnums {
                let not_null = self.data.constraints.values().find(|c| {
                    c.table == table && c.kind == ConstraintKind::NotNull && c.columns.first() == Some(a)
                });
                if let Some(con) = not_null {
                    let rel = self.data.relations.get(&table);
                    let column = rel.and_then(|r| r.column(*a)).map_or("", |c| c.name.as_str());
                    verify_not_null_for_key(con, column, rel.map_or("", |r| r.name.as_str()))?;
                }
                let (oid, new) = self.ensure_not_null(table, *a, None, !creating)?;
                if new {
                    created.push(oid);
                }
            }
        }

        // Backing index, then the constraint that owns it.
        let coid = self.new_oid()?;
        let keys: Vec<IndexKeySpec> = columns
            .iter()
            .map(|c| IndexKeySpec {
                column: Some(c.clone()),
                expr: None,
                expr_func_name: None,
                expr_type: None,
                opclass: None,
                opclass_options: Vec::new(),
                collation: None,
                expr_collation: 0,
                descending: false,
                sort_written: false,
                nulls_first: None,
            })
            .collect();
        let ispec = IndexSpec {
            table,
            name: Some(name.clone()),
            unique: true,
            nulls_not_distinct,
            method: if spec.period { IndexMethod::Gist } else { IndexMethod::Btree },
            user_am: 0,
            keys,
            include: include.to_vec(),
            predicate: None,
            options: spec.index_options.clone(),
            if_not_exists: false,
            concurrently: false,
            only: false,
            tablespace: spec.index_tablespace.clone(),
        };
        // The trigger of a deferrable key follows its constraint, also in OID.
        let triggers = if spec.deferrable { vec![self.new_oid()?] } else { Vec::new() };
        let index = match existing {
            None => self.create_index_internal(&ispec, Some(coid), primary, !spec.deferrable)?,
            Some(index) => {
                if let Some(old) = current.filter(|old| *old != name) {
                    self.notice(PgError::notice(format!(
                        "ALTER TABLE / ADD CONSTRAINT USING INDEX will rename index \"{old}\" to \"{name}\""
                    )));
                    self.rename_index(index, &name)?;
                }
                let immediate = !spec.deferrable;
                self.update_index(index, move |ix| {
                    ix.constraint = Some(coid);
                    ix.primary = primary;
                    ix.immediate = immediate;
                    Ok(())
                })?;
                index
            }
        };

        let mut exclusion_ops = Vec::new();
        if spec.period {
            let mut idx = self.data.indexes.get(&index).cloned().ok_or_else(|| errors::cache_lookup_failed("index", index))?;
            let env = self.env()?;
            for (i, key) in idx.key_columns().iter().enumerate() {
                let compare = if i + 1 == columns.len() { index_am::Compare::Overlap } else { index_am::Compare::Equal };
                exclusion_ops.push(index_am::compare_operator(&env, key.opclass, compare)?);
            }
            idx.exclusion = true;
            self.put(CatalogObject::Index(idx))?;
        }
        let con = Constraint {
            oid: coid,
            name,
            namespace: rel.namespace,
            kind: if primary { ConstraintKind::PrimaryKey } else { ConstraintKind::Unique },
            table,
            domain: 0,
            columns: attnums,
            index,
            deferrable: spec.deferrable,
            initially_deferred: spec.initially_deferred,
            validated: true,
            enforced: true,
            is_local: true,
            inh_count: 0,
            exclusion_ops,
            detached: false,
            referenced_side: false,
            no_inherit: true,
            period: spec.period,
            fk: None,
            check: None,
            parent: 0,
            triggers,
        };
        self.put(CatalogObject::Constraint(con))?;
        if existing.is_none() {
            self.con_record_index_created(index);
        }
        self.record_created(ObjectAddress::constraint(coid));
        // An index of a partitioned table has no storage; `add_constraint` spreads it to the partitions.
        if !creating && existing.is_none() && rel.kind != RelKind::PartitionedTable {
            self.follow_up(FollowUp::BuildIndex { index, table });
        }
        created.push(coid);
        Ok(created)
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

    /// Resolve FK column names against `rel`.
    fn con_fk_attnums(rel: &Relation, names: &[String]) -> Result<Vec<i16>> {
        let mut out: Vec<i16> = Vec::with_capacity(names.len());
        for (i, n) in names.iter().enumerate() {
            // PG looks the name up with system columns included, then refuses one of them.
            if super::common::is_system_column_name(n) {
                return Err(errors::fk_system_column());
            }
            let col = rel.column_by_name(n).ok_or_else(|| fk_column_missing(n))?;
            if i >= INDEX_MAX_KEYS {
                return Err(too_many_fk_keys());
            }
            out.push(col.attnum);
        }
        Ok(out)
    }

    /// REFERENCES privilege (table-level, or on every referenced column) for the current user.
    /// Role membership is not followed (documented v1 simplification).
    fn con_may_reference(&mut self, pkrel: &Relation, pk_attnums: &[i16]) -> Result<bool> {
        let user = self.current_user();
        if pkrel.owner == user || self.is_superuser(user)? {
            return Ok(true);
        }
        if acl_grants(&pkrel.acl, user, acl_mode::REFERENCES) {
            return Ok(true);
        }
        Ok(!pk_attnums.is_empty()
            && pk_attnums.iter().all(|a| pkrel.column(*a).is_some_and(|c| acl_grants(&c.acl, user, acl_mode::REFERENCES))))
    }

    /// FOREIGN KEY constraint (PG `ATAddForeignKeyConstraint`).
    fn con_add_fk(&mut self, table: Oid, spec: &ConstraintSpec, p: &FkParams<'_>, creating: bool) -> Result<Vec<Oid>> {
        if p.match_type == FkMatch::Partial {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "MATCH PARTIAL not yet implemented"));
        }
        let rel = self.con_rel(table)?;
        let ref_oid = if p.ref_table == SELF_REL { table } else { p.ref_table };
        let pkrel = self.con_rel(ref_oid)?;
        if !matches!(pkrel.kind, RelKind::Table | RelKind::PartitionedTable) {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("referenced relation \"{}\" is not a table", pkrel.name),
            ));
        }
        if pkrel.is_virtual() {
            return Err(errors::system_catalog_permission(&pkrel.name));
        }
        match rel.persistence {
            Persistence::Permanent if pkrel.persistence != Persistence::Permanent => {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "constraints on permanent tables may reference only permanent tables",
                ));
            }
            Persistence::Unlogged if pkrel.persistence == Persistence::Temp => {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "constraints on unlogged tables may reference only permanent or unlogged tables",
                ));
            }
            Persistence::Temp if pkrel.persistence != Persistence::Temp => {
                return Err(PgError::new(
                    SqlState::INVALID_TABLE_DEFINITION,
                    "constraints on temporary tables may reference only temporary tables",
                ));
            }
            _ => {}
        }

        // Referencing columns, ON DELETE SET column list.
        let fk_attnums = Self::con_fk_attnums(&rel, p.columns)?;
        let mut set_cols: Vec<i16> = Vec::new();
        if !p.delete_set_columns.is_empty() {
            let raw = Self::con_fk_attnums(&rel, p.delete_set_columns)?;
            for (i, a) in raw.iter().enumerate() {
                if !fk_attnums.contains(a) {
                    return Err(PgError::new(
                        SqlState::INVALID_COLUMN_REFERENCE,
                        format!(
                            "column \"{}\" referenced in ON DELETE SET action must be part of foreign key",
                            p.delete_set_columns[i]
                        ),
                    ));
                }
                if !set_cols.contains(a) {
                    set_cols.push(*a);
                }
            }
        }

        // Referenced columns and the unique index that backs them.
        let (pk_attnums, ref_index): (Vec<i16>, Oid) = if p.ref_columns.is_empty() {
            let pk = self
                .data
                .constraints
                .values()
                .find(|c| c.table == ref_oid && c.kind == ConstraintKind::PrimaryKey)
                .filter(|c| self.data.indexes.get(&c.index).is_none_or(|i| i.valid))
                .ok_or_else(|| errors::no_primary_key_for_referenced_table(&pkrel.name))?;
            let (cols, idx, pk_period) = (pk.columns.clone(), pk.index, pk.period);
            if self.data.indexes.get(&idx).is_some_and(|i| !i.immediate) {
                return Err(PgError::new(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!("cannot use a deferrable primary key for referenced table \"{}\"", pkrel.name),
                ));
            }
            if pk_period && !spec.period {
                return Err(PgError::new(
                    SqlState::INVALID_FOREIGN_KEY,
                    "foreign key uses PERIOD on the referenced table but not the referencing table",
                ));
            }
            (cols, idx)
        } else {
            let attnums = Self::con_fk_attnums(&pkrel, p.ref_columns)?;
            for (i, a) in attnums.iter().enumerate() {
                if attnums[..i].contains(a) {
                    return Err(errors::fk_duplicate_referenced_columns());
                }
            }
            let Some(idx) = find_unique_index(&self.data, ref_oid, &attnums, true, spec.period) else {
                if find_unique_index(&self.data, ref_oid, &attnums, false, spec.period).is_some() {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("cannot use a deferrable unique constraint for referenced table \"{}\"", pkrel.name),
                    ));
                }
                return Err(errors::no_unique_constraint_matching(&pkrel.name));
            };
            (attnums, idx)
        };
        if !spec.period && self.data.indexes.get(&ref_index).is_some_and(|i| i.exclusion) {
            return Err(PgError::new(
                SqlState::INVALID_FOREIGN_KEY,
                "foreign key must use PERIOD when referencing a primary key using WITHOUT OVERLAPS",
            ));
        }

        if !self.con_may_reference(&pkrel, &pk_attnums)? {
            return Err(errors::permission_denied_for("table", &pkrel.name));
        }

        // Generated columns (PG tablecmds.c checks).
        for a in &fk_attnums {
            let Some(generated) = rel.column(*a).and_then(|c| c.generated) else { continue };
            if matches!(p.on_update, FkAction::SetNull | FkAction::SetDefault | FkAction::Cascade) {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    "invalid ON UPDATE action for foreign key constraint containing generated column",
                ));
            }
            if matches!(p.on_delete, FkAction::SetNull | FkAction::SetDefault) {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    "invalid ON DELETE action for foreign key constraint containing generated column",
                ));
            }
            if generated == GeneratedKind::Virtual {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "foreign key constraints on virtual generated columns are not supported",
                ));
            }
        }

        if spec.period {
            for (event, action) in [("UPDATE", p.on_update), ("DELETE", p.on_delete)] {
                if action != FkAction::NoAction {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("unsupported ON {event} action for foreign key constraint using PERIOD"),
                    ));
                }
            }
        }

        if fk_attnums.len() != pk_attnums.len() {
            return Err(errors::fk_column_count_mismatch());
        }

        // Constraint name.
        let name = match &spec.name {
            Some(n) => {
                if self.con_find(table, n).is_some() {
                    return Err(errors::constraint_already_exists(n, &rel.name));
                }
                n.clone()
            }
            None => {
                let snap = self.snapshot()?;
                let addition = naming::column_list_addition(p.columns)?;
                naming::choose_constraint_name(&snap, rel.namespace, &rel.name, Some(&addition), "fkey", &[])?
            }
        };

        // Type compatibility and equality operators, pair by pair.
        let env = self.env()?;
        let cands = ops::builtin_operator_candidates("=").unwrap_or_default();
        let ref_idx = self.data.indexes.get(&ref_index).cloned();
        let mut pf_ops: Vec<Oid> = Vec::with_capacity(fk_attnums.len());
        let mut pp_ops: Vec<Oid> = Vec::with_capacity(fk_attnums.len());
        let mut ff_ops: Vec<Oid> = Vec::with_capacity(fk_attnums.len());
        let mut ops_complete = true;
        for (i, (fa, pa)) in fk_attnums.iter().zip(pk_attnums.iter()).enumerate() {
            let (Some(fkc), Some(pkc)) = (rel.column(*fa), pkrel.column(*pa)) else {
                return Err(PgError::internal("foreign key column vanished during constraint creation"));
            };
            let fk_base = registry::base_type(&env, fkc.type_id.oid);
            let pk_base = registry::base_type(&env, pkc.type_id.oid);
            let incompatible = || -> Result<PgError> {
                let fk_type = names::format_type(&env, fkc.type_id.oid, -1)?;
                let pk_type = names::format_type(&env, pkc.type_id.oid, -1)?;
                let fk_name = p.columns.get(i).map(|s| s.as_str()).unwrap_or(fkc.name.as_str());
                let pk_name = p.ref_columns.get(i).map(|s| s.as_str()).unwrap_or(pkc.name.as_str());
                Ok(errors::fk_cannot_be_implemented(&name, fk_name, pk_name, &fk_type, &pk_type))
            };
            // PG `ATAddForeignKeyConstraint`: equality under a nondeterministic collation is that collation's own.
            let merges = |c: Oid| env.collation_info(c).is_some_and(|i| !i.builtin && !i.deterministic);
            if fkc.collation != pkc.collation && (merges(fkc.collation) || merges(pkc.collation)) {
                let shown = |c: Oid| env.format_collation(c).unwrap_or_default();
                let fk_name = p.columns.get(i).map(|s| s.as_str()).unwrap_or(fkc.name.as_str());
                let pk_name = p.ref_columns.get(i).map(|s| s.as_str()).unwrap_or(pkc.name.as_str());
                return Err(PgError::new(
                    SqlState::COLLATION_MISMATCH,
                    format!("foreign key constraint \"{name}\" cannot be implemented"),
                )
                .with_detail(format!(
                    "Key columns \"{fk_name}\" of the referencing table and \"{pk_name}\" of the referenced table have incompatible collations: \"{}\" and \"{}\".  If either collation is nondeterministic, then both collations have to be the same.",
                    shown(fkc.collation),
                    shown(pkc.collation)
                )));
            }
            if spec.period && i + 1 == fk_attnums.len() {
                let overlaps = period_operator(&env, ref_idx.as_ref(), *pa)?;
                if fk_base != pk_base {
                    return Err(incompatible()?);
                }
                for operators in [&mut pf_ops, &mut pp_ops, &mut ff_ops] {
                    operators.push(overlaps);
                }
                continue;
            }
            let raw_opc = ref_idx
                .as_ref()
                .and_then(|ix| ix.key_columns().iter().find(|k| k.column == Some(*pa)).and_then(|k| opclass_intype(k.opclass)))
                .unwrap_or(pk_base);
            let opc = if is_pseudo_opcintype(raw_opc) { pk_base } else { raw_opc };
            let pp = eq_operator(&env, &cands, opc, opc);
            let mut pf = eq_operator(&env, &cands, opc, fk_base);
            let mut ff = if pf.is_some() { eq_operator(&env, &cands, fk_base, fk_base) } else { None };
            if pf.is_none() || ff.is_none() {
                if implicit_ok(&env, pkc.type_id.oid, opc) && implicit_ok(&env, fkc.type_id.oid, opc) {
                    pf = pp;
                    ff = pp;
                } else {
                    pf = None;
                    ff = None;
                }
            }
            let (Some(pf), Some(ff)) = (pf, ff) else {
                let fk_type = pgarbor_types::names::display_name(&env, fkc.type_id.oid);
                let pk_type = pgarbor_types::names::display_name(&env, pkc.type_id.oid);
                let fk_name = p.columns.get(i).map(|s| s.as_str()).unwrap_or(fkc.name.as_str());
                let pk_name = if p.ref_columns.is_empty() { pkc.name.as_str() } else { p.ref_columns[i].as_str() };
                return Err(errors::fk_cannot_be_implemented(&name, fk_name, pk_name, &fk_type, &pk_type));
            };
            pf_ops.push(pf);
            ff_ops.push(ff);
            match pp {
                Some(o) => pp_ops.push(o),
                None => ops_complete = false,
            }
        }
        if !ops_complete {
            pf_ops.clear();
            pp_ops.clear();
            ff_ops.clear();
        }

        let validated = spec.enforced && (creating || !spec.not_valid);
        let oid = self.new_oid()?;
        let mut con = Constraint {
            oid,
            name,
            namespace: rel.namespace,
            kind: ConstraintKind::ForeignKey,
            table,
            domain: 0,
            columns: fk_attnums,
            index: ref_index,
            deferrable: spec.deferrable,
            initially_deferred: spec.initially_deferred,
            validated,
            enforced: spec.enforced,
            is_local: true,
            inh_count: 0,
            exclusion_ops: Vec::new(),
            detached: false,
            referenced_side: false,
            no_inherit: false,
            period: spec.period,
            fk: Some(ForeignKey {
                ref_table: ref_oid,
                ref_columns: pk_attnums,
                ref_index,
                on_update: p.on_update,
                on_delete: p.on_delete,
                match_type: p.match_type,
                delete_set_columns: set_cols,
                pf_eq_ops: pf_ops,
                pp_eq_ops: pp_ops,
                ff_eq_ops: ff_ops,
                check_triggers: TriggerEnabled::Origin,
                action_triggers: TriggerEnabled::Origin,
                partition_check_triggers: Default::default(),
                partition_action_triggers: Default::default(),
            }),
            check: None,
            parent: 0,
            triggers: Vec::new(),
        };
        // PG makes the triggers on the referenced table, then the rows for its partitions, then the
        // triggers on the referencing table.
        let count = con.trigger_count();
        con.triggers = (0..count / 2).map(|_| self.new_oid()).collect::<Result<_>>()?;
        self.put(CatalogObject::Constraint(con.clone()))?;
        self.record_created(ObjectAddress::constraint(oid));
        if !creating && validated {
            self.follow_up(FollowUp::ValidateForeignKey { table, constraint: oid });
        }
        self.add_referenced_rows(oid, None)?;
        for _ in con.triggers.len()..count {
            con.triggers.push(self.new_oid()?);
        }
        self.put(CatalogObject::Constraint(con))?;
        if rel.kind == RelKind::PartitionedTable {
            self.clone_foreign_key_to_partitions(oid)?;
        }
        Ok(vec![oid])
    }

    // ------------------------------------------------------------------ public operations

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
                ConstraintSpecKind::UsingIndex { .. } => uniques.push(s),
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
        if con.kind == ConstraintKind::NotNull {
            if let Some(&attnum) = con.columns.first() {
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
        if let Some(inherit) = inherit {
            if inherit == con.no_inherit {
                self.set_not_null_inheritability(&rel, &con, inherit)?;
            }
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
        if let Some(e) = enforced {
            if e != con.enforced {
                // PG: NOT ENFORCED constraints are always marked invalid; enabling validates at once.
                new_enforced = e;
                new_validated = e;
                queue_validation = e;
            }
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
        (0..con.trigger_count()).map(|_| self.new_oid()).collect()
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

/// PG `verifyNotNullPKCompatible`: a primary key needs a validated NOT NULL that children inherit.
pub(super) fn verify_not_null_for_key(con: &Constraint, column: &str, table: &str) -> Result<()> {
    let (marked, hint) = if con.no_inherit {
        (
            "NO INHERIT",
            "You might need to make the existing constraint inheritable using ALTER TABLE ... ALTER CONSTRAINT ... INHERIT.",
        )
    } else if !con.validated {
        ("NOT VALID", "You might need to validate it using ALTER TABLE ... VALIDATE CONSTRAINT.")
    } else {
        return Ok(());
    };
    Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("cannot create primary key on column \"{column}\""))
        .with_detail(format!(
            "The constraint \"{}\" on column \"{column}\" of table \"{table}\", marked {marked}, is incompatible with a primary key.",
            con.name
        ))
        .with_hint(hint))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;
    use pgarbor_types::TypeId;

    const PUBLIC: Oid = crate::builtin::PUBLIC_NAMESPACE;

    fn table_spec(name: &str, cols: &[(&str, TypeId)]) -> CreateTableSpec {
        CreateTableSpec {
            namespace: PUBLIC,
            name: name.to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: cols.iter().map(|(n, t)| ColumnSpec::new(*n, *t)).collect(),
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        }
    }

    fn rel_oid(env: &crate::env::CatalogEnv, name: &str) -> Oid {
        env.snapshot().class_in_namespace(PUBLIC, name).map(|c| c.oid()).unwrap_or(0)
    }

    fn pk(cols: &[&str]) -> ConstraintSpec {
        ConstraintSpec::new(ConstraintSpecKind::PrimaryKey {
            columns: cols.iter().map(|s| s.to_string()).collect(),
            include: Vec::new(),
        })
    }

    fn unique(cols: &[&str]) -> ConstraintSpec {
        ConstraintSpec::new(ConstraintSpecKind::Unique {
            columns: cols.iter().map(|s| s.to_string()).collect(),
            include: Vec::new(),
            nulls_not_distinct: false,
        })
    }

    fn fk(cols: &[&str], ref_table: Oid, ref_cols: &[&str]) -> ConstraintSpec {
        ConstraintSpec::new(ConstraintSpecKind::ForeignKey {
            columns: cols.iter().map(|s| s.to_string()).collect(),
            ref_table,
            ref_columns: ref_cols.iter().map(|s| s.to_string()).collect(),
            on_update: FkAction::NoAction,
            on_delete: FkAction::NoAction,
            match_type: FkMatch::Simple,
            delete_set_columns: Vec::new(),
        })
    }

    /// Bootstrapped catalog with `t(id int, a int, x text)`.
    fn setup() -> Result<(pgarbor_common::MemKv, crate::env::CatalogEnv)> {
        let (mut kv, env) = testing::bootstrapped()?;
        let spec = table_spec("t", &[("id", TypeId::INT4), ("a", TypeId::INT4), ("x", TypeId::TEXT)]);
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
        Ok((kv, env))
    }

    #[test]
    fn pk_creates_not_null_index_and_follow_ups() -> Result<()> {
        let (mut kv, env) = setup()?;
        let t = rel_oid(&env, "t");
        let mut created = Vec::new();
        let (res, env) = testing::run(&mut kv, &env, |tx| {
            created = tx.add_constraint(t, &pk(&["id"]))?;
            Ok(())
        })?;
        assert_eq!(created.len(), 2);
        let snap = env.snapshot();
        let names: Vec<&str> = snap.constraints_of(t).iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"t_id_not_null"));
        assert!(names.contains(&"t_pkey"));
        assert_eq!(snap.relation(t).and_then(|r| r.column_by_name("id")).map(|c| c.not_null), Some(true));
        let pkc = snap.primary_key(t).expect("pk");
        let idx = snap.index(pkc.index).expect("index");
        assert!(idx.primary && idx.unique);
        assert_eq!(idx.name, "t_pkey");
        assert!(res.outcome.follow_ups.iter().any(|f| matches!(f, FollowUp::ValidateNotNull { attnum: 1, .. })));
        assert!(res.outcome.follow_ups.iter().any(|f| matches!(f, FollowUp::BuildIndex { .. })));
        Ok(())
    }

    #[test]
    fn second_primary_key_rejected() -> Result<()> {
        let (mut kv, env) = setup()?;
        let t = rel_oid(&env, "t");
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &pk(&["id"])).map(|_| ()))?;
        let err = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &pk(&["a"])).map(|_| ())).err();
        let err = err.expect("must fail");
        assert_eq!(err.sqlstate, SqlState::INVALID_TABLE_DEFINITION);
        assert_eq!(err.message, "multiple primary keys for table \"t\" are not allowed");
        Ok(())
    }

    #[test]
    fn fk_requires_matching_unique_key() -> Result<()> {
        let (mut kv, env) = setup()?;
        let t = rel_oid(&env, "t");
        let spec2 = table_spec("t2", &[("x", TypeId::INT4)]);
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.create_table(&spec2).map(|_| ()))?;
        let t2 = rel_oid(&env, "t2");
        let err = testing::run(&mut kv, &env, |tx| tx.add_constraint(t2, &fk(&["x"], t, &["a"])).map(|_| ())).err();
        let err = err.expect("must fail");
        assert_eq!(err.sqlstate, SqlState::INVALID_FOREIGN_KEY);
        assert_eq!(err.message, "there is no unique constraint matching given keys for referenced table \"t\"");
        // Without columns and without a primary key.
        let err = testing::run(&mut kv, &env, |tx| tx.add_constraint(t2, &fk(&["x"], t, &[])).map(|_| ())).err();
        let err = err.expect("must fail");
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_OBJECT);
        assert_eq!(err.message, "there is no primary key for referenced table \"t\"");
        Ok(())
    }

    #[test]
    fn fk_incompatible_types_and_success() -> Result<()> {
        let (mut kv, env) = setup()?;
        let t = rel_oid(&env, "t");
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &pk(&["id"])).map(|_| ()))?;
        let spec2 = table_spec("f", &[("x", TypeId::TEXT), ("y", TypeId::INT8)]);
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.create_table(&spec2).map(|_| ()))?;
        let f = rel_oid(&env, "f");
        let err = testing::run(&mut kv, &env, |tx| tx.add_constraint(f, &fk(&["x"], t, &["id"])).map(|_| ())).err();
        let err = err.expect("must fail");
        assert_eq!(err.sqlstate, SqlState::DATATYPE_MISMATCH);
        assert_eq!(err.message, "foreign key constraint \"f_x_fkey\" cannot be implemented");
        assert_eq!(
            err.detail.as_deref(),
            Some("Key columns \"x\" of the referencing table and \"id\" of the referenced table are of incompatible types: text and integer.")
        );
        // bigint -> integer is fine (cross-type operator), referencing the primary key implicitly.
        let mut made = Vec::new();
        let (res, env) = testing::run(&mut kv, &env, |tx| {
            made = tx.add_constraint(f, &fk(&["y"], t, &[]))?;
            Ok(())
        })?;
        assert_eq!(made.len(), 1);
        let c = env.snapshot().constraint(made[0]).expect("fk").clone();
        assert_eq!(c.name, "f_y_fkey");
        assert_eq!(c.fk.as_ref().map(|k| k.ref_columns.clone()), Some(vec![1]));
        assert!(res.outcome.follow_ups.iter().any(|f| matches!(f, FollowUp::ValidateForeignKey { .. })));
        Ok(())
    }

    #[test]
    fn drop_pk_with_inbound_fk_restricted_and_not_null_stays() -> Result<()> {
        let (mut kv, env) = setup()?;
        let t = rel_oid(&env, "t");
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &pk(&["id"])).map(|_| ()))?;
        let spec2 = table_spec("t2", &[("x", TypeId::INT4)]);
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.create_table(&spec2).map(|_| ()))?;
        let t2 = rel_oid(&env, "t2");
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t2, &fk(&["x"], t, &["id"])).map(|_| ()))?;
        let err = testing::run(&mut kv, &env, |tx| {
            tx.drop_constraint(t, "t_pkey", DropBehavior::Restrict, false).map(|_| ())
        })
        .err();
        let err = err.expect("must fail");
        assert_eq!(err.sqlstate, SqlState::DEPENDENT_OBJECTS_STILL_EXIST);
        assert_eq!(err.message, "cannot drop constraint t_pkey on table t because other objects depend on it");
        assert_eq!(err.detail.as_deref(), Some("constraint t2_x_fkey on table t2 depends on index t_pkey"));
        // CASCADE drops the FK too; the NOT NULL constraint and attnotnull remain.
        let (_, env) = testing::run(&mut kv, &env, |tx| {
            tx.drop_constraint(t, "t_pkey", DropBehavior::Cascade, false).map(|_| ())
        })?;
        let snap = env.snapshot();
        assert!(snap.constraints_of(t).iter().any(|c| c.name == "t_id_not_null"));
        assert!(snap.primary_key(t).is_none());
        assert_eq!(snap.relation(t).and_then(|r| r.column_by_name("id")).map(|c| c.not_null), Some(true));
        Ok(())
    }

    #[test]
    fn drop_missing_constraint() -> Result<()> {
        let (mut kv, env) = setup()?;
        let t = rel_oid(&env, "t");
        let err = testing::run(&mut kv, &env, |tx| tx.drop_constraint(t, "nope", DropBehavior::Restrict, false).map(|_| ()))
            .err();
        let err = err.expect("must fail");
        assert_eq!(err.sqlstate, SqlState::UNDEFINED_OBJECT);
        assert_eq!(err.message, "constraint \"nope\" of relation \"t\" does not exist");
        let mut dropped = true;
        let (res, _) = testing::run(&mut kv, &env, |tx| {
            dropped = tx.drop_constraint(t, "nope", DropBehavior::Restrict, true)?;
            Ok(())
        })?;
        assert!(!dropped);
        assert_eq!(res.outcome.notices.len(), 1);
        Ok(())
    }

    #[test]
    fn rename_pk_renames_index() -> Result<()> {
        let (mut kv, env) = setup()?;
        let t = rel_oid(&env, "t");
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &pk(&["id"])).map(|_| ()))?;
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.rename_constraint(t, "t_pkey", "t_pk"))?;
        let snap = env.snapshot();
        let c = snap.primary_key(t).expect("pk");
        assert_eq!(c.name, "t_pk");
        assert_eq!(snap.index(c.index).map(|i| i.name.as_str()), Some("t_pk"));
        let err = testing::run(&mut kv, &env, |tx| tx.rename_constraint(t, "nope", "z")).err();
        let err = err.expect("must fail");
        assert_eq!(err.message, "constraint \"nope\" for table \"t\" does not exist");
        Ok(())
    }

    #[test]
    fn unnamed_checks_use_distinct_referenced_columns_and_avoid_collisions() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let mut spec = table_spec("c", &[("x", TypeId::INT4), ("z", TypeId::INT4)]);
        let check = |sql: &str, columns: &[&str]| {
            ConstraintSpec::new(ConstraintSpecKind::Check {
                expr: StoredExpr::new(sql),
                columns: columns.iter().map(|name| name.to_string()).collect(),
                no_inherit: false,
            })
        };
        let multi = check("((x + z) = 0)", &["x", "z"]);
        // PG counts `tableoid` as a second Var, so this one is named after the table alone.
        let mut with_system = check("((x > 0) AND (tableoid <> 0))", &["x"]);
        with_system.check_system_vars = true;
        spec.constraints = vec![
            multi.clone(),
            check("NULL::boolean", &[]),
            check("((x + x) >= 0)", &["x", "x"]),
            with_system,
        ];
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.create_table(&spec).map(|_| ()))?;
        let table = rel_oid(&env, "c");
        let constraints = env.snapshot().constraints_of(table);
        for (name, columns) in [
            ("c_check", &[1, 2][..]),
            ("c_check1", &[][..]),
            ("c_x_check", &[1][..]),
            ("c_check2", &[1][..]),
        ] {
            let constraint = constraints.iter().find(|c| c.name == name).expect(name);
            assert_eq!(constraint.columns.as_slice(), columns);
            assert!(constraint.enforced && constraint.validated);
        }

        let (result, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(table, &multi).map(|_| ()))?;
        let added = env.snapshot().constraints_of(table).into_iter()
            .find(|c| c.name == "c_check3").expect("fourth table-level check");
        assert!(matches!(
            result.outcome.follow_ups.as_slice(),
            [FollowUp::ValidateCheck { table: target, constraint }]
                if *target == table && *constraint == added.oid
        ));
        Ok(())
    }

    #[test]
    fn validate_unique_is_rejected_and_check_validates() -> Result<()> {
        let (mut kv, env) = setup()?;
        let t = rel_oid(&env, "t");
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &unique(&["a"])).map(|_| ()))?;
        let err = testing::run(&mut kv, &env, |tx| tx.validate_constraint(t, "t_a_key")).err();
        let err = err.expect("must fail");
        assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(err.message, "cannot validate constraint \"t_a_key\" of relation \"t\"");

        let mut chk = ConstraintSpec::new(ConstraintSpecKind::Check {
            expr: StoredExpr::new("(a > 0)"),
            columns: vec!["a".to_string()],
            no_inherit: false,
        });
        chk.not_valid = true;
        let (res, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &chk).map(|_| ()))?;
        assert!(res.outcome.follow_ups.is_empty());
        let c = env.snapshot().constraints_of(t).into_iter().find(|c| c.name == "t_a_check").cloned().expect("check");
        assert!(!c.validated);
        let (res, env) = testing::run(&mut kv, &env, |tx| tx.validate_constraint(t, "t_a_check"))?;
        assert!(res.outcome.follow_ups.iter().any(|f| matches!(f, FollowUp::ValidateCheck { .. })));
        let c = env.snapshot().constraint(c.oid).cloned().expect("check");
        assert!(c.validated);
        Ok(())
    }

    #[test]
    fn not_valid_not_null_is_not_a_fact_until_validated() -> Result<()> {
        // PG 18.7: attnotnull is set by a NOT VALID NOT NULL, but only a validated constraint
        // proves that no row holds NULL (the planner and replica identity ask not_null_proven).
        let (mut kv, env) = setup()?;
        let t = rel_oid(&env, "t");
        let mut nn = ConstraintSpec::new(ConstraintSpecKind::NotNull { column: "a".to_string(), no_inherit: false });
        nn.not_valid = true;
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &nn).map(|_| ()))?;
        let snap = env.snapshot();
        assert_eq!(snap.relation(t).and_then(|r| r.column_by_name("a")).map(|c| c.not_null), Some(true));
        assert!(snap.not_null_constraint(t, 2).is_some_and(|c| !c.validated));
        assert!(!snap.not_null_proven(t, 2));
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.validate_constraint(t, "t_a_not_null"))?;
        assert!(env.snapshot().not_null_proven(t, 2));
        Ok(())
    }

    #[test]
    fn not_null_reuse_and_drop() -> Result<()> {
        let (mut kv, env) = setup()?;
        let t = rel_oid(&env, "t");
        let mut first = (0, false);
        let mut second = (0, false);
        let (_, env) = testing::run(&mut kv, &env, |tx| {
            first = tx.ensure_not_null(t, 2, None, true)?;
            second = tx.ensure_not_null(t, 2, None, true)?;
            Ok(())
        })?;
        assert!(first.1 && !second.1);
        assert_eq!(first.0, second.0);
        assert_eq!(env.snapshot().constraint(first.0).map(|c| c.name.as_str()), Some("t_a_not_null"));
        let (_, env) = testing::run(&mut kv, &env, |tx| {
            tx.drop_constraint(t, "t_a_not_null", DropBehavior::Restrict, false).map(|_| ())
        })?;
        assert_eq!(env.snapshot().relation(t).and_then(|r| r.column_by_name("a")).map(|c| c.not_null), Some(false));
        Ok(())
    }

    #[test]
    fn alter_constraint_requires_fk() -> Result<()> {
        let (mut kv, env) = setup()?;
        let t = rel_oid(&env, "t");
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.add_constraint(t, &unique(&["a"])).map(|_| ()))?;
        let err = testing::run(&mut kv, &env, |tx| tx.alter_constraint(t, "t_a_key", Some(true), None, None, None)).err();
        let err = err.expect("must fail");
        assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(err.message, "constraint \"t_a_key\" of relation \"t\" is not a foreign key constraint");
        Ok(())
    }

    #[test]
    fn unique_index_search_is_set_based() {
        let mut data = CatalogData::default();
        let key = |col: i16| IndexKey {
            column: Some(col),
            expr: None,
            name: format!("c{col}"),
            type_id: TypeId::INT4,
            collation: 0,
            expr_collation: 0,
            opclass: 1978,
            descending: false,
            nulls_first: false,
            stat_target: None,
            opclass_options: Vec::new(),
            entry_collation: 0,
        };
        let mk = |oid: Oid, cols: &[i16], primary: bool, unique: bool| Index { checked_with: 0, filenode: 0,
            tablespace: 0,
            oid,
            name: format!("i{oid}"),
            namespace: PUBLIC,
            table: 20000,
            owner: 10,
            method: IndexMethod::Btree,
            user_am: 0,
            keys: cols.iter().map(|c| key(*c)).collect(),
            n_key_columns: cols.len() as u16,
            unique,
            nulls_not_distinct: false,
            primary,
            exclusion: false,
            immediate: true,
            clustered: false,
            valid: true,
            state: Default::default(),
            replident: false,
            predicate: None,
            constraint: None,
            options: Vec::new(),
            persistence: Persistence::Permanent,
            parent: 0,
            citext_by_ctype: true,
            keys_by_opclass: true,
        };
        data.indexes.insert(20010, mk(20010, &[1, 2], false, true));
        data.indexes.insert(20011, mk(20011, &[2, 1], true, true));
        data.indexes.insert(20012, mk(20012, &[1], false, false));
        // PG 18.6 takes the first match in OID order, primary or not (oracle: the older unique index wins).
        assert_eq!(find_unique_index(&data, 20000, &[2, 1], true, false), Some(20010));
        assert_eq!(find_unique_index(&data, 20000, &[1], true, false), None);
        assert_eq!(find_unique_index(&data, 20000, &[1, 1], true, false), None);
        assert_eq!(find_unique_index(&data, 20001, &[1, 2], true, false), None);
    }

    #[test]
    fn opclass_input_types() {
        assert_eq!(opclass_intype(1978), Some(23));
        assert_eq!(opclass_intype(3126), Some(25));
        assert_eq!(opclass_intype(1), None);
        assert!(is_pseudo_opcintype(oids::ANYARRAY));
        assert!(!is_pseudo_opcintype(23));
    }

    #[test]
    fn not_valid_ignored_in_create_table_and_not_enforced_rejected_on_unique() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let mut spec = table_spec("c", &[("a", TypeId::INT4)]);
        let mut chk = ConstraintSpec::new(ConstraintSpecKind::Check {
            expr: StoredExpr::new("(a > 0)"),
            columns: vec!["a".to_string()],
            no_inherit: false,
        });
        chk.not_valid = true;
        spec.constraints.push(chk);
        let (_, env) = testing::run(&mut kv, &env, |tx| tx.create_table(&spec).map(|_| ()))?;
        let c = rel_oid(&env, "c");
        let con = env.snapshot().constraints_of(c).into_iter().find(|k| k.kind == ConstraintKind::Check).cloned();
        assert!(con.is_some_and(|k| k.validated));
        let mut bad = unique(&["a"]);
        bad.enforced = false;
        let err = testing::run(&mut kv, &env, |tx| tx.add_constraint(c, &bad).map(|_| ())).err();
        let err = err.expect("must fail");
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(err.message, "UNIQUE constraints cannot be marked NOT ENFORCED");
        Ok(())
    }
}
