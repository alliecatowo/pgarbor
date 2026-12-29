//! Object-level catalog error constructors (roles, databases, functions, privileges,
//! concurrency, ALTER TABLE/VIEW/FUNCTION/SEQUENCE, CREATE TABLE validation).
//! Re-exported from `crate::errors`.

use super::{notice, required_by_system};
use pgarbor_common::{PgError, SqlState};

// ---------------------------------------------------------------- roles / databases / functions

/// 42704 `role "nosuch" does not exist`.
pub fn role_does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("role \"{name}\" does not exist"))
}

/// NOTICE 00000 `role "nosuch" does not exist, skipping`.
pub fn role_does_not_exist_skipping(name: &str) -> PgError {
    notice(SqlState::SUCCESSFUL_COMPLETION, format!("role \"{name}\" does not exist, skipping"))
}

/// 42710 `role "postgres" already exists`.
pub fn role_already_exists(name: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_OBJECT, format!("role \"{name}\" already exists"))
}

/// 3D000 `database "nosuchdb" does not exist` (FATAL at connection time; ERROR in DDL).
pub fn database_does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_CATALOG_NAME, format!("database \"{name}\" does not exist"))
}

pub fn tablespace_does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("tablespace \"{name}\" does not exist"))
}

pub fn tablespace_already_exists(name: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_OBJECT, format!("tablespace \"{name}\" already exists"))
}

/// 42939 `unacceptable tablespace name "pg_x"`.
pub fn reserved_tablespace_name(name: &str) -> PgError {
    PgError::new(SqlState::RESERVED_NAME, format!("unacceptable tablespace name \"{name}\""))
        .with_detail("The prefix \"pg_\" is reserved for system tablespaces.")
}

/// 42883 `function nosuch(integer) does not exist` (`signature` from `resolve::func::signature_string`).
pub fn function_does_not_exist(signature: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("function {signature} does not exist"))
}

pub fn procedure_does_not_exist(signature: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("procedure {signature} does not exist"))
}

/// NOTICE 00000 `function nosuch(pg_catalog.int4) does not exist, skipping` — NOTE PG prints the
/// argument types with `format_type_be_qualified`-like internal names here (oracle-verified).
pub fn function_does_not_exist_skipping(signature_internal: &str) -> PgError {
    notice(SqlState::SUCCESSFUL_COMPLETION, format!("function {signature_internal} does not exist, skipping"))
}

/// 42723 `function "f" already exists with same argument types` (oracle: the bare quoted NAME, not a
/// signature; procedures too: `function "p" already exists ...`).
pub fn function_already_exists(name: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_FUNCTION, format!("function \"{name}\" already exists with same argument types"))
}

/// 42725 `function name "f" is not unique` + HINT `Specify the argument list to select the function unambiguously.`
pub fn function_name_not_unique(name: &str) -> PgError {
    PgError::new(SqlState::AMBIGUOUS_FUNCTION, format!("function name \"{name}\" is not unique"))
        .with_hint("Specify the argument list to select the function unambiguously.")
}

/// 42883 `could not find a function named "f"` (DROP FUNCTION f / DROP ROUTINE f without arguments
/// when no function of that name exists; the procedure variant says `could not find a procedure named`).
pub fn no_function_named(kind_word: &str, name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not find a {kind_word} named \"{name}\""))
}

/// 42809 `p(integer) is not a function` / `f(integer) is not a procedure` / `... is not an aggregate`
/// (`sig` = `name(argtypes)` via format_type; `expected` = `function`, `procedure`, `aggregate`).
pub fn wrong_routine_kind(sig: &str, expected: &str) -> PgError {
    let article = if expected.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{sig} is not {article} {expected}"))
}

/// 42P13 `cannot change name of input parameter "a"` + HINT `Use DROP FUNCTION f(integer) first.`
pub fn cannot_change_param_name(param: &str, signature: &str) -> PgError {
    PgError::new(SqlState(*b"42P13"), format!("cannot change name of input parameter \"{param}\""))
        .with_hint(format!("Use DROP FUNCTION {signature} first."))
}

/// 42704 `access method "foo" does not exist`.
pub fn access_method_does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("access method \"{name}\" does not exist"))
}

/// 42704 `collation "x" for encoding "UTF8" does not exist`; `encoding` is the database's `pg_enc` number.
pub fn collation_does_not_exist(name: &str, encoding: i32) -> PgError {
    let encoding = pgarbor_types::text::encoding::name_of(encoding);
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("collation \"{name}\" for encoding \"{encoding}\" does not exist"))
}

