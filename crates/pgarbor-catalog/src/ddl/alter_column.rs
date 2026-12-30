//! ALTER TABLE column attributes and whole-relation alterations: SET/DROP DEFAULT, SET/DROP NOT
//! NULL, identity and generation, column storage/statistics options, RENAME TO, SET SCHEMA,
//! OWNER TO, SET (reloptions), SET LOGGED/UNLOGGED, REPLICA IDENTITY, ROW LEVEL SECURITY flags.
//! Lease CAT-15. PG sources: `commands/tablecmds.c` (`ATExecColumnDefault`, `ATExecSetNotNull`,
//! `ATExecDropNotNull`, `ATExecAddIdentity`, `ATExecSetIdentity`, `ATExecDropIdentity`,
//! `ATExecSetExpression`, `ATExecDropExpression`, `ATExecSetStatistics`, `ATExecSetOptions`,
//! `ATExecSetStorage`, `ATExecSetRelOptions`, `ATExecReplicaIdentity`, `RenameRelation`,
//! `AlterTableNamespace`, `ATExecChangeOwner`), `commands/sequence.c` (`DefineSequence` for
//! identity), `catalog/pg_constraint.c`.
//!
//! Every function: relation owner required (`require_owner`), relation-kind check
//! (`errors::alter_action_not_supported`), column lookup (`errors::column_of_relation_does_not_exist`,
//! system columns -> `errors::cannot_alter_system_column`).
//!
//! ## Column functions
//! - [`set_column_default`]: `Some(expr)` stores `ColumnDefault{oid (reuse existing attrdef OID if
//!   one exists, else new), expr}` with `depends_on` (self placeholder rewritten); `None` = DROP
//!   DEFAULT (no-op without error when none). Refused on identity columns (42P16 `column "id" of
//!   relation "t" is an identity column` HINT `Use ALTER TABLE ... ALTER COLUMN ... DROP IDENTITY
//!   instead.` - `errors::column_is_identity`) and generated columns (`errors::column_is_generated`
//!   with HINT `Use ALTER TABLE ... ALTER COLUMN ... SET EXPRESSION instead.` - oracle). Changing the
//!   default does not touch existing rows (no follow-up) and clears nothing else.
//! - [`set_not_null`] -> `ensure_not_null(.., validate = true)` (creates `t_a_not_null` unless one
//!   exists; queues `ValidateNotNull`). Views etc. are rejected by the kind check.
//! - [`drop_not_null`]: refuses primary-key columns (`errors::column_in_primary_key`, 42P16
//!   `column "id" is in a primary key`), identity columns (`errors::column_is_identity` HINT `Use
//!   ALTER TABLE ... ALTER COLUMN ... DROP IDENTITY instead.`); removes the NOT NULL constraint row
//!   and clears `Column::not_null`; no-op when the column is nullable.
//! - [`add_identity`] (ADD GENERATED ALWAYS|BY DEFAULT AS IDENTITY, oracle-verified order of checks):
//!   column must already be NOT NULL (42P16 `errors::identity_requires_not_null`: `column "a" of
//!   relation "t" must be declared NOT NULL before identity can be added`), must not be identity
//!   already (55000 `errors::column_already_identity`), must have no default
//!   (`errors::column_already_has_default`), must not be generated, and its type must be
//!   smallint/integer/bigint (22023 `errors::identity_bad_type`; domains over them are rejected too).
//!   Creates the identity sequence `t_id_seq` (`identity = true`, owned_by) with
//!   `SequenceOptions` from the spec (type from the column) and sets `Column::identity`. Queues
//!   `CreateSequenceState`. Existing rows are NOT backfilled by PG here (NULLs are impossible
//!   because the column is NOT NULL, so values already exist).
//! - [`set_identity`]: SET GENERATED ALWAYS|BY DEFAULT and/or sequence options (RESTART -> `RestartSequence`
//!   follow-up); not an identity column -> `errors::column_not_identity`.
//! - [`drop_identity`]: removes the identity and its sequence (via `drop_objects`); not identity ->
//!   `errors::column_not_identity`, or with `missing_ok` NOTICE `errors::column_not_identity_skipping`.
//!   NOT NULL stays.
//! - [`set_generation_expression`] (SET EXPRESSION AS (expr), PG 17+) / [`drop_expression`]
//!   (DROP EXPRESSION: generated column becomes plain column keeping stored values; on a VIRTUAL
//!   column rows are rewritten: `RewriteTable`; STORED -> no rewrite). Non-generated column ->
//!   42P16 `errors::column_not_generated` (`column "x" of relation "t" is not a generated column`),
//!   or NOTICE `errors::column_not_generated_skipping` (`..., skipping`) with `missing_ok`.
//! - [`set_column_attribute`]: STATISTICS n (-1 = default; 22023 `statistics target 10001 is too
//!   high` DETAIL? > 10000 clamps with WARNING `lowering statistics target to 10000`), STORAGE
//!   (`plain|external|extended|main`, `Column::storage`; 42804 `column data type integer can only
//!   have storage PLAIN` when invalid for the type), COMPRESSION, per-column options `SET (n_distinct = 5)`
//!   (`Column::options`; only `n_distinct`/`n_distinct_inherited` known: 22023 `unrecognized
//!   parameter "x"`).
//!
//! ## Relation functions
//! - [`rename_relation`]: ALTER TABLE/VIEW/MATERIALIZED VIEW/SEQUENCE/INDEX/TYPE-relation RENAME TO.
//!   Owner; new name free in the namespace (42P07 `relation "x" already exists`; also the rowtype
//!   name must be free: 42710 `type "x" already exists`); builtin relations: 42501 system-catalog
//!   permission; index/sequence owned by constraint/column allowed (index rename also renames its
//!   constraint, see `ddl::index`). The array type name is re-chosen (`_new`, stored in
//!   `array_type_name` only if non-canonical). Stored expressions that mention the relation
//!   (`nextval('old_seq'::regclass)` after renaming a sequence, views selecting from a renamed table)
//!   are rewritten via `rewriter` with `NameChange::Relation`. Constraint and index names do NOT
//!   change (oracle).
//! - [`set_relation_schema`]: ALTER ... SET SCHEMA. Owner; CREATE on the target schema; name free
//!   there (42P07); not into/out of pg_catalog/pg_toast (0A000 `cannot move objects into or out
//!   of temporary schemas`/`system schemas`: use 42501 system-catalog wording); moves the
//!   relation, its indexes, owned sequences (`Sequence::owned_by`), constraints
//!   (`Constraint::namespace`) and rowtype/array type (derived). Identity sequences refuse an
//!   independent move (`errors::cannot_alter_identity_sequence`). Rewrite stored text that prints
//!   the schema qualifier through `rewriter` (`NameChange::RelationSchema`). Same-schema move is a
//!   no-op.
//! - [`alter_relation_owner`]: new owner must exist; caller must be superuser or (owner and member
//!   of the new owner); changes `owner` of the relation, its indexes and its owned/identity sequences,
//!   and rewrites ACL entries (`acl::aclnewowner`, CAT-22) if an explicit ACL exists; relation kinds:
//!   table, view, matview, sequence, composite type; NOT index (`errors::wrong_object_type...`: 42809
//!   `cannot change owner of index "i"` HINT `Change the ownership of the index's table instead.`) and
//!   not identity/owned sequences (`errors::cannot_alter_identity_sequence("change ownership", ..)`).
//! - [`set_relation_options`]: `reloptions` SET/RESET for tables: known `fillfactor` (10..100),
//!   `autovacuum_enabled` and other `autovacuum_*`/`toast.*` (accepted and stored), `parallel_workers`,
//!   `user_catalog_table`; unknown -> 22023 `unrecognized parameter "x"`; views accept
//!   `security_barrier`, `security_invoker`, `check_option`.
//! - [`set_persistence`]: SET LOGGED / UNLOGGED (stores `Persistence`; no follow-up).
//! - [`set_replica_identity`]: DEFAULT/FULL/NOTHING/USING INDEX (index must be unique, non-partial,
//!   all columns NOT NULL, belong to the table: 42809 `"i" is not an index for table "t"`, 55000
//!   `cannot use non-unique index "i" as replica identity` ...).
//! - [`set_row_security`]: ENABLE/DISABLE/FORCE/NO FORCE ROW LEVEL SECURITY flags only (policies are
//!   unsupported: `CREATE POLICY` is the binder's 0A000).
//!
//! ## Deviations from the lease text (verified against the PG 18.6 source and the recorded oracle
//! transcripts in `tests/expected`, which win over the prose above)
//! - `column "x" of relation "t" is an identity column` / `is a generated column` are SQLSTATE 42601
//!   (the HINT is attached only to the SET DEFAULT / DROP DEFAULT forms PG attaches it to; `DROP NOT
//!   NULL` on an identity column has no hint).
//! - `must be declared NOT NULL before identity can be added`, `already has a default value` and
//!   `is not a generated column` are 55000.
//! - `DROP EXPRESSION` on a VIRTUAL generated column is 0A000 `ALTER TABLE / DROP EXPRESSION is not
//!   supported for virtual generated columns` (DETAIL names the column), even with `IF EXISTS`.
//! - `SET STORAGE` with a non-PLAIN mode on a non-toastable type is 0A000.
//! - `ALTER INDEX ... OWNER TO` on a plain index is a no-op with WARNING 42809 `cannot change owner of
//!   index "i"` (HINT `Change the ownership of the index's table instead.`), as PG 18 does.
//! - An owned (serial or identity) sequence refuses `SET SCHEMA` / `OWNER TO` on its own with 0A000
//!   `cannot move an owned sequence into another schema` / `cannot change owner of sequence "s"` and
//!   DETAIL `Sequence "s" is linked to table "t".`
use super::common::is_system_column_name;
use super::ext_am::HEAP_OF_PARTITIONED;
use super::spec::*;
use crate::acl;
use crate::errors;
use crate::model::relation::ATTRIBUTE_VERSION_OPTION;
use crate::model::*;
use crate::naming;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::{names, registry};

