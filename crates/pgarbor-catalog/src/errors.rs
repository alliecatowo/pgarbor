//! Every user-facing catalog error and notice, worded exactly as PostgreSQL 18.6 (each constructor
//! was checked against the oracle; the comment shows the oracle output). ALL catalog leases build
//! errors through these constructors so wording stays consistent. Fully implemented, frozen (v1).
//!
//! Conventions:
//! - Object names in messages are the bare (unquoted) names PG prints inside `"..."`.
//! - Object descriptions (`table t`, `view zz_scratch.v`, `column b of table t`,
//!   `default value for column id of table t`, `constraint t_pkey on table t`) come from
//!   `crate::describe` (PG `getObjectDescription`): schema-qualified only when the object is not
//!   visible in the search path.
//! - Notices are `PgError`s with severity Notice (SQLSTATE as shown by PG: `00000` for the
//!   "does not exist, skipping" family, the duplicate-object code for "already exists, skipping").
use pgarbor_common::{Oid, PgError, Severity, SqlState};

fn qualified(schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(s) => format!("{s}.{name}"),
        None => name.to_string(),
    }
}

fn notice(state: SqlState, msg: String) -> PgError {
    PgError::new(state, msg).with_severity(Severity::Notice)
}

// ---------------------------------------------------------------- relations

/// 42P01 `relation "nosuch" does not exist` / `relation "nos.x" does not exist`.
pub fn relation_does_not_exist(schema: Option<&str>, name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_TABLE, format!("relation \"{}\" does not exist", qualified(schema, name)))
}

/// Kind-specific "does not exist" used by DROP/ALTER <kind>:
/// `table "nosuch" does not exist` (42P01), `view ...` (42P01), `materialized view ...` (42P01),
/// `sequence ...` (42P01), `index "nosuch" does not exist` (**42704**), `type "nosuch" does not exist`
/// (42704; also used for DROP DOMAIN), `foreign table ...` (42P01).
pub fn kind_does_not_exist(kind_word: &str, schema: Option<&str>, name: &str) -> PgError {
    let state = match kind_word {
        "index" | "type" => SqlState::UNDEFINED_OBJECT,
        _ => SqlState::UNDEFINED_TABLE,
    };
    PgError::new(state, format!("{kind_word} \"{}\" does not exist", qualified(schema, name)))
}

/// NOTICE 00000 `table "nosuch" does not exist, skipping` (DROP ... IF EXISTS; also `index`,
/// `view`, `sequence`, `type`, `materialized view`). When the SCHEMA is missing PG instead says
/// [`schema_does_not_exist_skipping`].
pub fn kind_does_not_exist_skipping(kind_word: &str, schema: Option<&str>, name: &str) -> PgError {
    notice(
        SqlState::SUCCESSFUL_COMPLETION,
        format!("{kind_word} \"{}\" does not exist, skipping", qualified(schema, name)),
    )
}

/// 42P07 `relation "t" already exists`.
pub fn relation_already_exists(name: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_TABLE, format!("relation \"{name}\" already exists"))
}

/// NOTICE 42P07 `relation "t" already exists, skipping` (CREATE ... IF NOT EXISTS).
pub fn relation_already_exists_skipping(name: &str) -> PgError {
    notice(SqlState::DUPLICATE_TABLE, format!("relation \"{name}\" already exists, skipping"))
}

/// 42809 `"t" is not a view` + HINT `Use DROP TABLE to remove a table.`
/// `expected_word`: `table`, `view`, `materialized view`, `index`, `sequence`, `composite type`,
/// `foreign table`. `actual`: the object's real kind, giving the hint
/// (`DROP TABLE`/`a table`, `DROP VIEW`/`a view`, `DROP MATERIALIZED VIEW`/`a materialized view`,
/// `DROP INDEX`/`an index`, `DROP SEQUENCE`/`a sequence`, `DROP TYPE`/`a type` for composite types,
/// `DROP FOREIGN TABLE`/`a foreign table`).
/// Oracle: `"zz_i" is not a table` HINT `Use DROP INDEX to remove an index.`;
/// `"zz_c" is not a table` HINT `Use DROP TYPE to remove a type.`
pub fn wrong_object_type_for_drop(name: &str, expected_word: &str, actual: crate::model::RelKind) -> PgError {
    use crate::model::RelKind;
    let (cmd, what) = match actual {
        RelKind::Table | RelKind::PartitionedTable => ("DROP TABLE", "a table"),
        RelKind::View => ("DROP VIEW", "a view"),
        RelKind::MatView => ("DROP MATERIALIZED VIEW", "a materialized view"),
        RelKind::Index | RelKind::PartitionedIndex => ("DROP INDEX", "an index"),
        RelKind::Sequence => ("DROP SEQUENCE", "a sequence"),
        RelKind::CompositeType => ("DROP TYPE", "a type"),
        RelKind::ForeignTable => ("DROP FOREIGN TABLE", "a foreign table"),
        RelKind::Toast => ("DROP TABLE", "a table"),
    };
    let article_word = if expected_word.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{name}\" is not {article_word} {expected_word}"))
        .with_hint(format!("Use {cmd} to remove {what}."))
}