/// 22023 `invalid value for parameter "search_path": "<value>"` + DETAIL `List syntax is invalid.`
pub fn invalid_search_path(value: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"search_path\": \"{value}\""))
        .with_detail("List syntax is invalid.")
}

/// XX000 `cache lookup failed for relation 12345` (internal: an OID that should exist does not).
pub fn cache_lookup_failed(what: &str, oid: pgarbor_common::Oid) -> PgError {
    PgError::internal(format!("cache lookup failed for {what} {oid}"))
}

// ---------------------------------------------------------------- privileges / ownership

/// 42501 `must be owner of table t` (`kind_word`: `table`, `view`, `sequence`, `index`, `schema`,
/// `type`, `function`, `database`, `materialized view`, `domain`, `role`...).
pub fn must_be_owner(kind_word: &str, name: &str) -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("must be owner of {kind_word} {name}"))
}

/// 42501 `permission denied for table t` (`kind_word` as PG `aclcheck_error`: `table`, `schema`,
/// `sequence`, `function`, `type`, `database`, `language`, `relation` ...).
pub fn permission_denied_for(kind_word: &str, name: &str) -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied for {kind_word} {name}"))
}

/// 42501 `permission denied to create role` + DETAIL `Only roles with the CREATEROLE attribute may create roles.`
pub fn permission_denied_create_role() -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "permission denied to create role")
        .with_detail("Only roles with the CREATEROLE attribute may create roles.")
}

/// 42501 `permission denied to <action>` (`action` = `drop role`, `alter role`, `grant role`, `rename
/// role`, ...); the caller adds DETAIL via `with_detail` (e.g. `Only roles with the CREATEROLE
/// attribute and the ADMIN option on role "r" may drop this role.`).
pub fn permission_denied_to(action: &str) -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to {action}"))
}

/// 42939 `role name "pg_x" is reserved` + DETAIL `Role names starting with "pg_" are reserved.`
pub fn reserved_role_name(name: &str) -> PgError {
    PgError::new(SqlState::RESERVED_NAME, format!("role name \"{name}\" is reserved"))
        .with_detail("Role names starting with \"pg_\" are reserved.")
}

/// 55006 `current user cannot be dropped`.
pub fn cannot_drop_current_user() -> PgError {
    PgError::new(SqlState::OBJECT_IN_USE, "current user cannot be dropped")
}

/// 55006 `session user cannot be dropped`.
pub fn cannot_drop_session_user() -> PgError {
    PgError::new(SqlState::OBJECT_IN_USE, "session user cannot be dropped")
}

/// 2BP01 `role "r" cannot be dropped because some objects depend on it` + DETAIL one line per
/// object (`owner of table t`, `privileges for schema s`; capped like [`dependent_objects_still_exist`]).
pub fn role_cannot_be_dropped(role: &str, detail_lines: &[String]) -> PgError {
    const MAX: usize = 100;
    let mut lines: Vec<String> = detail_lines.iter().take(MAX).cloned().collect();
    if detail_lines.len() > MAX {
        lines.push(format!("and {} other objects (see server log for list)", detail_lines.len() - MAX));
    }
    PgError::new(
        SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
        format!("role \"{role}\" cannot be dropped because some objects depend on it"),
    )
    .with_detail(lines.join("\n"))
}

/// 0LP01 `role "a" is a member of role "b"` (circular membership: GRANT b TO a while b is already
/// a member of a).
pub fn circular_membership(role: &str, member: &str) -> PgError {
    PgError::new(SqlState(*b"0LP01"), format!("role \"{role}\" is a member of role \"{member}\""))
}

/// 22023 PGArbor guard: `password is not hashed` (catalog stores verifiers only).
pub fn password_not_hashed() -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, "password is not hashed")
}

// ---------------------------------------------------------------- concurrency

/// 40001 `could not serialize access due to concurrent catalog change` + HINT `Retry the statement.`
/// (PGArbor: the catalog changed between the statement's snapshot and its DDL lock).
pub fn concurrent_catalog_change() -> PgError {
    PgError::new(SqlState::SERIALIZATION_FAILURE, "could not serialize access due to concurrent catalog change")
        .with_hint("Retry the statement.")
}

// ---------------------------------------------------------------- columns / tables (ALTER)

/// 0A000 `cannot rename system column "ctid"`.
pub fn cannot_rename_system_column(col: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot rename system column \"{col}\""))
}

/// 0A000 `cannot alter system column "xmin"`.
pub fn cannot_alter_system_column(col: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot alter system column \"{col}\""))
}