/// Column attribute altered by [`CatalogTxn::set_column_attribute`].
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColumnAttribute {
    /// `SET STATISTICS n` (-1 = default).
    Statistics(i32),
    /// `SET STORAGE x` (b'p' plain, b'e' external, b'm' main, b'x' extended).
    Storage(u8),
    /// `SET COMPRESSION x` (b'p', b'l', or 0 = default).
    Compression(u8),
    /// `SET (opt = value, ...)`.
    Options(Vec<String>),
    /// `RESET (opt, ...)`.
    ResetOptions(Vec<String>),
}

/// New replica identity setting.
// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplicaIdentitySetting {
    Default,
    Full,
    Nothing,
    UsingIndex(Oid),
}

// ---------------------------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------------------------

/// Plural used by `ALTER action ... cannot be performed on relation` DETAIL lines.
pub(crate) fn kind_plural(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table => "tables",
        RelKind::PartitionedTable => "partitioned tables",
        RelKind::View => "views",
        RelKind::MatView => "materialized views",
        RelKind::Sequence => "sequences",
        RelKind::Index => "indexes",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        RelKind::Toast => "TOAST tables",
    }
}

/// 42601 `column "c" of relation "t" is an identity column` (+ HINT only for DROP DEFAULT).
fn identity_column_error(col: &str, rel: &str, with_hint: bool) -> PgError {
    let e = PgError::new(SqlState::SYNTAX_ERROR, format!("column \"{col}\" of relation \"{rel}\" is an identity column"));
    if with_hint {
        e.with_hint("Use ALTER TABLE ... ALTER COLUMN ... DROP IDENTITY instead.")
    } else {
        e
    }
}

