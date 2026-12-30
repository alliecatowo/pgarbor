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
use crate::data::CatalogData;
use crate::env::CatalogEnv;
use crate::index_am;
use crate::errors;
use crate::model::*;
use crate::naming::{self, IndexKeySource};
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::ops::{self, OperCandidate};
use pgarbor_types::catalog_data::CastContext;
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

struct IndexConstraintParams<'a> {
    columns: &'a [String],
    include: &'a [String],
    primary: bool,
    nulls_not_distinct: bool,
    existing: Option<Oid>,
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

    /// PRIMARY KEY / UNIQUE: NOT NULL constraints (PK), the backing index and the constraint row.
    fn con_add_index_constraint(
        &mut self,
        table: Oid,
        spec: &ConstraintSpec,
        p: &IndexConstraintParams<'_>,
        creating: bool,
    ) -> Result<Vec<Oid>> {
        let IndexConstraintParams { columns, include, primary, nulls_not_distinct, existing } = *p;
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

#[path = "constraint_add.rs"]
mod constraint_add;
#[path = "constraint_fk.rs"]
mod constraint_fk;
#[path = "constraint_ops.rs"]
mod constraint_ops;
#[cfg(test)]
#[path = "constraint_tests.rs"]
mod tests;