/// 42701 PG 18 `column name "ctid" conflicts with a system column name` (CREATE TABLE / ADD COLUMN
/// using `tableoid`, `xmin`, `cmin`, `xmax`, `cmax`, `ctid`).
pub fn column_conflicts_with_system_column(col: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_COLUMN, format!("column name \"{col}\" conflicts with a system column name"))
}

/// 55000 `column "id" of relation "t" is already an identity column`.
pub fn column_already_identity(col: &str, rel: &str) -> PgError {
    PgError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!("column \"{col}\" of relation \"{rel}\" is already an identity column"),
    )
}

/// 55000 `column "id" of relation "t" is not an identity column`.
pub fn column_not_identity(col: &str, rel: &str) -> PgError {
    PgError::new(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!("column \"{col}\" of relation \"{rel}\" is not an identity column"),
    )
}

/// NOTICE 00000 `column "id" of relation "t" is not an identity column, skipping` (DROP IDENTITY IF EXISTS).
pub fn column_not_identity_skipping(col: &str, rel: &str) -> PgError {
    notice(
        SqlState::SUCCESSFUL_COMPLETION,
        format!("column \"{col}\" of relation \"{rel}\" is not an identity column, skipping"),
    )
}

/// 42P16 `column "id" of relation "t" already has a default value` (ADD GENERATED ... AS IDENTITY on
/// a column with a default) - PG: `column "x" of relation "t" already has a default value`.
pub fn column_already_has_default(col: &str, rel: &str) -> PgError {
    PgError::new(
        SqlState::INVALID_TABLE_DEFINITION,
        format!("column \"{col}\" of relation \"{rel}\" already has a default value"),
    )
}

/// 42P16 `column "id" of relation "t" is an identity column` + HINT `Use ALTER TABLE ... ALTER COLUMN ... DROP IDENTITY instead.`
/// (SET/DROP DEFAULT or DROP NOT NULL on an identity column).
pub fn column_is_identity(col: &str, rel: &str, hint: Option<&str>) -> PgError {
    let e = PgError::new(SqlState::INVALID_TABLE_DEFINITION, format!("column \"{col}\" of relation \"{rel}\" is an identity column"));
    match hint {
        Some(h) => e.with_hint(h),
        None => e,
    }
}

/// 42P16 `column "id" is in a primary key` (DROP NOT NULL).
pub fn column_in_primary_key(col: &str) -> PgError {
    PgError::new(SqlState::INVALID_TABLE_DEFINITION, format!("column \"{col}\" is in a primary key"))
}

/// 42P16 `column "x" of relation "t" is a generated column` (+ optional HINT).
pub fn column_is_generated(col: &str, rel: &str, hint: Option<&str>) -> PgError {
    let e = PgError::new(SqlState::INVALID_TABLE_DEFINITION, format!("column \"{col}\" of relation \"{rel}\" is a generated column"));
    match hint {
        Some(h) => e.with_hint(h),
        None => e,
    }
}

/// 42809 `e is not a domain` (oracle: NO quotes; `name` as `format_type_be`, schema-qualified when
/// not visible).
pub fn not_a_domain(name: &str) -> PgError {
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{name} is not a domain"))
}

/// 42809 `"x" is not a domain` for DROP DOMAIN: PG quotes the name as written (`NameListToString`,
/// schema-qualified when the statement qualified it).
pub fn drop_not_a_domain(written_name: &str) -> PgError {
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{written_name}\" is not a domain"))
}

/// 42809 `t is not an enum` (ALTER TYPE ADD VALUE on a non-enum; oracle: NO quotes).
pub fn not_an_enum(name: &str) -> PgError {
    PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("{name} is not an enum"))
}

/// 42809 `constraint "c" of relation "t" is not a foreign key constraint`.
pub fn constraint_not_foreign_key(con: &str, rel: &str) -> PgError {
    PgError::new(
        SqlState::WRONG_OBJECT_TYPE,
        format!("constraint \"{con}\" of relation \"{rel}\" is not a foreign key constraint"),
    )
}

/// 42809 `constraint "c" of relation "t" is not a foreign key or check constraint` (VALIDATE CONSTRAINT).
pub fn constraint_not_fk_or_check(con: &str, rel: &str) -> PgError {
    PgError::new(
        SqlState::WRONG_OBJECT_TYPE,
        format!("constraint \"{con}\" of relation \"{rel}\" is not a foreign key or check constraint"),
    )
}

/// 42704 `data type text has no default operator class for access method "btree"` + HINT
/// `You must specify an operator class for the index or define a default operator class for the data type.`
pub fn no_default_opclass(type_name: &str, method: &str) -> PgError {
    PgError::new(
        SqlState::UNDEFINED_OBJECT,
        format!("data type {type_name} has no default operator class for access method \"{method}\""),
    )
    .with_hint("You must specify an operator class for the index or define a default operator class for the data type.")
}