/// 42601 `column "c" of relation "t" is a generated column` (+ optional HINT).
fn generated_column_error(col: &str, rel: &str, hint: Option<&str>) -> PgError {
    let e = PgError::new(SqlState::SYNTAX_ERROR, format!("column \"{col}\" of relation \"{rel}\" is a generated column"));
    match hint {
        Some(h) => e.with_hint(h),
        None => e,
    }
}

/// The identity property of a partition's column follows the partitioned table (42P16 `msg`).
fn refuse_partition(rel: &Relation, msg: &str) -> Result<()> {
    if rel.partition_of.is_some() {
        return Err(PgError::new(SqlState::INVALID_TABLE_DEFINITION, msg));
    }
    Ok(())
}

/// 55000 `column "c" of relation "t" is not a generated column`.
fn not_generated_error(col: &str, rel: &str) -> PgError {
    PgError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!("column \"{col}\" of relation \"{rel}\" is not a generated column"),
    )
}

fn warning(state: SqlState, msg: String) -> PgError {
    PgError::new(state, msg).with_severity(Severity::Warning)
}

/// Locate a visible column. System-column names are refused (`cannot alter system column`) on kinds
/// that have system columns; everything else unknown is 42703.
fn find_column(rel: &Relation, column: &str) -> Result<usize> {
    if rel.kind.has_system_columns() && is_system_column_name(column) {
        return Err(errors::cannot_alter_system_column(column));
    }
    rel.columns
        .iter()
        .position(|c| !c.dropped && c.name == column)
        .ok_or_else(|| errors::column_of_relation_does_not_exist(column, &rel.name))
}