/// 42809 `"v" is not a table` (generic, no hint): used outside DROP, e.g. `TRUNCATE v`,
/// `CREATE INDEX ON v` (PG: `cannot create index on relation "v"` + DETAIL
/// `This operation is not supported for views.` — use [`operation_not_supported_for`] there).
pub fn not_a(name: &str, expected_word: &str) -> PgError {
    let article = if expected_word.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{name}\" is not {article} {expected_word}"))
}

/// 42809 `ALTER action ADD COLUMN cannot be performed on relation "v"` + DETAIL
/// `This operation is not supported for views.` (`kind_plural`: `views`, `sequences`, `indexes`,
/// `materialized views`, `composite types`, `tables`, `partitioned tables`, `foreign tables`).
pub fn alter_action_not_supported(action: &str, rel: &str, kind_plural: &str) -> PgError {
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("ALTER action {action} cannot be performed on relation \"{rel}\""))
        .with_detail(format!("This operation is not supported for {kind_plural}."))
}

/// 42809 `cannot create index on relation "v"` style (`what` = `cannot create index on relation "v"`)
/// + DETAIL `This operation is not supported for views.`
pub fn operation_not_supported_for(what: &str, kind_plural: &str) -> PgError {
    PgError::new(SqlState::WRONG_OBJECT_TYPE, what.to_string())
        .with_detail(format!("This operation is not supported for {kind_plural}."))
}

/// 42501 `permission denied: "pg_class" is a system catalog` (ALTER/DROP of a system relation).
pub fn system_catalog_permission(name: &str) -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied: \"{name}\" is a system catalog"))
}

/// 42501 `permission denied to create "pg_catalog.x"` + DETAIL
/// `System catalog modifications are currently disallowed.`
pub fn system_catalog_create_denied(schema: &str, name: &str) -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to create \"{schema}.{name}\""))
        .with_detail("System catalog modifications are currently disallowed.")
}

// ---------------------------------------------------------------- schemas

/// 3F000 `schema "nos" does not exist`.
pub fn schema_does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_SCHEMA_NAME, format!("schema \"{name}\" does not exist"))
}

/// NOTICE 00000 `schema "nos" does not exist, skipping` (DROP SCHEMA IF EXISTS, and
/// DROP TABLE IF EXISTS nos.x when the schema is missing).
pub fn schema_does_not_exist_skipping(name: &str) -> PgError {
    notice(SqlState::SUCCESSFUL_COMPLETION, format!("schema \"{name}\" does not exist, skipping"))
}

/// 42P06 `schema "s" already exists`.
pub fn schema_already_exists(name: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_SCHEMA, format!("schema \"{name}\" already exists"))
}

/// 23505 of the unique index `index` of the system catalog `table`; `detail` names the key.
pub fn catalog_key_exists(table: &str, index: &str, detail: String) -> PgError {
    PgError::new(SqlState::UNIQUE_VIOLATION, format!("duplicate key value violates unique constraint \"{index}\""))
        .with_detail(detail)
        .with_table("pg_catalog", table)
        .with_constraint(index)
}

/// 23505 for `CREATE SCHEMA name` when another transaction committed the name while this statement
/// waited for the catalog lock. PG checks the name against the statement's snapshot before it inserts
/// the `pg_namespace` row, so the clash surfaces at the unique index, not as 42P06.
pub fn schema_name_committed_while_waiting(name: &str) -> PgError {
    catalog_key_exists("pg_namespace", "pg_namespace_nspname_index", format!("Key (nspname)=({name}) already exists."))
}

/// [`schema_name_committed_while_waiting`] for a name in `pg_type` (tables, views and types, which
/// insert their type row first) or `pg_class` (sequences).
pub fn object_name_committed_while_waiting(catalog: &str, prefix: &str, name: &str, namespace: Oid) -> PgError {
    let constraint = format!("{catalog}_{prefix}name_nsp_index");
    PgError::new(SqlState::UNIQUE_VIOLATION, format!("duplicate key value violates unique constraint \"{constraint}\""))
        .with_detail(format!("Key ({prefix}name, {prefix}namespace)=({name}, {namespace}) already exists."))
        .with_table("pg_catalog", catalog)
        .with_constraint(&constraint)
}