// ---------------------------------------------------------------- views / functions / sequences (ALTER)

/// 42P16 `cannot change name of view column "a" to "b"` + HINT
/// `Use ALTER VIEW ... RENAME COLUMN ... to change name of view column instead.`
pub fn cannot_change_view_column_name(old: &str, new: &str) -> PgError {
    PgError::new(SqlState::INVALID_TABLE_DEFINITION, format!("cannot change name of view column \"{old}\" to \"{new}\""))
        .with_hint("Use ALTER VIEW ... RENAME COLUMN ... to change name of view column instead.")
}

/// 42P16 `cannot drop columns from view`.
pub fn cannot_drop_view_columns() -> PgError {
    PgError::new(SqlState::INVALID_TABLE_DEFINITION, "cannot drop columns from view")
}

/// 42P16 `cannot change data type of view column "a" from integer to text`.
pub fn cannot_change_view_column_type(col: &str, from: &str, to: &str) -> PgError {
    PgError::new(
        SqlState::INVALID_TABLE_DEFINITION,
        format!("cannot change data type of view column \"{col}\" from {from} to {to}"),
    )
}

/// 42P13 `cannot change return type of existing function` + DETAIL (e.g. `Row type defined by OUT
/// parameters is different.`) + HINT `Use DROP FUNCTION f(integer) first.` (`signature` as in
/// [`function_already_exists`]).
pub fn cannot_change_return_type(signature: &str, detail: Option<&str>) -> PgError {
    let e = PgError::new(SqlState(*b"42P13"), "cannot change return type of existing function")
        .with_hint(format!("Use DROP FUNCTION {signature} first."));
    match detail {
        Some(d) => e.with_detail(d),
        None => e,
    }
}

/// 55000 `sequence must have same owner as table it is linked to`.
pub fn sequence_owner_mismatch() -> PgError {
    PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "sequence must have same owner as table it is linked to")
}

/// 55000 `sequence must be in same schema as table it is linked to`.
pub fn sequence_schema_mismatch() -> PgError {
    PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "sequence must be in same schema as table it is linked to")
}

/// 0A000 `cannot change ownership of identity sequence` + DETAIL
/// `Sequence "t_id_seq" is linked to table "t".` (ALTER SEQUENCE OWNER/SET SCHEMA/OWNED BY on identity sequence).
pub fn cannot_alter_identity_sequence(what: &str, seq: &str, table: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot {what} of identity sequence"))
        .with_detail(format!("Sequence \"{seq}\" is linked to table \"{table}\"."))
}

/// 42501 `permission denied: "pg_class" is a system catalog` (alias of [`system_catalog_permission`]
/// kept for call-site clarity when renaming/altering builtin objects).
pub fn cannot_rename_system_object(name: &str) -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied: \"{name}\" is a system catalog"))
}

/// 2BP01 variant for objects that cannot be dropped at all because a built-in depends on them:
/// `cannot drop <obj> because it is required by the database system` (alias of [`required_by_system`]).
pub fn pinned_object(obj: &str) -> PgError {
    required_by_system(obj)
}

// ---------------------------------------------------------------- CREATE TABLE validation

/// 42P16 `column "a" has pseudo-type record` (oracle: also `unknown`, `anyelement`, `void` ...).
pub fn column_has_pseudo_type(col: &str, type_name: &str) -> PgError {
    PgError::new(SqlState::INVALID_TABLE_DEFINITION, format!("column \"{col}\" has pseudo-type {type_name}"))
}

/// 42601 for conflicting column options. `what` completes `both ... specified` / `multiple ...`:
/// - `both_default_and_identity` -> `both default and identity specified for column "a" of table "t"`
/// - `both_default_and_generation` -> `both default and generation expression specified for column "a" of table "t"`
/// - `both_identity_and_generation` -> `both identity and generation expression specified for column "a" of table "t"`
/// - `multiple_defaults` -> `multiple default values specified for column "a" of table "t"`
pub fn column_option_conflict(what: &str, col: &str, table: &str) -> PgError {
    let msg = match what {
        "both_default_and_identity" => "both default and identity specified",
        "both_default_and_generation" => "both default and generation expression specified",
        "both_identity_and_generation" => "both identity and generation expression specified",
        _ => "multiple default values specified",
    };
    PgError::new(SqlState::SYNTAX_ERROR, format!("{msg} for column \"{col}\" of table \"{table}\""))
}