/// Temporary schemas (`pg_temp_N`, `pg_toast_temp_N`).
fn is_temp_schema_name(name: &str) -> bool {
    name.starts_with("pg_temp_") || name.starts_with("pg_toast_temp_")
}

/// Split a `name=value` option string; a bare `name` means `name=true` (PG `defGetString`).
fn split_option(s: &str) -> (String, String) {
    match s.split_once('=') {
        Some((n, v)) => (n.trim().to_string(), v.trim().to_string()),
        None => (s.trim().to_string(), "true".to_string()),
    }
}

/// PG `parse_bool_with_len`: unique prefixes of true/false/yes/no, on/off, 1/0.
fn parse_bool(value: &str) -> Option<bool> {
    let v = value.trim().to_ascii_lowercase();
    let len = v.len();
    if len == 0 {
        return None;
    }
    let prefix_of = |word: &str| word.starts_with(v.as_str());
    match v.as_bytes()[0] {
        b't' => prefix_of("true").then_some(true),
        b'f' => prefix_of("false").then_some(false),
        b'y' => prefix_of("yes").then_some(true),
        b'n' => prefix_of("no").then_some(false),
        b'o' => {
            if v == "on" {
                Some(true)
            } else if len >= 2 && prefix_of("off") {
                Some(false)
            } else {
                None
            }
        }
        b'1' => (len == 1).then_some(true),
        b'0' => (len == 1).then_some(false),
        _ => None,
    }
}

/// Type of a reloption.
#[derive(Clone, Copy, Debug)]
enum OptTy {
    Int(i64, i64),
    Real(f64, f64),
    Bool,
    Enum(&'static [&'static str]),
}

/// One known reloption; `toast` = also valid as `toast.<name>`.
#[derive(Clone, Copy, Debug)]
struct OptDef {
    name: &'static str,
    ty: OptTy,
    toast: bool,
}

const INT_MAX: i64 = i32::MAX as i64;

const VACUUM_INDEX_CLEANUP_VALUES: &[&str] = &["auto", "on", "off", "true", "false", "yes", "no", "1", "0"];