/// NOTICE 42P06 `schema "s" already exists, skipping`.
pub fn schema_already_exists_skipping(name: &str) -> PgError {
    notice(SqlState::DUPLICATE_SCHEMA, format!("schema \"{name}\" already exists, skipping"))
}

/// 3F000 `no schema has been selected to create in`.
pub fn no_schema_selected() -> PgError {
    PgError::new(SqlState::INVALID_SCHEMA_NAME, "no schema has been selected to create in")
}

/// 42939 `unacceptable schema name "pg_x"` + DETAIL `The prefix "pg_" is reserved for system schemas.`
pub fn reserved_schema_name(name: &str) -> PgError {
    PgError::new(SqlState::RESERVED_NAME, format!("unacceptable schema name \"{name}\""))
        .with_detail("The prefix \"pg_\" is reserved for system schemas.")
}

// ---------------------------------------------------------------- types

/// 42704 `type "nosuchtype" does not exist`.
pub fn type_does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("type \"{name}\" does not exist"))
}

/// 42710 `type "mood" already exists`. With `relation_hint` (the name clashes with a relation's
/// rowtype) adds HINT `A relation has an associated type of the same name, so you must use a name
/// that doesn't conflict with any existing type.`
pub fn type_already_exists(name: &str, relation_hint: bool) -> PgError {
    let e = PgError::new(SqlState::DUPLICATE_OBJECT, format!("type \"{name}\" already exists"));
    if relation_hint {
        e.with_hint("A relation has an associated type of the same name, so you must use a name that doesn't conflict with any existing type.")
    } else {
        e
    }
}

/// 42710 `enum label "a" already exists`.
pub fn enum_label_already_exists(label: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_OBJECT, format!("enum label \"{label}\" already exists"))
}

/// NOTICE 42710 `enum label "a" already exists, skipping`.
pub fn enum_label_already_exists_skipping(label: &str) -> PgError {
    notice(SqlState::DUPLICATE_OBJECT, format!("enum label \"{label}\" already exists, skipping"))
}

/// 22023 `"zz" is not an existing enum label`.
pub fn not_an_existing_enum_label(label: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("\"{label}\" is not an existing enum label"))
}

/// 42602 `invalid enum label "<label>"` + DETAIL `Labels must be 63 bytes or less.` (oracle)
pub fn invalid_enum_label(label: &str) -> PgError {
    PgError::new(SqlState::INVALID_NAME, format!("invalid enum label \"{label}\""))
        .with_detail("Labels must be 63 bytes or less.")
}

// ---------------------------------------------------------------- columns

/// 42703 `column "nosuch" does not exist` (RENAME COLUMN, key lists in PG use other wording).
pub fn column_does_not_exist(col: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_COLUMN, format!("column \"{col}\" does not exist"))
}

/// 42703 `column "nosuch" of relation "t" does not exist` (ALTER TABLE DROP/ALTER COLUMN).
pub fn column_of_relation_does_not_exist(col: &str, rel: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_COLUMN, format!("column \"{col}\" of relation \"{rel}\" does not exist"))
}

/// NOTICE 00000 `column "nosuch" of relation "t" does not exist, skipping`.
pub fn column_of_relation_does_not_exist_skipping(col: &str, rel: &str) -> PgError {
    notice(
        SqlState::SUCCESSFUL_COMPLETION,
        format!("column \"{col}\" of relation \"{rel}\" does not exist, skipping"),
    )
}

/// 42701 `column "a" of relation "t" already exists`.
pub fn column_already_exists(col: &str, rel: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_COLUMN, format!("column \"{col}\" of relation \"{rel}\" already exists"))
}

/// NOTICE 42701 `column "a" of relation "t" already exists, skipping`.
pub fn column_already_exists_skipping(col: &str, rel: &str) -> PgError {
    notice(SqlState::DUPLICATE_COLUMN, format!("column \"{col}\" of relation \"{rel}\" already exists, skipping"))
}

/// 42701 `column "a" specified more than once` (CREATE TABLE).
pub fn column_specified_more_than_once(col: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_COLUMN, format!("column \"{col}\" specified more than once"))
}

/// 42703 `column "zz" named in key does not exist`.
pub fn key_column_does_not_exist(col: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_COLUMN, format!("column \"{col}\" named in key does not exist"))
}

/// 54011 `tables can have at most 1600 columns` (SQLSTATE too_many_columns).
pub fn too_many_columns() -> PgError {
    PgError::new(SqlState(*b"54011"), "tables can have at most 1600 columns")
}