/// 42710 `check constraint "c" already exists` (two CHECKs with one name inside CREATE TABLE).
pub fn check_constraint_already_exists(name: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_OBJECT, format!("check constraint \"{name}\" already exists"))
}

/// 42701 `column "a" appears twice in unique constraint` (`what`: `unique constraint`,
/// `primary key constraint`, `exclusion constraint`).
pub fn column_appears_twice(col: &str, what: &str) -> PgError {
    PgError::new(SqlState::DUPLICATE_COLUMN, format!("column \"{col}\" appears twice in {what}"))
}

/// 42701 `foreign key referenced-columns list must not contain duplicates`.
pub fn fk_duplicate_referenced_columns() -> PgError {
    PgError::new(SqlState::DUPLICATE_COLUMN, "foreign key referenced-columns list must not contain duplicates")
}

/// 54011 `cannot use more than 32 columns in an index` (PG limit INDEX_MAX_KEYS 32).
pub fn too_many_index_columns() -> PgError {
    PgError::new(SqlState(*b"54011"), "cannot use more than 32 columns in an index")
}

/// 42P16 `cannot drop column "a" because it is part of the partition key of relation "t"` (`verb` is
/// `drop` or `alter`).
pub fn column_in_partition_key(verb: &str, col: &str, rel: &str) -> PgError {
    PgError::new(
        SqlState::INVALID_TABLE_DEFINITION,
        format!("cannot {verb} column \"{col}\" because it is part of the partition key of relation \"{rel}\""),
    )
}

/// 0A000 `cannot drop system column "ctid"`.
pub fn cannot_drop_system_column(col: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot drop system column \"{col}\""))
}

/// 0A000 `cannot alter type of a column used by a generated column` + DETAIL
/// `Column "a" is used by generated column "d".`
pub fn cannot_alter_type_used_by_generated(col: &str, generated: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot alter type of a column used by a generated column")
        .with_detail(format!("Column \"{col}\" is used by generated column \"{generated}\"."))
}

/// 42P16 `column "b" of relation "t" is not a generated column`.
pub fn column_not_generated(col: &str, rel: &str) -> PgError {
    PgError::new(
        SqlState::INVALID_TABLE_DEFINITION,
        format!("column \"{col}\" of relation \"{rel}\" is not a generated column"),
    )
}

/// NOTICE 00000 `column "b" of relation "t" is not a generated column, skipping`.
pub fn column_not_generated_skipping(col: &str, rel: &str) -> PgError {
    notice(
        SqlState::SUCCESSFUL_COMPLETION,
        format!("column \"{col}\" of relation \"{rel}\" is not a generated column, skipping"),
    )
}

/// 42P16 `column "a" of relation "t" must be declared NOT NULL before identity can be added`.
pub fn identity_requires_not_null(col: &str, rel: &str) -> PgError {
    PgError::new(
        SqlState::INVALID_TABLE_DEFINITION,
        format!("column \"{col}\" of relation \"{rel}\" must be declared NOT NULL before identity can be added"),
    )
}

/// 22023 `identity column type must be smallint, integer, or bigint`.
pub fn identity_bad_type() -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, "identity column type must be smallint, integer, or bigint")
}

/// 42804 `column data type integer can only have storage PLAIN`.
pub fn bad_storage_for_type(type_name: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("column data type {type_name} can only have storage PLAIN"))
}

/// 22023 `unrecognized parameter namespace "x"`: `WITH (x.fillfactor = 1)`.
pub fn unrecognized_parameter_namespace(namespace: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("unrecognized parameter namespace \"{namespace}\""))
}

/// 22023 `unrecognized parameter "x"`.
pub fn unrecognized_parameter(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("unrecognized parameter \"{name}\""))
}

/// 22023 `value 5 out of bounds for option "fillfactor"` DETAIL `Valid values are between "10" and "100".`
pub fn option_out_of_bounds(value: &str, option: &str, min: &str, max: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("value {value} out of bounds for option \"{option}\""))
        .with_detail(format!("Valid values are between \"{min}\" and \"{max}\"."))
}

/// 0A000 `cannot alter type "c" because column "u.c" uses it` (composite type change while a
/// table has a column of that type; `column` is `table.column`).
pub fn cannot_alter_type_column_uses_it(type_name: &str, column: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot alter type \"{type_name}\" because column \"{column}\" uses it"))
}

/// 0A000 `cannot alter table "t" because column "u.c" uses its row type` (ALTER TABLE on `t` whose
/// row type a table column uses; `column` is `table.column`).
pub fn cannot_alter_table_column_uses_row_type(kind: &str, table_name: &str, column: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot alter {kind} \"{table_name}\" because column \"{column}\" uses its row type"))
}