/// Reloptions of ordinary tables and materialized views (PG `RELOPT_KIND_HEAP` / `TOAST`).
const HEAP_OPTIONS: &[OptDef] = &[
    OptDef { name: "fillfactor", ty: OptTy::Int(10, 100), toast: false },
    OptDef { name: "toast_tuple_target", ty: OptTy::Int(128, 8160), toast: false },
    OptDef { name: "parallel_workers", ty: OptTy::Int(0, 1024), toast: false },
    OptDef { name: "user_catalog_table", ty: OptTy::Bool, toast: false },
    OptDef { name: "autovacuum_enabled", ty: OptTy::Bool, toast: true },
    OptDef { name: "vacuum_truncate", ty: OptTy::Bool, toast: true },
    OptDef { name: "vacuum_index_cleanup", ty: OptTy::Enum(VACUUM_INDEX_CLEANUP_VALUES), toast: true },
    OptDef { name: "autovacuum_vacuum_threshold", ty: OptTy::Int(0, INT_MAX), toast: true },
    OptDef { name: "autovacuum_vacuum_max_threshold", ty: OptTy::Int(-1, INT_MAX), toast: true },
    OptDef { name: "autovacuum_vacuum_insert_threshold", ty: OptTy::Int(-1, INT_MAX), toast: true },
    OptDef { name: "autovacuum_analyze_threshold", ty: OptTy::Int(0, INT_MAX), toast: false },
    OptDef { name: "autovacuum_vacuum_cost_limit", ty: OptTy::Int(1, 10000), toast: true },
    OptDef { name: "autovacuum_freeze_min_age", ty: OptTy::Int(0, 1_000_000_000), toast: true },
    OptDef { name: "autovacuum_multixact_freeze_min_age", ty: OptTy::Int(0, 1_000_000_000), toast: true },
    OptDef { name: "autovacuum_freeze_max_age", ty: OptTy::Int(100_000, 2_000_000_000), toast: true },
    OptDef { name: "autovacuum_multixact_freeze_max_age", ty: OptTy::Int(10_000, 2_000_000_000), toast: true },
    OptDef { name: "autovacuum_freeze_table_age", ty: OptTy::Int(0, 2_000_000_000), toast: true },
    OptDef { name: "autovacuum_multixact_freeze_table_age", ty: OptTy::Int(0, 2_000_000_000), toast: true },
    OptDef { name: "log_autovacuum_min_duration", ty: OptTy::Int(-1, INT_MAX), toast: true },
    OptDef { name: "autovacuum_vacuum_cost_delay", ty: OptTy::Real(0.0, 100.0), toast: true },
    OptDef { name: "autovacuum_vacuum_scale_factor", ty: OptTy::Real(0.0, 100.0), toast: true },
    OptDef { name: "autovacuum_vacuum_insert_scale_factor", ty: OptTy::Real(0.0, 100.0), toast: true },
    OptDef { name: "autovacuum_analyze_scale_factor", ty: OptTy::Real(0.0, 100.0), toast: false },
];

/// Per-attribute options (`attoptions`).
const ATTRIBUTE_OPTIONS: &[OptDef] = &[
    OptDef { name: "n_distinct", ty: OptTy::Real(-1.0, f64::MAX), toast: false },
    OptDef { name: "n_distinct_inherited", ty: OptTy::Real(-1.0, f64::MAX), toast: false },
];

/// Tablespace options (`spcoptions`).
const TABLESPACE_OPTIONS: &[OptDef] = &[
    OptDef { name: "random_page_cost", ty: OptTy::Real(0.0, f64::MAX), toast: false },
    OptDef { name: "seq_page_cost", ty: OptTy::Real(0.0, f64::MAX), toast: false },
    OptDef { name: "effective_io_concurrency", ty: OptTy::Int(0, 1000), toast: false },
    OptDef { name: "maintenance_io_concurrency", ty: OptTy::Int(0, 1000), toast: false },
];

/// Validate `value` against `ty` with PG's reloption wording.
fn check_option_value(name: &str, value: &str, ty: &OptTy) -> Result<()> {
    let invalid = |what: &str| {
        PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for {what} option \"{name}\": {value}"))
    };
    match ty {
        OptTy::Bool => {
            if parse_bool(value).is_none() {
                return Err(invalid("boolean"));
            }
        }
        OptTy::Int(min, max) => {
            let n = i64::from(crate::index_am::parse_reloption_int(value).ok_or_else(|| invalid("integer"))?);
            if n < *min || n > *max {
                return Err(errors::option_out_of_bounds(value, name, &min.to_string(), &max.to_string()));
            }
        }
        OptTy::Real(min, max) => {
            let f: f64 = value.trim().parse().map_err(|_| invalid("floating point"))?;
            if f.is_nan() {
                return Err(invalid("floating point"));
            }
            if f < *min || f > *max {
                return Err(errors::option_out_of_bounds(value, name, &format!("{:.6}", *min), &format!("{:.6}", *max)));
            }
        }
        OptTy::Enum(allowed) => {
            let v = value.trim().to_ascii_lowercase();
            if !allowed.iter().any(|a| *a == v) {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid value for enum option \"{name}\": {value}"),
                )
                .with_detail("Valid values are \"auto\", \"on\", \"off\"."));
            }
        }
    }
    Ok(())
}