// ---------------------------------------------------------------- constraints

/// 42704 `constraint "nosuch" of relation "t" does not exist`.
pub fn constraint_does_not_exist(con: &str, rel: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("constraint \"{con}\" of relation \"{rel}\" does not exist"))
}

/// 42704 `constraint "nosuch" for table "t" does not exist` (COMMENT ON CONSTRAINT ... ON table).
pub fn constraint_for_table_does_not_exist(con: &str, table: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("constraint \"{con}\" for table \"{table}\" does not exist"))
}

/// 42704 `constraint "nosuch" for domain d does not exist` (`dom` is already formatted as a type name).
pub fn constraint_for_domain_does_not_exist(con: &str, dom: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("constraint \"{con}\" for domain {dom} does not exist"))
}

/// NOTICE 00000 `constraint "nosuch" of relation "t" does not exist, skipping`.
pub fn constraint_does_not_exist_skipping(con: &str, rel: &str) -> PgError {
    notice(
        SqlState::SUCCESSFUL_COMPLETION,
        format!("constraint \"{con}\" of relation \"{rel}\" does not exist, skipping"),
    )
}

/// 42710 `constraint "c" for relation "t" already exists`.
pub fn constraint_already_exists(con: &str, rel: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_OBJECT, format!("constraint \"{con}\" for relation \"{rel}\" already exists"))
}

/// 0A000 `not-null constraints on partitioned tables cannot be NO INHERIT`.
pub fn partitioned_not_null_no_inherit() -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "not-null constraints on partitioned tables cannot be NO INHERIT")
}

/// 42P16 `multiple primary keys for table "g" are not allowed`.
pub fn multiple_primary_keys(table: &str) -> PgError {
    PgError::new(SqlState::INVALID_TABLE_DEFINITION, format!("multiple primary keys for table \"{table}\" are not allowed"))
}

/// 42830 `there is no unique constraint matching given keys for referenced table "t"`.
pub fn no_unique_constraint_matching(table: &str) -> PgError {
    PgError::new(
        SqlState::INVALID_FOREIGN_KEY,
        format!("there is no unique constraint matching given keys for referenced table \"{table}\""),
    )
}

/// 42704 `there is no primary key for referenced table "zz_t"` (`REFERENCES t` without columns).
pub fn no_primary_key_for_referenced_table(table: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("there is no primary key for referenced table \"{table}\""))
}

/// 42804 `foreign key constraint "f_x_fkey" cannot be implemented` + DETAIL
/// `Key columns "x" of the referencing table and "a" of the referenced table are of incompatible types: text and integer.`
pub fn fk_cannot_be_implemented(con: &str, col: &str, ref_col: &str, col_type: &str, ref_type: &str) -> PgError {
    PgError::new(SqlState::DATATYPE_MISMATCH, format!("foreign key constraint \"{con}\" cannot be implemented")).with_detail(
        format!(
            "Key columns \"{col}\" of the referencing table and \"{ref_col}\" of the referenced table are of incompatible types: {col_type} and {ref_type}."
        ),
    )
}

/// 42830 `number of referencing and referenced columns for foreign key disagree`.
/// 0A000 `system columns cannot be used in foreign keys` (PG `ATAddForeignKeyConstraint`).
pub fn fk_system_column() -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "system columns cannot be used in foreign keys")
}

pub fn fk_column_count_mismatch() -> PgError {
    PgError::new(SqlState::INVALID_FOREIGN_KEY, "number of referencing and referenced columns for foreign key disagree")
}

// ---------------------------------------------------------------- dependencies / DROP