/// Validate one heap storage parameter for `CREATE TABLE ... WITH (name = value)` (PG `heap_reloptions`):
/// the names, types and ranges of `ALTER TABLE ... SET (..)` (`HEAP_OPTIONS`), with the same messages.
pub fn check_heap_option(full_name: &str, value: &str) -> Result<()> {
    validate_option(HEAP_OPTIONS, full_name, value)
}

/// Validate the storage parameters `(name, value)` of `CREATE TABLE .. WITH (..)`: those of the table, then those
/// of its TOAST table (`toast.name`), each in the order written.
pub fn check_heap_options(options: &[(String, String)]) -> Result<()> {
    check_options(HEAP_OPTIONS, options)
}

fn check_options(defs: &[OptDef], options: &[(String, String)]) -> Result<()> {
    for (name, _) in options {
        check_namespace(name)?;
    }
    for of_toast in [false, true] {
        let mut seen: Vec<&str> = Vec::new();
        for (name, value) in options.iter().filter(|(name, _)| name.contains('.') == of_toast) {
            if seen.contains(&name.as_str()) {
                let base = name.split_once('.').map_or(name.as_str(), |(_, base)| base);
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("parameter \"{base}\" specified more than once"),
                ));
            }
            validate_option(defs, name, value)?;
            seen.push(name);
        }
    }
    Ok(())
}

/// The namespace of a storage parameter `namespace.name` can only be `toast`.
fn check_namespace(full_name: &str) -> Result<()> {
    match full_name.split_once('.') {
        Some((n, _)) if n != "toast" => Err(errors::unrecognized_parameter_namespace(n)),
        _ => Ok(()),
    }
}

/// `RESET (name = value)` gets through the grammar and is refused here (PG `transformRelOptions`).
pub(super) fn refuse_reset_values(reset: &[String]) -> Result<()> {
    if reset.iter().any(|name| name.contains('=')) {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "RESET must not include values for parameters"));
    }
    Ok(())
}

/// Look `full_name` (`fillfactor`, `toast.autovacuum_enabled`) up in `defs` and validate `value`. Errors name the
/// parameter without its namespace.
fn validate_option(defs: &[OptDef], full_name: &str, value: &str) -> Result<()> {
    check_namespace(full_name)?;
    let (ns, base) = match full_name.split_once('.') {
        Some((n, b)) => (Some(n), b),
        None => (None, full_name),
    };
    let def = defs.iter().find(|d| d.name == base && (ns.is_none() || d.toast));
    match def {
        Some(d) => check_option_value(base, value, &d.ty),
        None => Err(errors::unrecognized_parameter(base)),
    }
}

/// Apply and validate heap reloptions for tables and materialized views.
pub(super) fn merge_heap_options(existing: &[String], set: &[String], reset: &[String]) -> Result<Vec<String>> {
    merge_options(HEAP_OPTIONS, existing, set, reset)
}

/// [`merge_heap_options`] for `CREATE TABLESPACE .. WITH` and `ALTER TABLESPACE .. SET | RESET`.
pub(super) fn merge_tablespace_options(existing: &[String], set: &[String], reset: &[String]) -> Result<Vec<String>> {
    // No parameter of a tablespace is in a namespace, not even in `toast`.
    let namespace = |o: &String| split_option(o).0.split_once('.').map(|(namespace, _)| namespace.to_string());
    if let Some(namespace) = set.iter().chain(reset).find_map(namespace) {
        return Err(errors::unrecognized_parameter_namespace(&namespace));
    }
    merge_options(TABLESPACE_OPTIONS, existing, set, reset)
}

/// Apply `set` (validated, deduplicated) and `reset` to a stored `name=value` list, PG
/// `transformRelOptions`: replaced options move to the end, reset names disappear.
fn merge_options(defs: &[OptDef], existing: &[String], set: &[String], reset: &[String]) -> Result<Vec<String>> {
    refuse_reset_values(reset)?;
    let parsed: Vec<(String, String)> = set.iter().map(|s| split_option(s)).collect();
    check_options(defs, &parsed)?;
    let mut out: Vec<String> = Vec::with_capacity(existing.len() + parsed.len());
    for e in existing {
        let (n, _) = split_option(e);
        if parsed.iter().any(|(pn, _)| *pn == n) || reset.iter().any(|r| r.trim() == n) {
            continue;
        }
        out.push(e.clone());
    }
    for (n, v) in parsed {
        out.push(format!("{n}={v}"));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// CatalogTxn operations
// ---------------------------------------------------------------------------------------------

impl<'a> CatalogTxn<'a> {
    /// Common front matter of every ALTER TABLE sub-command (PG `RangeVarCallbackForAlterRelation` +
    /// `ATSimplePermissions`): owner, system-catalog protection, relation kind. Returns a copy of the
    /// relation.
    fn alter_target(&mut self, oid: Oid, allowed: &[RelKind], action: &str) -> Result<Relation> {
        let snap = self.snapshot()?;
        let (name, kind) = match snap.class_identity(oid) {
            Some((_, n, k)) => (n.to_string(), k),
            None => return Err(errors::cache_lookup_failed("relation", oid)),
        };
        self.require_owner(&ObjectAddress::relation(oid))?;
        if self.is_system_class(oid) {
            return Err(errors::system_catalog_permission(&name));
        }
        if !allowed.contains(&kind) {
            return Err(errors::alter_action_not_supported(action, &name, kind_plural(kind)));
        }
        match snap.relation(oid) {
            Some(r) => Ok(r.clone()),
            None => Err(errors::alter_action_not_supported(action, &name, kind_plural(kind))),
        }
    }

    /// Views, policies, rules and SQL-standard routine bodies hold whole queries. After a relation or column
    /// was renamed or moved, print again those that `affected` picks (given the relation or routine they
    /// belong to and what they depend on). Their text still binds in `old`, the catalog before the change.
    pub(super) fn rewrite_dependent_queries(
        &mut self,
        old: &crate::env::CatalogEnv,
        affected: &dyn Fn(Oid, &[ObjectAddress]) -> bool,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let new = self.env()?;
        let mut updated: Vec<CatalogObject> = Vec::new();
        for r in self.data.relations.values().filter(|r| r.view.is_some() || !r.policies.is_empty() || !r.rules.is_empty()) {
            let mut n = r.clone();
            let policies = n.policies.iter_mut().flat_map(|p| [&mut p.using, &mut p.with_check]).flatten();
            for e in n.view.iter_mut().map(|v| &mut v.query).chain(policies) {
                if affected(r.oid, &e.depends_on) {
                    *e = rewriter.rewrite_query(r.oid, e, old, &new)?;
                }
            }
            for rule in n.rules.iter_mut().filter(|rule| affected(r.oid, &rule.depends_on)) {
                *rule = rewriter.rewrite_rule(r.oid, rule, old, &new)?;
            }
            if n != *r {
                updated.push(CatalogObject::Relation(n));
            }
        }
        for f in self.data.functions.values() {
            let Some(body) = f.sql_body.as_ref().filter(|body| affected(f.oid, &body.depends_on)) else { continue };
            let sql_body = Some(rewriter.rewrite_routine_body(f, body, old, &new)?);
            if sql_body != f.sql_body {
                updated.push(CatalogObject::Function(Function { sql_body, ..f.clone() }));
            }
        }
        for o in updated {
            self.put(o)?;
        }
        Ok(())
    }

    /// After `table` or its children gained or lost a column: print the queries over them again, so that
    /// a column alias list in their text covers the columns there are now (PG prints it on every read).
    pub fn reprint_queries_over(
        &mut self,
        old: &crate::env::CatalogEnv,
        table: Oid,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let tables = self.snapshot()?.inheritance_tree(table);
        let over = |_, on: &[ObjectAddress]| on.iter().any(|d| d.class == ObjClass::Relation && tables.contains(&d.oid));
        self.rewrite_dependent_queries(old, &over, rewriter)
    }

    /// Re-deparse every stored expression that depends on one of `targets` (any sub-id) through
    /// `rewriter`, against the catalog AFTER the change was applied. Policies, rules and routine bodies are
    /// printed again by [`CatalogTxn::rewrite_dependent_queries`] or [`CatalogTxn::rewrite_statement_texts`]
    /// instead, and so are views after a relation was renamed or moved.
    pub(crate) fn rewrite_dependents(
        &mut self,
        targets: &[ObjectAddress],
        change: &NameChange,
        rewriter: &dyn ExprRewriter,
    ) -> Result<()> {
        let env = self.env()?;
        let views = !matches!(change, NameChange::Relation { .. } | NameChange::RelationSchema { .. });
        let hits = |e: &StoredExpr| {
            e.depends_on.iter().any(|d| targets.iter().any(|t| d.class == t.class && d.oid == t.oid))
        };
        let rw = |e: &StoredExpr| -> Result<Option<StoredExpr>> {
            if hits(e) {
                rewriter.rewrite(e, change, &env).map(Some)
            } else {
                Ok(None)
            }
        };
        let mut updated: Vec<CatalogObject> = Vec::new();

        for r in self.data.relations.values() {
            let mut nr: Option<Relation> = None;
            for (i, c) in r.columns.iter().enumerate() {
                if let Some(d) = &c.default
                    && let Some(ne) = rw(&d.expr)? {
                        let target = nr.get_or_insert_with(|| r.clone());
                        if let Some(cd) = target.columns[i].default.as_mut() {
                            cd.expr = ne;
                        }
                    }
            }
            if let Some(v) = r.view.as_ref().filter(|_| views)
                && let Some(ne) = rw(&v.query)? {
                    let target = nr.get_or_insert_with(|| r.clone());
                    if let Some(vv) = target.view.as_mut() {
                        vv.query = ne;
                    }
                }
            if let Some(pk) = &r.partition_key {
                for (i, e) in pk.exprs.iter().enumerate() {
                    if let Some(ne) = rw(e)? {
                        let target = nr.get_or_insert_with(|| r.clone());
                        if let Some(p) = target.partition_key.as_mut() {
                            p.exprs[i] = ne;
                        }
                    }
                }
            }
            if let Some(n) = nr {
                updated.push(CatalogObject::Relation(n));
            }
        }

        for c in self.data.constraints.values() {
            if let Some(ch) = &c.check
                && let Some(ne) = rw(ch)? {
                    let mut n = c.clone();
                    n.check = Some(ne);
                    updated.push(CatalogObject::Constraint(n));
                }
        }

        for ix in self.data.indexes.values() {
            let mut ni: Option<Index> = None;
            for (i, k) in ix.keys.iter().enumerate() {
                if let Some(e) = &k.expr
                    && let Some(ne) = rw(e)? {
                        let target = ni.get_or_insert_with(|| ix.clone());
                        target.keys[i].expr = Some(ne);
                    }
            }
            if let Some(p) = &ix.predicate
                && let Some(ne) = rw(p)? {
                    let target = ni.get_or_insert_with(|| ix.clone());
                    target.predicate = Some(ne);
                }
            if let Some(n) = ni {
                updated.push(CatalogObject::Index(n));
            }
        }

        for t in self.data.types.values() {
            if let TypeDef::Domain { default: Some(d), .. } = &t.def
                && let Some(ne) = rw(d)? {
                    let mut n = t.clone();
                    if let TypeDef::Domain { default, .. } = &mut n.def {
                        *default = Some(ne);
                    }
                    updated.push(CatalogObject::Type(n));
                }
        }

        for f in self.data.functions.values() {
            let mut nf: Option<Function> = None;
            for (i, a) in f.args.iter().enumerate() {
                if let Some(d) = &a.default
                    && let Some(ne) = rw(d)? {
                        let target = nf.get_or_insert_with(|| f.clone());
                        target.args[i].default = Some(ne);
                    }
            }
            if let Some(n) = nf {
                updated.push(CatalogObject::Function(n));
            }
        }

        for o in updated {
            self.put(o)?;
        }
        self.rewrite_trigger_conditions(&hits, change, rewriter, &env)
    }
}

#[path = "alter_column_ops.rs"]
mod alter_column_ops;
#[path = "alter_column_rel.rs"]
mod alter_column_rel;
#[path = "alter_column_rel_more.rs"]
mod alter_column_rel_more;
#[cfg(test)]
#[path = "alter_column_tests.rs"]
mod alter_column_tests;