/// 2BP01 `cannot drop table t because other objects depend on it` + DETAIL one line per dependent
/// (`view v depends on table t`, newline-separated, in PG's reporting order) + HINT
/// `Use DROP ... CASCADE to drop the dependent objects too.`
/// PG caps the DETAIL at 100 lines (`MAX_REPORTED_DEPS`); beyond that the last line is
/// `and N other objects (see server log for list)`. `obj` is the dropped object's description
/// (`table t`, `column b of table t`, `schema zz_scratch`).
pub fn dependent_objects_still_exist(obj: &str, detail_lines: &[String]) -> PgError {
    const MAX: usize = 100;
    let mut lines: Vec<String> = detail_lines.iter().take(MAX).cloned().collect();
    if detail_lines.len() > MAX {
        lines.push(format!("and {} other objects (see server log for list)", detail_lines.len() - MAX));
    }
    PgError::new(SqlState::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop {obj} because other objects depend on it"))
        .with_detail(lines.join("\n"))
        .with_hint("Use DROP ... CASCADE to drop the dependent objects too.")
}

/// 2BP01 `cannot drop index t_pkey because constraint t_pkey on table t requires it` + HINT
/// `You can drop constraint t_pkey on table t instead.` (dropping an INTERNAL dependent directly;
/// also `cannot drop type zz_t3 because table zz_t3 requires it` / `You can drop table zz_t3 instead.`)
pub fn required_by(obj: &str, owner: &str) -> PgError {
    PgError::new(SqlState::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop {obj} because {owner} requires it"))
        .with_hint(format!("You can drop {owner} instead."))
}

/// 2BP01 `cannot drop schema pg_catalog because it is required by the database system`.
pub fn required_by_system(obj: &str) -> PgError {
    PgError::new(
        SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
        format!("cannot drop {obj} because it is required by the database system"),
    )
}

/// The CASCADE notice. One object → NOTICE `drop cascades to table zz_scratch.t` (no DETAIL).
/// Several → NOTICE `drop cascades to 2 other objects` + DETAIL lines `drop cascades to view v`
/// (capped at 100 lines like [`dependent_objects_still_exist`], then
/// `and N other objects (see server log for list)`). None for zero objects.
pub fn drop_cascades_notice(descs: &[String]) -> Option<PgError> {
    const MAX: usize = 100;
    match descs.len() {
        0 => None,
        1 => Some(notice(SqlState::SUCCESSFUL_COMPLETION, format!("drop cascades to {}", descs[0]))),
        n => {
            let mut lines: Vec<String> = descs.iter().take(MAX).map(|d| format!("drop cascades to {d}")).collect();
            if n > MAX {
                lines.push(format!("and {} other objects (see server log for list)", n - MAX));
            }
            Some(
                notice(SqlState::SUCCESSFUL_COMPLETION, format!("drop cascades to {n} other objects"))
                    .with_detail(lines.join("\n")),
            )
        }
    }
}

/// 0A000 `cannot alter type of a column used by a view or rule` + DETAIL
/// `rule _RETURN on view v depends on column "b"`.
pub fn cannot_alter_type_used_by_view(view: &str, col: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot alter type of a column used by a view or rule")
        .with_detail(format!("rule _RETURN on view {view} depends on column \"{col}\""))
}

// ---------------------------------------------------------------- sequences

/// 22023 `INCREMENT must not be zero`.
pub fn sequence_increment_zero() -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, "INCREMENT must not be zero")
}

/// 22023 `MINVALUE (10) must be less than MAXVALUE (5)`.
pub fn sequence_min_not_less_than_max(min: i64, max: i64) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("MINVALUE ({min}) must be less than MAXVALUE ({max})"))
}

/// 22023 `START value (0) cannot be less than MINVALUE (1)`.
pub fn sequence_start_below_min(start: i64, min: i64) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("START value ({start}) cannot be less than MINVALUE ({min})"))
}

/// 22023 `START value (100) cannot be greater than MAXVALUE (10)`.
pub fn sequence_start_above_max(start: i64, max: i64) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("START value ({start}) cannot be greater than MAXVALUE ({max})"))
}

/// 22023 `RESTART value (0) cannot be less than MINVALUE (1)`.
pub fn sequence_restart_below_min(v: i64, min: i64) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("RESTART value ({v}) cannot be less than MINVALUE ({min})"))
}

/// 22023 `RESTART value (100) cannot be greater than MAXVALUE (10)`.
pub fn sequence_restart_above_max(v: i64, max: i64) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("RESTART value ({v}) cannot be greater than MAXVALUE ({max})"))
}

/// 22023 `sequence type must be smallint, integer, or bigint`.
pub fn sequence_bad_type() -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, "sequence type must be smallint, integer, or bigint")
}

/// 22023 `MAXVALUE (100000) is out of range for sequence data type smallint` (`which` = `MAXVALUE`
/// or `MINVALUE`; type name as `format_type`).
pub fn sequence_bound_out_of_range(which: &str, v: i64, type_name: &str) -> PgError {
    PgError::new(
        SqlState::INVALID_PARAMETER_VALUE,
        format!("{which} ({v}) is out of range for sequence data type {type_name}"),
    )
}

/// 22023 `CACHE (0) must be greater than zero`.
pub fn sequence_cache_not_positive(v: i64) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("CACHE ({v}) must be greater than zero"))
}

#[path = "errors_objects.rs"]
mod errors_objects;

pub use errors_objects::*;

#[cfg(test)]
#[path = "errors_tests.rs"]
mod tests;
