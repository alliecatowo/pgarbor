//! CREATE TABLE and CREATE TABLE AS / SELECT INTO (SQL-30). PG references: `parse_utilcmd.c`
//! (`transformCreateStmt`, `transformColumnDefinition`, `transformTableConstraint`, serial handling
//! `generateSerialExtraStmts`, `transformIndexConstraints`), `tablecmds.c` (`DefineRelation`,
//! `MergeAttributes`), `createas.c`, `gram.y` (`columnDef`, `ColQualList`, `TableConstraint`).
//!
//! `bind_create_table(b, ct)` -> `BoundStatement::CreateTable(Box<CreateTableSpec>)` (or
//! `CreateTableAs` when `ct.query` is present):
//! * Name: `Binder::qual` + `env.creation_namespace_for(schema, name)` (first schema of search_path when
//!   unqualified; 3F000 `no schema has been selected to create in` / 3F000 `schema "x" does not exist`);
//!   `IF NOT EXISTS`; `OR REPLACE` not valid for tables (42601).
//! * Unsupported -> 0A000 naming the feature: `TEMP`/`TEMPORARY`/`GLOBAL`/`LOCAL` (temp tables),
//!   `INHERITS`, `PARTITION BY`, `PARTITION OF`, `OF type_name`, `LIKE` (is supported by PG; v1: 0A000
//!   `CREATE TABLE ... LIKE`), `ON COMMIT`, tablespaces, `WITHOUT OIDS`, foreign tables, non-PG options
//!   (`ENGINE=`, `COMMENT=`, `CLUSTER BY`, `ORDER BY`, `AS ... WITH NO DATA` is supported).
//!   `UNLOGGED` -> `Persistence::Unlogged`; storage `WITH (fillfactor=70)` -> `options` as `name=value`.
//! * **Columns** (`ColumnDef { name, data_type, options }`): fold + truncate names (`Binder::ident`);
//!   duplicates 42701 `column "a" specified more than once`; more than 1600 columns: 54011 `tables
//!   can have at most 1600 columns`. Type: serial pseudo-types (`serial`, `serial2`, `serial4`,
//!   `serial8`, `smallserial`, `bigserial` — arrive as `DataType::Custom`) -> `ColumnSpec.serial =
//!   Some(SerialKind)`, `type_id` = int2/int4/int8, NOT NULL implied; otherwise
//!   `types::resolve_data_type`. Pseudo-types: 42P16 `column "c" has pseudo-type anyelement`
//!   (`types::is_pseudo_type`); shell/undefined: 42704.
//! * **Column options** (`ColumnOption`): `NotNull` -> `not_null: Some(None)`; `Null` -> explicit
//!   nullable; `Default(expr)` -> `stored::bind_ddl_expr` with `ExprCtx::column_default()` coerced
//!   (Assignment) to the column type (`bind_ddl_expr` target) -> `default`; a second DEFAULT: 42601
//!   `multiple default values specified for column "c" of table "t"` (`diag::invalid_table_definition`,
//!   42601 per PG); `Collation(name)` -> `collation: Some(oid)` (42804 `collations are not supported by
//!   type integer`); `Generated { generated_as, sequence_options, generation_expr, generation_expr_mode }`:
//!   `ALWAYS`/`BY DEFAULT AS IDENTITY [(seq options)]` -> `identity: Some(IdentitySpec{kind, options})`
//!   (`ExprCtx` none; type must be smallint/integer/bigint: 22023 `identity column type must be
//!   smallint, integer, or bigint`; identity + DEFAULT: 42601 `both default and identity specified for
//!   column "c" of table "t"`), `GENERATED ALWAYS AS (expr) [STORED|VIRTUAL]` -> `generated:
//!   Some(GeneratedSpec{kind, expr})` bound with `ExprCtx::generated()` (generated columns may only use
//!   immutable functions: 42P17 `generation expression is not immutable`; may not reference other
//!   generated columns; can't have a DEFAULT: 42601 `both default and generation expression specified
//!   for column "c" of table "t"`); `PrimaryKey`/`Unique`/`ForeignKey`/`Check` column constraints ->
//!   `ddl_constraint::bind_column_constraint` (they become table `ConstraintSpec`s); `Comment`,
//!   `OnUpdate`, `CharacterSet`, `Materialized`, `Ephemeral`, `Alias`, `Options`, `Policy`, `Tags`,
//!   `Identity`(MSSQL), `OnConflict`, `DialectSpecific`: 42601.
//! * **Table constraints** (`TableConstraint`): `ddl_constraint::bind_table_constraint`. Constraint-name
//!   collisions are the catalog's job (42710 `constraint "x" for relation "t" already exists`).
//!   Multiple PRIMARY KEYs: 42P16 `multiple primary keys for table "t" are not allowed`.
//!   PRIMARY KEY columns become NOT NULL (catalog does it; binder only lists columns, 42703 `column
//!   "x" named in key does not exist`).
//! * Result: `CreateTableSpec { namespace, name, owner: env.current_user(), kind: RelKind::Table,
//!   persistence, columns, constraints, options, if_not_exists, inherits: [] }`.
//!
//! ## CREATE TABLE AS ([`bind_create_table_as`]) / SELECT INTO ([`bind_select_into`])
//! Bind the query (`select::bind_query`, `keep_unknown_outputs: false`: unknown -> text); columns = query
//! outputs renamed by the optional column list (more names than columns 42601 `too many column names
//! were specified`); no constraints; `with_data` from `WITH [NO] DATA`. Duplicate output names:
//! 42701 `column "x" specified more than once`. `IF NOT EXISTS`, `UNLOGGED` honored; TEMP 0A000;
//! `CREATE TABLE AS EXECUTE`: [`bind_create_table_as_execute`]. Result `BoundStatement::CreateTableAs`.
use std::collections::HashSet;

use pgarbor_catalog::ddl::common::{is_system_column_name, validate_column_specs};
use pgarbor_catalog::ddl::spec::{
    ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec, GeneratedSpec, IdentitySpec, LikeClauseParts, LikeComment,
    PartitionKeySpec, SerialKind,
};
use pgarbor_catalog::errors;
use pgarbor_catalog::model::{GeneratedKind, IdentityKind, Persistence, RelKind};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, TypeEnv, TypeId};
use sqlparser::ast::{Statement,
    ArrayElemTypeDef, ColumnDef, ColumnOption, ColumnOptionDef, CreateTable, CreateTableOptions, DataType, Expr,
    GeneratedAs, GeneratedExpressionMode, Ident, ObjectNamePart, Query, SelectInto, SetExpr,
    SequenceOptions as AstSequenceOption, SqlOption, TableConstraint, UnaryOperator,
};

use super::inline_volatility::inlined_volatility;
use super::context::{Binder, ExprCtx};
use super::ddl_constraint::{self, ConstraintTableCtx};
use super::ddl_like::{self, LikeSource};
use super::ddl_objects::bind_sequence_options;
use super::order;
use super::ddl_partition;
use super::select::{self, QueryCtx};
use super::stored;
use super::types;
use crate::diag;
use crate::ir::{BoundCreateTableAs, BoundQuery, BoundStatement};
use crate::names::{fold_ident, QualName};
use crate::table_layout::{Clause, LikeClause, TableElement, TableLayout};

/// heap.c `CheckAttributeType` with `CHKATYPE_IS_VIRTUAL`: 0A000 for a user-defined column type.
pub(super) fn check_virtual_generated_type(env: &pgarbor_catalog::CatalogEnv, col_name: &str, type_oid: Oid) -> Result<()> {
    if has_domain(env, type_oid) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("virtual generated column \"{col_name}\" cannot have a domain type"),
        ));
    }
    if type_oid >= pgarbor_common::FIRST_NORMAL_OID {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("virtual generated column \"{col_name}\" cannot have a user-defined type"),
        )
        .with_detail("Virtual generated columns that make use of user-defined types are not yet supported."));
    }
    Ok(())
}

/// Whether `type_oid` is a domain, or an array or range made of one.
fn has_domain(env: &dyn TypeEnv, type_oid: Oid) -> bool {
    if pgarbor_types::registry::base_type(env, type_oid) != type_oid {
        return true;
    }
    pgarbor_types::registry::element_type_of(env, type_oid)
        .or_else(|| pgarbor_types::range::range_subtype_of(env, type_oid))
        .is_some_and(|part| part != type_oid && has_domain(env, part))
}

/// heap.c `check_virtual_generated_security`: a virtual generation expression may only use built-in
/// functions, operators and types.
pub(super) fn check_virtual_generated_security(bound: &crate::ir::BoundExpr, pos: Option<u32>) -> Result<()> {
    use crate::ir::ExprKind;
    let first = pgarbor_common::FIRST_NORMAL_OID;
    let mut found: Option<bool> = None;
    bound.walk(&mut |e| {
        if found.is_some() {
            return false;
        }
        let user_func = match &e.kind {
            ExprKind::FuncCall(f) => f.func >= first,
            ExprKind::Op(o) => o.op.proc >= first,
            _ => false,
        };
        if user_func {
            found = Some(true);
        } else if e.ty.oid >= first {
            found = Some(false);
        }
        found.is_none()
    });
    match found {
        Some(true) => Err(diag::with_position(
            PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "generation expression uses user-defined function")
                .with_detail("Virtual generated columns that make use of user-defined functions are not yet supported."),
            pos,
        )),
        Some(false) => Err(diag::with_position(
            PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "generation expression uses user-defined type")
                .with_detail("Virtual generated columns that make use of user-defined types are not yet supported."),
            pos,
        )),
        None => Ok(()),
    }
}

/// The name of the first user-defined function called in `bound`.
fn user_function_name(bound: &crate::ir::BoundExpr) -> Option<String> {
    let mut found = None;
    bound.walk(&mut |e| {
        match &e.kind {
            crate::ir::ExprKind::FuncCall(f) if found.is_none() && f.func >= pgarbor_common::FIRST_NORMAL_OID => {
                found = Some(f.name.clone());
            }
            _ => {}
        }
        found.is_none()
    });
    found
}

/// Bind CREATE TABLE (module docs). Errors come in PostgreSQL's order: column definitions and LIKE
/// clauses, key constraints, the relation itself (`DefineRelation`), then defaults, partitioning, CHECKs
/// and foreign keys.
pub fn bind_create_table(b: &mut Binder, ct: &CreateTable) -> Result<BoundStatement> {
    if ct.query.is_none() && casts_to_own_row_type(ct) {
        return bind_with_own_row_type(b, ct);
    }
    with_access_method(b, ct, bind_create_table_plain)
}

/// Whether an expression of the statement may convert to the row type of the table itself.
fn casts_to_own_row_type(ct: &CreateTable) -> bool {
    let Some(name) = ct.name.0.last().and_then(|part| part.as_ident()) else {
        return false;
    };
    let text = ct.to_string().to_lowercase();
    let name = name.value.to_lowercase();
    let is_it = |rest: &str| {
        let word = rest.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.' || c == '"')).next();
        word.and_then(|w| w.rsplit('.').next()).is_some_and(|w| w.trim_matches('"') == name)
    };
    ["::", " as "].iter().any(|mark| text.match_indices(mark).any(|(at, _)| is_it(&text[at + mark.len()..])))
}

/// Binds the columns first, then the whole statement where the table and its row type exist
/// (PG `DefineRelation` makes the relation before it cooks the constraints and the partition key).
fn bind_with_own_row_type(b: &mut Binder, ct: &CreateTable) -> Result<BoundStatement> {
    let mut bare = ct.clone();
    bare.partition_by = None;
    bare.constraints.clear();
    bare.columns.iter_mut().for_each(|c| c.options.clear());
    let layout = b.table_layout.clone();
    let first = with_access_method(b, &bare, bind_create_table_plain);
    let BoundStatement::CreateTable(spec) = first? else {
        return with_access_method(b, ct, bind_create_table_plain);
    };
    b.table_layout = layout;
    let columns: Vec<(String, TypeId, u32)> = spec
        .columns
        .iter()
        .map(|c| {
            let of_type = || b.env.type_info(c.type_id.oid).map_or(0, |t| t.collation);
            (c.name.clone(), c.type_id, c.collation.unwrap_or_else(of_type))
        })
        .collect();
    let env = b.env.with_pending_table(spec.namespace, &spec.name, &columns)?;
    let ctx = crate::BindContext {
        env: &env,
        session: b.ctx.session.clone(),
        io_config: b.ctx.io_config.clone(),
        statement_timestamp: b.ctx.statement_timestamp,
        declared_params: b.ctx.declared_params.clone(),
        transform_null_equals: b.ctx.transform_null_equals,
    };
    let mut inner = Binder::new(&ctx, b.src);
    inner.table_layout = b.table_layout.take();
    let bound = with_access_method(&mut inner, ct, bind_create_table_plain);
    b.notices.append(&mut inner.notices);
    bound
}

fn bind_create_table_plain(b: &mut Binder, ct: &CreateTable) -> Result<BoundStatement> {
    if ct.global == Some(true) {
        let pos = b.pos(&ct.name);
        let warning = PgError::new(SqlState::WARNING, "GLOBAL is deprecated in temporary table creation")
            .with_severity(pgarbor_common::Severity::Warning);
        b.notice(diag::with_position(warning, pos));
    }
    if ct.query.is_some() {
        return bind_create_table_as(b, ct);
    }
    let pos = b.pos(&ct.name);
    reject_unsupported_table(ct, pos)?;
    let mut layout = b.table_layout.take().unwrap_or_default();
    let foreign = layout.foreign.take();
    if foreign.is_some() {
        // PostgreSQL ignores what a foreign table cannot have.
        for like in &mut layout.likes {
            let o = &mut like.options;
            (o.compression, o.identity, o.indexes, o.storage) = (false, false, false, false);
        }
    }
    let qn = b.qual(&ct.name)?;
    check_catalog(b, &qn)?;
    let written = if ct.temporary {
        Persistence::Temp
    } else if ct.unlogged {
        Persistence::Unlogged
    } else {
        Persistence::Permanent
    };
    let (namespace, persistence) = creation_target(b, &qn, written)?;
    remember_identity_table(b, namespace, &qn.name);
    let table = qn.name.clone();
    let env = b.env;
    let _pending = env.pending_relation(namespace, &table);
    let mut spec = CreateTableSpec {
        namespace,
        name: table.clone(),
        owner: b.env.current_user(),
        kind: RelKind::Table,
        persistence,
        columns: Vec::new(),
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: ct.if_not_exists,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    if let Some(f) = &foreign {
        spec.kind = RelKind::ForeignTable;
        spec.extra.foreign = Some(pgarbor_catalog::ddl::spec::ForeignTableSpec {
            server: b.ident(&f.server),
            options: super::ddl_ext::option_changes(b, &f.options),
            columns: f.columns.iter().map(|(c, o)| (b.ident(c), super::ddl_ext::option_changes(b, o))).collect(),
        });
    }
    let exists = b.env.snapshot().class_in_namespace(namespace, &table).is_some_and(|class| !matches!(class, pgarbor_catalog::snapshot::ClassRef::Relation(pgarbor_catalog::pending::PENDING_TABLE)));
    if exists && ct.if_not_exists {
        // transformCreateStmt stops here; the catalog reports the notice.
        return Ok(BoundStatement::CreateTable(Box::new(spec)));
    }

    if let Some((kind, pos)) = foreign.as_ref().and_then(|f| f.unsupported) {
        let message = format!("{kind} constraints are not supported on foreign tables");
        return Err(diag::with_position(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, message), pos));
    }

    // transformCreateStmt: columns, LIKE clauses, then PRIMARY KEY and UNIQUE.
    let mut comments: Vec<LikeComment> = Vec::new();
    let mut list = ColumnList::default();
    if let Some((name, tpos)) = &layout.of_type {
        let (of_type, columns) = ddl_like::open_of_type(b, name, *tpos)?;
        spec.extra.of_type = Some(of_type);
        list.columns = columns;
    }
    let mut likes: Vec<LikeSource> = Vec::with_capacity(layout.likes.len());
    for (i, def) in ct.columns.iter().enumerate() {
        for like in layout.likes.iter().filter(|l| l.columns_before == i) {
            likes.push(add_like(b, like, ct.partition_by.is_some(), &mut list, &mut comments)?);
        }
        let written = layout.column(i);
        if ct.partition_of.is_some() || spec.extra.of_type.is_some() {
            bind_column_options_entry(b, ct, def, spec.extra.of_type.is_some(), &mut list)?;
        } else {
            let column = bind_column_def(b, def, written.and_then(|w| w.type_pos))?;
            list.written.push(list.columns.len());
            list.columns.push(column);
        }
        transform_column(b, def, written, ct, spec.extra.of_type.is_some(), &table, &mut list, i)?;
    }
    for like in layout.likes.iter().filter(|l| l.columns_before >= ct.columns.len()) {
        likes.push(add_like(b, like, ct.partition_by.is_some(), &mut list, &mut comments)?);
    }
    let hierarchy = ddl_partition::bind_hierarchy(b, ct)?;
    let mut columns = list.columns;
    let scope: Vec<(String, TypeId)> = hierarchy.scope(&columns);
    let schema = b.env.snapshot().namespace(namespace).map(|n| n.name.clone());
    let tctx = ConstraintTableCtx { table_name: table.clone(), table_oid: None, columns: scope.clone(), schema: schema.clone() };
    let pending = pending_constraints(ct, &layout, &columns, &list.written);
    let mut constraints = bind_key_constraints(b, &pending, &tctx)?;

    // DefineRelation.
    spec.extra.on_commit = ddl_partition::bind_on_commit(ct, persistence == Persistence::Temp)?;
    if ct.partition_by.is_some() {
        spec.kind = RelKind::PartitionedTable;
        if persistence == Persistence::Unlogged {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "partitioned tables cannot be unlogged"));
        }
        if !matches!(ct.table_options, CreateTableOptions::None) {
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                "cannot specify storage parameters for a partitioned table",
            )
            .with_hint("Specify storage parameters for its leaf partitions instead."));
        }
    }
    spec.options = bind_table_options(&ct.table_options)?;
    if !hierarchy.has_parents() {
        for (i, _) in ct.columns.iter().enumerate() {
            check_storage_options(b, layout.column(i), list.written.get(i).and_then(|c| columns.get_mut(*c)))?;
        }
        validate_column_specs(b.env, &table, &columns)?;
        if exists {
            return Err(errors::relation_already_exists(&table));
        }
    } else {
        for (i, _) in ct.columns.iter().enumerate() {
            check_storage_options(b, layout.column(i), list.written.get(i).and_then(|c| columns.get_mut(*c)))?;
        }
    }
    // Defaults and generation expressions, in the scope of all columns (a generated column may use later ones).
    stored::table_row_scope_in(b, schema.as_deref(), &table, &scope, None)?;
    let outcome = bind_column_exprs(b, ct, &likes, &mut columns, &list.written, &list.like_of, &scope);
    b.scopes.pop();
    outcome?;
    spec.extra.partition_of = match (hierarchy.partition_parent, &ct.for_values) {
        (Some(parent), Some(fv)) => {
            let after = ct.partition_of.as_ref().and_then(|n| ddl_partition::after_parent_name(b, n));
            // PG `MergeAttributes` refuses the persistence before the bound is looked at.
            ddl_partition::check_partition_persistence(parent, persistence)?;
            Some(ddl_partition::bind_partition_bound(b, parent, fv, after)?)
        }
        (Some(_), None) => return Err(diag::syntax_error_near("FOR", pos)),
        _ => None,
    };
    if let Some(by) = &ct.partition_by {
        stored::table_row_scope_in(b, schema.as_deref(), &table, &scope, None)?;
        let key = ddl_partition::bind_partition_by(b, by, &scope, &columns, &hierarchy, &layout);
        b.scopes.pop();
        spec.extra.partition_key = Some(key?);
    }
    // DefineRelation checks the partition key of each unique key before the REFERENCES targets are resolved
    // (PostgreSQL resolves those after the table is defined), so that error comes first.
    if let Some(key) = &spec.extra.partition_key {
        check_unique_keys_cover_partition_key(&constraints, key, &table)?;
    }
    for fk in [false, true] {
        for p in pending.iter().filter(|p| !p.is_key() && p.is_foreign_key() == fk) {
            constraints.extend(p.bind(b, &tctx)?);
        }
    }
    for (i, like) in likes.iter().enumerate() {
        let objects = ddl_like::like_objects(b, like, &scope)?;
        let copied = || list.like_of.iter().filter(|(_, clause)| *clause == i).map(|(column, _)| *column);
        spec.extra.like_clauses.push(LikeClauseParts {
            source: like.rel.oid,
            columns_end: copied().max().map_or(0, |last| last + 1),
            objects: objects.len(),
            expressions: copied()
                .filter_map(|column| columns.get(column))
                .any(|c| c.default.is_some() || c.generated.is_some()),
        });
        spec.extra.like_objects.extend(objects);
    }
    spec.extra.comments = comments;
    spec.columns = columns;
    if ct.partition_by.is_some()
        && constraints.iter().any(|c| matches!(c.kind, ConstraintSpecKind::NotNull { no_inherit: true, .. }))
    {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "not-null constraints on partitioned tables cannot be NO INHERIT",
        ));
    }
    spec.constraints = constraints;
    spec.inherits = hierarchy.parent_oids();
    if let Some(schema) = qn.schema.as_deref()
        && (likes.iter().any(|like| like.options.copied_later()) || has_follow_up(&spec)) {
            b.env.namespace_for_use(schema)?;
        }
    Ok(BoundStatement::CreateTable(Box::new(spec)))
}

/// Does PG finish this table with further statements (keys, foreign keys, sequences, comments)? Those
/// look the new table up by name, which takes USAGE on its schema where creating it takes only CREATE.
fn has_follow_up(spec: &CreateTableSpec) -> bool {
    let in_place = |c: &ConstraintSpec| {
        matches!(c.kind, ConstraintSpecKind::Check { .. } | ConstraintSpecKind::NotNull { .. })
    };
    !spec.constraints.iter().all(in_place)
        || spec.columns.iter().any(|c| c.serial.is_some() || c.identity.is_some())
        || !spec.extra.comments.is_empty()
}

/// The local columns of the table being created.
#[derive(Default)]
struct ColumnList {
    columns: Vec<ColumnSpec>,
    /// Index in `columns` of each written column definition.
    written: Vec<usize>,
    /// `(index in columns, index of the LIKE clause)` of the copied columns.
    like_of: Vec<(usize, usize)>,
    likes: usize,
}

fn add_like<'r>(
    b: &mut Binder<'r>,
    like: &LikeClause,
    partitioned: bool,
    list: &mut ColumnList,
    comments: &mut Vec<LikeComment>,
) -> Result<LikeSource<'r>> {
    let source = ddl_like::open_source(b, like)?;
    for c in ddl_like::like_columns(b, &source, comments)? {
        // transformTableLikeClause: a copied NOT NULL NO INHERIT is refused while parsing, before the
        // CHECK constraints of the same table are looked at.
        if partitioned && c.not_null_no_inherit {
            return Err(errors::partitioned_not_null_no_inherit());
        }
        list.like_of.push((list.columns.len(), list.likes));
        list.columns.push(c);
    }
    list.likes += 1;
    Ok(source)
}

/// A column entry without a type: `PARTITION OF parent (col ...)` or `OF type (col WITH OPTIONS ...)`.
fn bind_column_options_entry(
    b: &mut Binder,
    ct: &CreateTable,
    def: &ColumnDef,
    typed: bool,
    list: &mut ColumnList,
) -> Result<()> {
    let name = b.ident(&def.name);
    if typed {
        let i = list
            .columns
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(|| PgError::new(SqlState::UNDEFINED_COLUMN, format!("column \"{name}\" does not exist")))?;
        if list.written.contains(&i) {
            return Err(errors::column_specified_more_than_once(&name));
        }
        list.written.push(i);
        return Ok(());
    }
    let hierarchy = ddl_partition::bind_hierarchy(b, ct)?;
    let parent = hierarchy.partition_parent.ok_or_else(|| PgError::internal("PARTITION OF without a parent"))?;
    // PG `MergeAttributes` looks for repeated names among all written entries before anything else.
    let mut names = std::collections::HashSet::new();
    for written in &ct.columns {
        let written = b.ident(&written.name);
        if !names.insert(written.clone()) {
            return Err(errors::column_specified_more_than_once(&written));
        }
    }
    let ty = ddl_partition::partition_column_type(parent, &name)?;
    list.written.push(list.columns.len());
    list.columns.push(ColumnSpec::new(name, ty));
    Ok(())
}

/// Name and type of a column definition; a serial pseudo-type implies NOT NULL.
fn bind_column_def(b: &mut Binder, def: &ColumnDef, type_pos: Option<u32>) -> Result<ColumnSpec> {
    let name = b.ident(&def.name);
    if is_serial_array(&def.data_type) {
        return Err(diag::with_position(
            PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "array of serial is not implemented"),
            type_pos,
        ));
    }
    if let Some(kind) = serial_kind(&def.data_type) {
        let mut column = ColumnSpec::new(name, TypeId::of(kind.type_oid()));
        column.serial = Some(kind);
        column.not_null = Some(None);
        return Ok(column);
    }
    let pos = type_pos.or_else(|| b.pos_span(def.name.span));
    let resolved = types::resolve_data_type(b, &def.data_type, pos)?;
    let mut column = ColumnSpec::new(name, resolved.id);
    column.ndims = resolved.ndims;
    Ok(column)
}

/// `STORAGE` and `COMPRESSION` of a written column (tablecmds.c `GetAttributeStorage`,
/// `GetAttributeCompression`).
pub(super) fn check_storage_options(
    b: &mut Binder,
    written: Option<&TableElement>,
    column: Option<&mut ColumnSpec>,
) -> Result<()> {
    let (Some(w), Some(column)) = (written, column) else { return Ok(()) };
    let info = TypeEnv::type_info(b.env, column.type_id.oid);
    let toastable = info.is_some_and(|t| t.storage != b'p');
    if let Some(method) = &w.compression
        && method != "default" {
            if !toastable {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("column data type {} does not support compression", b.type_name(column.type_id)),
                ));
            }
            column.compression = Some(match method.as_str() {
                "pglz" => b'p',
                "lz4" => b'l',
                _ => {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid compression method \"{method}\""),
                    ))
                }
            });
        }
    if let Some(storage) = &w.storage {
        let code = match storage.to_ascii_lowercase().as_str() {
            "plain" => b'p',
            "external" => b'e',
            "extended" => b'x',
            "main" => b'm',
            "default" => return Ok(()),
            _ => {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid storage type \"{storage}\""),
                ))
            }
        };
        if code != b'p' && !toastable {
            return Err(errors::bad_storage_for_type(&b.type_name(column.type_id)));
        }
        column.storage = Some(code);
    }
    Ok(())
}

/// The clause rules of a column definition (`transformColumnDefinition`): conflicts, NOT NULL, COLLATE and
/// identity. Errors point at the clause. Expressions are bound later, by [`bind_column_exprs`].
#[allow(clippy::too_many_arguments)]
fn transform_column(
    b: &mut Binder,
    def: &ColumnDef,
    written: Option<&TableElement>,
    ct: &CreateTable,
    typed: bool,
    table: &str,
    list: &mut ColumnList,
    entry: usize,
) -> Result<()> {
    let Some(column) = list.written.get(entry).and_then(|i| list.columns.get_mut(*i)) else {
        return Err(PgError::internal("column definition without a column"));
    };
    let name = column.name.clone();
    let serial = column.serial.is_some();
    let positions: Option<Vec<u32>> = written
        .filter(|w| w.clauses.len() == def.options.len())
        .map(|w| w.clauses.iter().map(|c| c.pos).collect());
    let (mut saw_null, mut need_not_null, mut saw_default) = (false, serial, false);
    let (mut saw_identity, mut saw_generated) = (false, false);
    let conflicting = "conflicting NULL/NOT NULL declarations";
    // A sequence or key that needs the not-null constraint needs one children inherit.
    for (i, opt) in def.options.iter().enumerate() {
        let pos = positions.as_ref().and_then(|p| p.get(i)).copied();
        let error = |msg: &str| Err(diag::with_position(column_error(msg, &name, table), pos));
        let unsupported = |what: &str| {
            Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{what} are not supported on typed tables")))
        };
        match &opt.option {
            ColumnOption::Null => {
                if need_not_null || column.not_null.is_some() {
                    return error(conflicting);
                }
                saw_null = true;
            }
            ColumnOption::NotNull => {
                if saw_null {
                    return error(conflicting);
                }
                let no_inherit = written.and_then(|w| w.clauses.get(i)).is_some_and(|c| c.attrs.no_inherit);
                if no_inherit && ct.partition_by.is_some() {
                    return Err(errors::partitioned_not_null_no_inherit());
                }
                let name = opt.name.as_ref().map(|n| b.ident(n));
                mark_not_null(column, name, no_inherit, needs_inherited_not_null(serial, &def.options))?;
            }
            ColumnOption::Default(_) => {
                if saw_default {
                    return error("multiple default values specified");
                }
                saw_default = true;
            }
            ColumnOption::Collation(cname) => {
                let qn = b.qual(cname)?;
                let pos = super::expr::collate_keyword_before(b.src, cname).or(qn.pos);
                let ty = column.type_id;
                if !TypeEnv::type_info(b.env, ty.oid).is_some_and(|info| info.is_collatable()) {
                    return Err(diag::with_position(
                        PgError::new(
                            SqlState::DATATYPE_MISMATCH,
                            format!("collations are not supported by type {}", b.type_name(ty)),
                        ),
                        pos,
                    ));
                }
                let oid =
                    b.env.collation_oid(qn.schema.as_deref(), &qn.name).map_err(|e| diag::with_position(e, pos))?;
                column.collation = Some(oid);
            }
            ColumnOption::Generated { generation_expr: Some(_), .. } => {
                if typed {
                    return unsupported("generated columns");
                }
                if saw_generated {
                    return error("multiple generation clauses specified");
                }
                saw_generated = true;
            }
            ColumnOption::Generated { generated_as, sequence_options, .. } => {
                if typed {
                    return unsupported("identity columns");
                }
                if ct.partition_of.is_some() {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        "identity columns are not supported on partitions",
                    ));
                }
                if saw_identity {
                    return error("multiple identity specifications");
                }
                if saw_null {
                    return error(conflicting);
                }
                saw_identity = true;
                need_not_null = true;
                let oid: Oid = column.type_id.oid;
                if oid != oids::INT2 && oid != oids::INT4 && oid != oids::INT8 {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "identity column type must be smallint, integer, or bigint",
                    ));
                }
                let kind = match generated_as {
                    GeneratedAs::Always => IdentityKind::Always,
                    GeneratedAs::ByDefault => IdentityKind::ByDefault,
                    GeneratedAs::ExpStored => return Err(syntax_near("GENERATED", pos)),
                };
                let (seq, sequence_name, logged) = identity_option_list(b, sequence_options.as_deref())?;
                let mut options = bind_sequence_options(b, &seq, oid, None)?;
                options.logged = logged;
                column.identity = Some(IdentitySpec { kind, options, sequence_name });
            }
            ColumnOption::PrimaryKey(_) => {
                if saw_null {
                    return error(conflicting);
                }
                need_not_null = true;
            }
            ColumnOption::Unique(_) | ColumnOption::ForeignKey(_) | ColumnOption::Check(_) => {}
            // COMMENT, ON UPDATE, CHARACTER SET, MATERIALIZED, EPHEMERAL, ALIAS, MySQL/ClickHouse/BigQuery
            // options: PostgreSQL's grammar has no such column clause.
            _ => return Err(syntax_near(&opt.option.to_string(), None)),
        }
        if saw_default && saw_identity {
            return error("both default and identity specified");
        }
        if saw_default && saw_generated {
            return error("both default and generation expression specified");
        }
        if saw_identity && saw_generated {
            return error("both identity and generation expression specified");
        }
    }
    // The nextval() default of a serial column comes after the written clauses and has no position.
    if serial {
        let conflict = if saw_default {
            Some("multiple default values specified")
        } else if saw_identity {
            Some("both default and identity specified")
        } else if saw_generated {
            Some("both default and generation expression specified")
        } else {
            None
        };
        if let Some(msg) = conflict {
            return Err(column_error(msg, &name, table));
        }
    }
    if saw_identity {
        set_implied_not_null(column);
    }
    Ok(())
}

/// A constraint of the statement, bound in the phase PostgreSQL processes its kind.
struct PendingConstraint<'a> {
    pos: Option<u32>,
    clause: Option<&'a Clause>,
    source: ConstraintSource<'a>,
}

enum ConstraintSource<'a> {
    Column { column: String, option: &'a ColumnOptionDef },
    Table(&'a TableConstraint),
}

impl PendingConstraint<'_> {
    fn is_key(&self) -> bool {
        match &self.source {
            ConstraintSource::Column { option, .. } => {
                matches!(option.option, ColumnOption::PrimaryKey(_) | ColumnOption::Unique(_))
            }
            ConstraintSource::Table(tc) => matches!(tc, TableConstraint::PrimaryKey(_) | TableConstraint::Unique(_)),
        }
    }

    fn is_foreign_key(&self) -> bool {
        match &self.source {
            ConstraintSource::Column { option, .. } => matches!(option.option, ColumnOption::ForeignKey(_)),
            ConstraintSource::Table(tc) => matches!(tc, TableConstraint::ForeignKey(_)),
        }
    }

    fn bind(&self, b: &mut Binder, tctx: &ConstraintTableCtx) -> Result<Option<ConstraintSpec>> {
        let spec = match &self.source {
            ConstraintSource::Column { column, option } => {
                ddl_constraint::bind_column_constraint(b, column, option.name.as_ref(), &option.option, tctx)?
            }
            ConstraintSource::Table(tc) => Some(ddl_constraint::bind_table_constraint(b, tc, tctx)?),
        };
        Ok(spec.map(|mut s| {
            place_constraint_clause(&mut s, self.clause);
            s
        }))
    }
}

/// `NOT NULL [NO INHERIT]` of a column (PG `transformColumnDefinition`). `inheritable`: the column has a
/// clause that needs a constraint which is inherited.
pub(super) fn mark_not_null(column: &mut ColumnSpec, name: Option<String>, no_inherit: bool, inheritable: bool) -> Result<()> {
    let conflict = |column: &ColumnSpec| {
        Err(PgError::new(
            SqlState::SYNTAX_ERROR,
            format!("conflicting NO INHERIT declarations for not-null constraints on column \"{}\"", column.name),
        ))
    };
    if no_inherit && inheritable {
        return conflict(column);
    }
    let Some(prior) = &mut column.not_null else {
        column.not_null = Some(name);
        column.not_null_no_inherit = no_inherit;
        return Ok(());
    };
    if let (Some(prior), Some(name)) = (&*prior, &name)
        && prior != name {
            return Err(PgError::internal(format!("conflicting not-null constraint names \"{prior}\" and \"{name}\"")));
        }
    if prior.is_none() {
        *prior = name;
    }
    if column.not_null_no_inherit != no_inherit {
        return conflict(column);
    }
    Ok(())
}

/// Does a clause of the column need a NOT NULL constraint that is inherited?
pub(super) fn needs_inherited_not_null(serial: bool, options: &[ColumnOptionDef]) -> bool {
    serial
        || options.iter().any(|o| {
            matches!(o.option, ColumnOption::PrimaryKey(_) | ColumnOption::Generated { generation_expr: None, .. })
        })
}

/// Gives a constraint the `WITH (...)` and `USING INDEX TABLESPACE name` written for its index, and the
/// attributes that follow a CHECK or NOT NULL constraint.
pub(super) fn place_constraint_clause(spec: &mut ConstraintSpec, clause: Option<&Clause>) {
    if let Some(clause) = clause {
        if let ConstraintSpecKind::Check { no_inherit, .. } | ConstraintSpecKind::NotNull { no_inherit, .. } = &mut spec.kind {
            *no_inherit |= clause.attrs.no_inherit;
        }
        if let (ConstraintSpecKind::Check { .. }, Some(enforced)) = (&spec.kind, clause.attrs.enforced) {
            spec.enforced = enforced;
            // A NOT ENFORCED constraint is always created NOT VALID.
            spec.not_valid = !enforced;
        }
        spec.index_options.clone_from(&clause.index_options);
        spec.index_tablespace.clone_from(&clause.index_tablespace);
    }
}

/// The constraints of the statement in written order (sqlparser keeps column and table constraints apart).
fn pending_constraints<'a>(
    ct: &'a CreateTable,
    layout: &'a TableLayout,
    columns: &[ColumnSpec],
    written: &[usize],
) -> Vec<PendingConstraint<'a>> {
    let mut out = Vec::new();
    for (i, def) in ct.columns.iter().enumerate() {
        let Some(column) = written.get(i).and_then(|c| columns.get(*c)) else { continue };
        let clauses = layout.column(i).map(|w| w.clauses.as_slice()).filter(|c| c.len() == def.options.len());
        for (j, option) in def.options.iter().enumerate() {
            if !matches!(
                option.option,
                ColumnOption::PrimaryKey(_) | ColumnOption::Unique(_) | ColumnOption::ForeignKey(_) | ColumnOption::Check(_)
            ) {
                continue;
            }
            let clause = clauses.and_then(|c| c.get(j));
            out.push(PendingConstraint {
                pos: clause.map(|c| c.pos),
                clause,
                source: ConstraintSource::Column { column: column.name.clone(), option },
            });
        }
    }
    for (i, tc) in ct.constraints.iter().enumerate() {
        let clause = layout.constraint(i).and_then(|e| e.clauses.first());
        out.push(PendingConstraint {
            pos: clause.map(|c| c.pos),
            clause,
            source: ConstraintSource::Table(tc),
        });
    }
    if out.iter().all(|p| p.pos.is_some()) {
        out.sort_by_key(|p| p.pos);
    }
    out
}

/// Every PRIMARY KEY and UNIQUE constraint of a partitioned table names each partition key column (the
/// catalog's `check_partitioned_unique` makes the same check for every index; this is the early copy that
/// keeps CREATE TABLE's order). Expression keys are left to the catalog check.
fn check_unique_keys_cover_partition_key(constraints: &[ConstraintSpec], key: &PartitionKeySpec, table: &str) -> Result<()> {
    for c in constraints {
        let (what, columns) = match &c.kind {
            ConstraintSpecKind::PrimaryKey { columns, .. } => ("PRIMARY KEY", columns),
            ConstraintSpecKind::Unique { columns, .. } => ("UNIQUE", columns),
            _ => continue,
        };
        for column in key.items.iter().filter_map(|item| item.column.as_ref()) {
            if !columns.contains(column) {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "unique constraint on partitioned table must include all partitioning columns",
                )
                .with_detail(format!(
                    "{what} constraint on table \"{table}\" lacks column \"{column}\" which is part of the partition key."
                )));
            }
        }
    }
    Ok(())
}

/// PRIMARY KEY and UNIQUE constraints (`transformIndexConstraints`); errors point at the constraint.
fn bind_key_constraints(
    b: &mut Binder,
    pending: &[PendingConstraint],
    tctx: &ConstraintTableCtx,
) -> Result<Vec<ConstraintSpec>> {
    let mut out: Vec<ConstraintSpec> = Vec::new();
    for p in pending.iter().filter(|p| p.is_key()) {
        let at = |e: PgError| match e.sqlstate {
            SqlState::DUPLICATE_COLUMN | SqlState::DATATYPE_MISMATCH => diag::with_position(e, p.pos),
            _ => e,
        };
        let Some(spec) = p.bind(b, tctx).map_err(at)? else { continue };
        let (columns, include) = match &spec.kind {
            ConstraintSpecKind::PrimaryKey { columns, include } => {
                if out.iter().any(|c| matches!(c.kind, ConstraintSpecKind::PrimaryKey { .. })) {
                    return Err(diag::with_position(errors::multiple_primary_keys(&tctx.table_name), p.pos));
                }
                (columns, include)
            }
            ConstraintSpecKind::Unique { columns, include, .. } => (columns, include),
            _ => continue,
        };
        for c in columns.iter().chain(include) {
            if tctx.columns.iter().any(|(n, _)| n == c) {
                continue;
            }
            if is_system_column_name(c) {
                return Err(PgError::new(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "index creation on system columns is not supported",
                ));
            }
            return Err(diag::with_position(errors::key_column_does_not_exist(c), p.pos));
        }
        out.push(spec);
    }
    Ok(merge_equal_keys(out))
}

/// `transformIndexConstraints` creates one index for constraints over the same key (`PRIMARY KEY (a),
/// UNIQUE (a)`): the primary key, else the first one, stays and takes the other's name if it has none.
fn merge_equal_keys(mut specs: Vec<ConstraintSpec>) -> Vec<ConstraintSpec> {
    type IndexKey<'a> = (&'a [String], &'a [String], bool, bool, bool, bool);
    fn key(c: &ConstraintSpec) -> Option<IndexKey<'_>> {
        let (columns, include, nulls) = match &c.kind {
            ConstraintSpecKind::PrimaryKey { columns, include } => (columns, include, false),
            ConstraintSpecKind::Unique { columns, include, nulls_not_distinct } => (columns, include, *nulls_not_distinct),
            _ => return None,
        };
        Some((columns, include, nulls, c.deferrable, c.initially_deferred, c.period))
    }
    specs.sort_by_key(|c| !matches!(c.kind, ConstraintSpecKind::PrimaryKey { .. }));
    let mut out: Vec<ConstraintSpec> = Vec::with_capacity(specs.len());
    for spec in specs {
        match out.iter_mut().find(|o| key(o) == key(&spec)) {
            Some(prior) => prior.name = prior.name.take().or(spec.name),
            None => out.push(spec),
        }
    }
    out
}

/// Defaults and generation expressions of every local column, in column order (`AddRelationNewConstraints`).
fn bind_column_exprs(
    b: &mut Binder,
    ct: &CreateTable,
    likes: &[LikeSource],
    columns: &mut [ColumnSpec],
    written: &[usize],
    like_of: &[(usize, usize)],
    scope: &[(String, TypeId)],
) -> Result<()> {
    let is_generated =
        |d: &ColumnDef| d.options.iter().any(|o| matches!(o.option, ColumnOption::Generated { generation_expr: Some(_), .. }));
    let mut generated: Vec<String> = Vec::new();
    for (def, i) in ct.columns.iter().zip(written) {
        if is_generated(def) {
            generated.extend(columns.get(*i).map(|c| c.name.clone()));
        }
    }
    for &(column, like) in like_of {
        if let (Some(column), Some(source)) = (columns.get(column), likes.get(like))
            && source.options.generated && source.rel.column_by_name(&column.name).is_some_and(|c| c.generated.is_some()) {
                generated.push(column.name.clone());
            }
    }
    for (i, column) in columns.iter_mut().enumerate() {
        if let Some((_, like)) = like_of.iter().find(|(c, _)| *c == i) {
            if let Some(source) = likes.get(*like) {
                ddl_like::like_defaults(b, source, scope, column)?;
            }
            continue;
        }
        let Some(def) = written.iter().position(|w| *w == i).and_then(|d| ct.columns.get(d)) else { continue };
        for opt in &def.options {
            match &opt.option {
                ColumnOption::Default(expr) => bind_default(b, expr, column, scope)?,
                ColumnOption::Generated { generation_expr: Some(expr), generation_expr_mode, .. } => {
                    let stored = matches!(generation_expr_mode, Some(GeneratedExpressionMode::Stored));
                    bind_generated(b, expr, stored, column, scope, &generated)?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn scope_name(scope: &[(String, TypeId)], attnum: i16) -> Option<String> {
    attnum_index(attnum).and_then(|i| scope.get(i)).map(|(n, _)| n.clone())
}

fn bind_default(b: &mut Binder, expr: &Expr, column: &mut ColumnSpec, scope: &[(String, TypeId)]) -> Result<()> {
    let mut refs: Vec<i16> = Vec::new();
    let names = |a: i16| scope_name(scope, a);
    let (bound, stored_default) = stored::bind_ddl_column_default(
        b,
        expr,
        column.type_id,
        None,
        &column.name,
        &mut refs,
        &names,
        false,
    )?;
    stored::reject_regrole_constants(&bound)?;
    column.default = Some(stored_default);
    Ok(())
}

/// A generation expression reads no generated column (PG `check_nested_generated`).
pub(super) fn reject_generated_refs(
    bound: &crate::ir::BoundExpr,
    refs: &[i16],
    names: &dyn Fn(i16) -> Option<String>,
    is_generated: &dyn Fn(i16, &str) -> bool,
) -> Result<()> {
    let Some((attnum, name)) =
        refs.iter().filter_map(|a| names(*a).map(|n| (*a, n))).find(|(a, n)| is_generated(*a, n))
    else {
        return Ok(());
    };
    // The error position is the offending column reference (PG ParseState location).
    let mut ref_pos: Option<u32> = None;
    bound.walk(&mut |x| {
        if ref_pos.is_none()
            && let crate::ir::ExprKind::Column(c) = &x.kind
                && c.levels_up == 0 && c.attnum == attnum && c.pos > 0 {
                    ref_pos = Some(c.pos);
                }
        ref_pos.is_none()
    });
    Err(diag::with_position(
        PgError::new(
            SqlState::INVALID_OBJECT_DEFINITION,
            format!("cannot use generated column \"{name}\" in column generation expression"),
        )
        .with_detail("A generated column cannot reference another generated column."),
        ref_pos,
    ))
}

/// `GENERATED ALWAYS AS (expr) [STORED|VIRTUAL]`. `generated` names the statement's generated columns,
/// which the expression may not use.
fn bind_generated(
    b: &mut Binder,
    expr: &Expr,
    is_stored: bool,
    column: &mut ColumnSpec,
    scope: &[(String, TypeId)],
    generated: &[String],
) -> Result<()> {
    if !is_stored {
        check_virtual_generated_type(b.env, &column.name, column.type_id.oid)?;
    }
    let mut refs: Vec<i16> = Vec::new();
    let names = |a: i16| scope_name(scope, a);
    // The table does not exist yet: column references are recorded against the SELF_REL placeholder,
    // rewritten to the new OID by the catalog (PG records the generation expression's column dependencies
    // as Normal edges).
    let (bound, stored_gen) = stored::bind_ddl_expr(
        b,
        expr,
        ExprCtx::generated(),
        Some(column.type_id),
        Some(pgarbor_catalog::ddl::spec::SELF_REL),
        &mut refs,
        &names,
    )?;
    reject_generated_refs(&bound, &refs, &names, &|_, name| generated.iter().any(|g| g == name))?;
    if inlined_volatility(b, &bound)? != Volatility::Immutable {
        return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, "generation expression is not immutable"));
    }
    if !is_stored {
        let mut e = expr;
        while let Expr::Nested(inner) = e {
            e = inner;
        }
        // PG points at the offending node; for a function that is where its name is written.
        let pos = user_function_name(&bound).and_then(|name| {
            let mut at = None;
            let _ = sqlparser::ast::visit_expressions(e, |node| {
                let named = matches!(node, Expr::Function(f) if f.name.0.last()
                    .and_then(|p| p.as_ident()).is_some_and(|i| i.value.eq_ignore_ascii_case(&name)));
                if named {
                    at = b.pos(node);
                    return std::ops::ControlFlow::Break(());
                }
                std::ops::ControlFlow::Continue(())
            });
            at
        });
        check_virtual_generated_security(&bound, pos.or_else(|| b.pos(e)))?;
    }
    let kind = if is_stored { GeneratedKind::Stored } else { GeneratedKind::Virtual };
    column.generated = Some(GeneratedSpec { kind, expr: stored_gen });
    Ok(())
}

/// The identity option list of the next `AS IDENTITY` in the statement: the parsed group from
/// `identity_opts` (its options and `SEQUENCE NAME`), or, when the statement was not extracted, the
/// sqlparser option list with no name.
pub(super) fn identity_option_list(
    b: &mut Binder,
    ast_options: Option<&[AstSequenceOption]>,
) -> Result<(Vec<AstSequenceOption>, Option<String>, Option<bool>)> {
    match b.identity_groups.pop_front() {
        Some(g) => {
            if let Some(too_many) = &g.sequence_too_many_parts {
                return Err(PgError::syntax(
                    format!("improper relation name (too many dotted names): {too_many}"),
                    None,
                ));
            }
            // PG 18.7 `parse_utilcmd.c:441-455,518` silently drops `rv->catalogname` on a 3-part
            // `SEQUENCE NAME` instead of raising a cross-database error.
            let _ = &g.sequence_catalog;
            // PG 18 resolves the table by its name in the sequence's schema, so a schema that is not
            // the table's own fails as an unknown relation (42P01), not as a schema mismatch.
            if let Some(schema) = &g.sequence_schema {
                let table_schema = b.scratch.get("identity_schema").map(String::as_str);
                if table_schema != Some(schema.as_str()) {
                    let table = b.scratch.get("identity_relname").cloned().unwrap_or_default();
                    return Err(pgarbor_catalog::errors::relation_does_not_exist(Some(schema), &table));
                }
            }
            Ok((g.options, g.sequence_name, g.logged))
        }
        None => Ok((ast_options.map(|o| o.to_vec()).unwrap_or_default(), None, None)),
    }
}

/// `CREATE TABLE name [(cols)] AS query [WITH [NO] DATA]` (called by `bind_create_table` when
/// `ct.query` is set).
pub fn bind_create_table_as(b: &mut Binder, ct: &CreateTable) -> Result<BoundStatement> {
    with_access_method(b, ct, bind_create_table_as_plain)
}

fn bind_create_table_as_plain(b: &mut Binder, ct: &CreateTable) -> Result<BoundStatement> {
    let Some(query) = ct.query.as_deref() else {
        return Err(PgError::internal("CREATE TABLE AS bound without a query"));
    };
    let pos = b.pos(&ct.name);
    reject_unsupported_table(ct, pos)?;
    for (set, what) in [
        (ct.inherits.is_some(), "INHERITS"),
        (ct.partition_by.is_some(), "PARTITION BY"),
        (ct.partition_of.is_some(), "PARTITION OF"),
    ] {
        if set {
            return Err(diag::syntax_error_near(what, pos));
        }
    }
    if let Some(tc) = ct.constraints.first() {
        return Err(syntax_near(&tc.to_string(), pos));
    }
    for def in &ct.columns {
        if !matches!(def.data_type, DataType::Unspecified) || !def.options.is_empty() {
            let npos = b.pos_span(def.name.span);
            return Err(diag::syntax_error_near(&def.name.value, npos));
        }
    }
    let qn = b.qual(&ct.name)?;
    check_catalog(b, &qn)?;
    let persistence = if ct.temporary {
        Persistence::Temp
    } else if ct.unlogged {
        Persistence::Unlogged
    } else {
        Persistence::Permanent
    };
    let (namespace, persistence) = ctas_creation_target(b, &qn, persistence)?;
    let on_commit = ddl_partition::bind_on_commit(ct, persistence == Persistence::Temp)?;
    let options = bind_table_options(&ct.table_options)?;
    let aliases: Vec<String> = ct.columns.iter().map(|c| b.ident(&c.name)).collect();
    let bq = select::bind_query(
        b,
        query,
        &QueryCtx { column_aliases: Vec::new(), top_level: false, keep_unknown_outputs: false },
    )?;
    let columns = ctas_columns(b, &bq, &aliases)?;
    order::check_ctas_collations(b, &bq, &columns)?;
    // PG checks the target name after analysis and before the query runs. A relation that exists is
    // either skipped (IF NOT EXISTS) or refused (42P07) here, so the planner never folds the query
    // (e.g. `1 / 0`) for a statement that creates nothing.
    if b.env.snapshot().class_in_namespace(namespace, &qn.name).is_some() {
        if ct.if_not_exists {
            return Ok(BoundStatement::Noop {
                tag: "CREATE TABLE AS".to_string(),
                notices: vec![pgarbor_catalog::errors::relation_already_exists_skipping(&qn.name)],
            });
        }
        return Err(pgarbor_catalog::errors::relation_already_exists(&qn.name));
    }
    let with_data = ct.with_data.as_ref().is_none_or(|w| w.data);
    let table = CreateTableSpec {
        namespace,
        name: qn.name,
        owner: b.env.current_user(),
        kind: RelKind::Table,
        persistence,
        columns,
        constraints: Vec::new(),
        options,
        if_not_exists: ct.if_not_exists,
        inherits: Vec::new(),
        extra: pgarbor_catalog::ddl::spec::CreateTableExtra { on_commit, ..Default::default() },
    };
    Ok(BoundStatement::CreateTableAs(Box::new(BoundCreateTableAs { table, query: Box::new(bq), with_data, select_into: false, execute: None, from_execute: false })))
}

/// `CREATE TABLE ... AS EXECUTE`: bind the statement around its placeholder query and attach the
/// EXECUTE. The column list is kept aside until the prepared statement's columns are known.
pub fn bind_create_table_as_execute(b: &mut Binder, create: &Statement, execute: &Statement) -> Result<BoundStatement> {
    let Statement::CreateTable(ct) = create else {
        return Err(PgError::internal("CREATE TABLE AS EXECUTE without a CREATE TABLE"));
    };
    let mut ct = ct.clone();
    let aliases: Vec<String> = ct.columns.iter().map(|c| b.ident(&c.name)).collect();
    if let Some(def) = ct.columns.iter().find(|d| !matches!(d.data_type, DataType::Unspecified) || !d.options.is_empty()) {
        let pos = b.pos_span(def.name.span);
        return Err(diag::syntax_error_near(&def.name.value, pos));
    }
    ct.columns.clear();
    let mut bound = bind_create_table_as(b, &ct)?;
    if let BoundStatement::CreateTableAs(ctas) = &mut bound {
        let BoundStatement::Execute(exe) = super::plhook::without_variables(b.src, || super::utility::bind_execute(b, execute))? else {
            return Err(PgError::internal("EXECUTE did not bind as EXECUTE"));
        };
        ctas.execute = Some(Box::new((*exe, aliases)));
    }
    Ok(bound)
}

/// A copy of `q` whose top SELECT block no longer carries its `INTO` clause. The statement-level
/// `INTO` names the new table and is taken by [`bind_select_into`]; the block itself must bind as a
/// plain query, otherwise `reject_select_extensions` would refuse it. Nested `INTO` still fails there.
fn query_without_into(q: &Query) -> Query {
    let mut inner = q.clone();
    clear_leftmost_into(&mut inner.body);
    inner
}

/// Clears the `INTO` of the leftmost SELECT leaf of a set-operation body (see
/// `select::leftmost_select_into`); other leaves keep theirs so they are still rejected.
fn clear_leftmost_into(body: &mut SetExpr) {
    match body {
        SetExpr::Select(sel) => sel.into = None,
        SetExpr::SetOperation { left, .. } => clear_leftmost_into(left),
        _ => {}
    }
}

/// `SELECT ... INTO [TEMP] t FROM ...` (statement-level; `into` taken from the top SELECT block).
pub fn bind_select_into(b: &mut Binder, q: &Query, into: &SelectInto) -> Result<BoundStatement> {
    let target = match into.targets.as_slice() {
        [one] => one,
        _ => return Err(diag::syntax_error_near("INTO", None)),
    };
    let pos = b.pos(target);
    let qn = into_name(b, target, pos)?;
    check_catalog(b, &qn)?;
    let persistence = if into.temporary {
        Persistence::Temp
    } else if into.unlogged {
        Persistence::Unlogged
    } else {
        Persistence::Permanent
    };
    let (namespace, persistence) = ctas_creation_target(b, &qn, persistence)?;
    let inner = query_without_into(q);
    let bq = select::bind_query(
        b,
        &inner,
        &QueryCtx { column_aliases: Vec::new(), top_level: false, keep_unknown_outputs: false },
    )?;
    // PG checks the target after analyzing the query and before planning it or defining columns.
    if b.env.snapshot().class_in_namespace(namespace, &qn.name).is_some() {
        return Err(pgarbor_catalog::errors::relation_already_exists(&qn.name));
    }
    let columns = ctas_columns(b, &bq, &[])?;
    order::check_ctas_collations(b, &bq, &columns)?;
    let table = CreateTableSpec {
        namespace,
        name: qn.name,
        owner: b.env.current_user(),
        kind: RelKind::Table,
        persistence,
        columns,
        constraints: Vec::new(),
        options: Vec::new(),
        if_not_exists: false,
        inherits: Vec::new(),
        extra: Default::default(),
    };
    Ok(BoundStatement::CreateTableAs(Box::new(BoundCreateTableAs { table, query: Box::new(bq), with_data: true, select_into: true, execute: None, from_execute: false })))
}

// ---------------------------------------------------------------------------------------------
// Table level
// ---------------------------------------------------------------------------------------------

/// Rejects CREATE TABLE forms PGArbor does not implement (0A000) and syntax PostgreSQL does not have.
/// Take the markers of `USING method` and `TABLESPACE name` off the table name, bind the statement and record
/// both on the resulting table spec.
fn with_access_method(
    b: &mut Binder,
    ct: &CreateTable,
    bind: fn(&mut Binder, &CreateTable) -> Result<BoundStatement>,
) -> Result<BoundStatement> {
    let mut marked = ct.clone();
    let access_method = crate::names::take_marked(&mut marked.name, crate::parser::TABLE_AM_MARKER);
    let tablespace = crate::names::take_marked(&mut marked.name, crate::parser::TABLESPACE_MARKER);
    if access_method.is_none() && tablespace.is_none() {
        return bind(b, ct);
    }
    let mut statement = bind(b, &marked)?;
    let extra = match &mut statement {
        BoundStatement::CreateTable(spec) => &mut spec.extra,
        BoundStatement::CreateTableAs(ctas) => &mut ctas.table.extra,
        _ => return Ok(statement),
    };
    extra.access_method = access_method;
    extra.tablespace = tablespace;
    Ok(statement)
}

fn reject_unsupported_table(ct: &CreateTable, pos: Option<u32>) -> Result<()> {
    if ct.or_replace {
        return Err(diag::syntax_error_near("TABLE", pos));
    }
    if ct.global.is_some() && !ct.temporary {
        return Err(diag::syntax_error_near(if ct.global == Some(true) { "GLOBAL" } else { "LOCAL" }, pos));
    }
    let checks: &[(bool, &str)] = &[
        (ct.external, "EXTERNAL TABLE"),
        (ct.dynamic, "DYNAMIC TABLE"),
        (ct.transient, "TRANSIENT TABLE"),
        (ct.volatile, "VOLATILE TABLE"),
        (ct.iceberg, "ICEBERG TABLE"),
        (ct.snapshot, "SNAPSHOT TABLE"),
        // Only a form the parser did not rewrite (not PostgreSQL syntax) reaches this.
        (ct.like.is_some(), "CREATE TABLE ... LIKE"),
        (ct.clone.is_some(), "CREATE TABLE ... CLONE"),
        (ct.for_values.is_some() && ct.partition_of.is_none(), "FOR VALUES"),
        (ct.comment.is_some(), "COMMENT"),
        (ct.on_cluster.is_some(), "ON CLUSTER"),
        (ct.order_by.is_some(), "ORDER BY"),
        (ct.cluster_by.is_some() || ct.clustered_by.is_some(), "CLUSTER BY"),
        (ct.primary_key.is_some(), "PRIMARY KEY clause"),
        (ct.location.is_some() || ct.file_format.is_some() || ct.hive_formats.is_some(), "external storage clauses"),
        (ct.without_rowid, "WITHOUT ROWID"),
        (ct.version.is_some(), "table VERSION clause"),
    ];
    for (set, what) in checks {
        if *set {
            return Err(diag::unsupported_construct(what, pos));
        }
    }
    Ok(())
}

/// `WITH (name=value, ...)` storage parameters, rendered as `name=value`.
fn bind_table_options(opts: &CreateTableOptions) -> Result<Vec<String>> {
    match opts {
        CreateTableOptions::None => Ok(Vec::new()),
        CreateTableOptions::With(list) => {
            let mut out = Vec::with_capacity(list.len());
            for opt in list {
                out.extend(storage_option_text(opt)?);
            }
            pgarbor_catalog::ddl::alter_column::check_heap_options(&out)?;
            Ok(out.into_iter().map(|(name, text)| format!("{name}={text}")).collect())
        }
        _ => Err(diag::unsupported_construct("table options other than WITH (...)", None)),
    }
}

/// A heap storage parameter (reloptions.c) as `name=value`, checked.
pub(super) fn storage_option(opt: &SqlOption) -> Result<Option<String>> {
    let Some((name, text)) = storage_option_text(opt)? else { return Ok(None) };
    // Names, types and ranges are checked by the catalog; the text is stored as written.
    pgarbor_catalog::ddl::alter_column::check_heap_option(&name, &text)?;
    Ok(Some(format!("{name}={text}")))
}

/// Name and value text of a heap storage parameter. Bare names supply `true`, and the same validation applies to
/// both explicit and implicit values. `None` for `oids = false`, which stores nothing.
fn storage_option_text(opt: &SqlOption) -> Result<Option<(String, String)>> {
    let (key, raw) = match opt {
        SqlOption::KeyValue { key, value } => (key, value.to_string()),
        SqlOption::Ident(key) => (key, "true".to_string()),
        _ => return Err(syntax_near(&opt.to_string(), None)),
    };
    let name = fold_ident(key);
    if name == "oids" {
        // tablecmds.c `interpretOidsOption`: `oids = false` is the default and stores nothing; true is
        // rejected. The value is a Boolean (defGetBoolean: a word or string `true`, `false`, `on` or
        // `off`, or the integer 0 or 1; else 42601 `oids requires a Boolean value`).
        let text = match opt {
            SqlOption::KeyValue { value: Expr::Value(v), .. } => v.value.clone().into_string(),
            SqlOption::KeyValue { value: Expr::Identifier(word), .. } => Some(word.value.clone()),
            _ => None,
        };
        let on = match text.as_deref().unwrap_or(&raw).to_ascii_lowercase().as_str() {
            "true" | "on" => true,
            "false" | "off" => false,
            // A quoted number keeps its quotes in `raw`, so only an integer parses.
            _ => match raw.parse::<i64>() {
                Ok(0) => false,
                Ok(1) => true,
                _ => return Err(diag::syntax("oids requires a Boolean value", None)),
            },
        };
        if on {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "tables declared WITH OIDS are not supported"));
        }
        return Ok(None);
    }
    // `defGetString` (define.c): the option is the text of the value, not its SQL spelling, so
    // '70', E'70', $$70$$ and "70" are all 70. A leading `+` is dropped by the grammar (NumericOnly).
    let text = match opt {
        SqlOption::KeyValue { value: Expr::Value(v), .. } => v.value.clone().into_string().unwrap_or(raw),
        SqlOption::KeyValue { value: Expr::Identifier(word), .. } => fold_ident(word),
        SqlOption::KeyValue { value: Expr::UnaryOp { op: UnaryOperator::Plus, expr }, .. } => expr.to_string(),
        _ => raw,
    };
    Ok(Some((name, text)))
}

// ---------------------------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------------------------

/// The name must be in this database (3-part names); cross-database references are 0A000.
fn check_catalog(b: &Binder, qn: &QualName) -> Result<()> {
    match &qn.catalog {
        Some(cat) if cat != &b.ctx.session.database => {
            Err(diag::cross_database_relation(&format!("{cat}.{}", qn.display()), qn.pos))
        }
        _ => Ok(()),
    }
}

/// Plain CREATE TABLE reports the RangeVar location (`transformCreateStmt` installs a parser
/// errposition callback); CREATE TABLE AS / SELECT INTO resolve the namespace in `DefineRelation`
/// at execution time, without a position.
fn creation_target(b: &Binder, qn: &QualName, persistence: Persistence) -> Result<(Oid, Persistence)> {
    let target = b.env.relation_creation_target(qn.schema.as_deref(), &qn.name, persistence);
    // The system-catalog refusal comes from `heap_create` in PG, after the callback is gone.
    let (ns, persistence) = target.map_err(|e| match e.sqlstate {
        SqlState::INSUFFICIENT_PRIVILEGE => e,
        _ => diag::with_position(e, qn.pos),
    })?;
    b.env.check_schema_create(ns).map_err(|e| diag::with_position(e, qn.pos))?;
    Ok((ns, persistence))
}

/// The table whose identity `SEQUENCE NAME` options are about to bind (`identity_option_list`).
pub(super) fn remember_identity_table(b: &mut Binder, namespace: Oid, relname: &str) {
    if let Some(ns) = b.env.snapshot().namespace(namespace) {
        let schema = ns.name.clone();
        b.scratch.insert("identity_schema", schema);
    }
    b.scratch.insert("identity_relname", relname.to_string());
}

/// The schema and persistence a CREATE TABLE AS / SELECT INTO creates in. The CREATE privilege on the schema is
/// not checked here: PG checks it when the table is created, after the query is planned and after the target name
/// is found taken (`ExecCreateTableAs`), so `exec_create_table_as` makes that check.
fn ctas_creation_target(b: &Binder, qn: &QualName, persistence: Persistence) -> Result<(Oid, Persistence)> {
    b.env.relation_creation_target(qn.schema.as_deref(), &qn.name, persistence)
}

/// Target of `SELECT ... INTO name`: one to three identifiers.
fn into_name(b: &mut Binder, target: &Expr, pos: Option<u32>) -> Result<QualName> {
    let idents: Vec<&Ident> = match target {
        Expr::Identifier(id) => vec![id],
        Expr::CompoundIdentifier(ids) => ids.iter().collect(),
        _ => return Err(diag::syntax_error_near("INTO", pos)),
    };
    if idents.is_empty() || idents.len() > 3 {
        return Err(diag::syntax_error_near("INTO", pos));
    }
    let mut parts: Vec<String> = idents.iter().map(|id| b.ident(id)).collect();
    let n = parts.len();
    let name = parts.pop().unwrap_or_default();
    let schema = if n >= 2 { parts.pop() } else { None };
    let catalog = if n == 3 { parts.pop() } else { None };
    Ok(QualName { catalog, schema, name, pos })
}

fn set_implied_not_null(col: &mut ColumnSpec) {
    if col.not_null.is_none() {
        col.not_null = Some(None);
    }
}

// ---------------------------------------------------------------------------------------------
// CREATE TABLE AS / SELECT INTO helpers
// ---------------------------------------------------------------------------------------------

/// Output columns of a query, renamed by the optional column list (42601 when there are more names
/// than columns; 42701 for duplicate output names). Each column keeps the collation the query derives
/// for its output, as PG `create_ctas_internal` copies `exprCollation` into the new column.
pub fn ctas_columns(b: &Binder, bq: &BoundQuery, aliases: &[String]) -> Result<Vec<ColumnSpec>> {
    if aliases.len() > bq.output.len() {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "too many column names were specified"));
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(bq.output.len());
    let mut columns: Vec<ColumnSpec> = Vec::with_capacity(bq.output.len());
    let collations = order::output_collations(b, bq);
    for ((i, out), collation) in bq.output.iter().enumerate().zip(collations) {
        let name: &str = match aliases.get(i) {
            Some(alias) => alias.as_str(),
            None => out.name.as_str(),
        };
        if !seen.insert(name) {
            return Err(PgError::new(SqlState::DUPLICATE_COLUMN, format!("column \"{name}\" specified more than once")));
        }
        let mut column = ColumnSpec::new(name, out.ty);
        column.collation = (collation != 0 && collation != oids::INDETERMINATE_COLLATION).then_some(collation);
        columns.push(column);
    }
    Ok(columns)
}

/// [`ctas_columns`] for a query bound outside a statement binder (`CREATE TABLE AS EXECUTE`).
pub fn ctas_columns_in(ctx: &super::context::BindContext<'_>, bq: &BoundQuery, aliases: &[String]) -> Result<Vec<ColumnSpec>> {
    let src = crate::SourceMap::new("");
    let b = Binder::new(ctx, &src);
    ctas_columns(&b, bq, aliases)
}

// ---------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------

/// `serial`, `bigserial`, `smallserial` and the `serialN` spellings (only an unqualified,
/// unparameterized name, as the grammar would tokenize it).
fn serial_kind(dt: &DataType) -> Option<SerialKind> {
    let DataType::Custom(name, modifiers) = dt else {
        return None;
    };
    if !modifiers.is_empty() {
        return None;
    }
    let [part] = name.0.as_slice() else {
        return None;
    };
    let ObjectNamePart::Identifier(id) = part else {
        return None;
    };
    match fold_ident(id).as_str() {
        "serial" | "serial4" => Some(SerialKind::Int),
        "bigserial" | "serial8" => Some(SerialKind::Big),
        "smallserial" | "serial2" => Some(SerialKind::Small),
        _ => None,
    }
}

fn array_element(dt: &DataType) -> Option<&DataType> {
    let DataType::Array(def) = dt else {
        return None;
    };
    match def {
        ArrayElemTypeDef::SquareBracket(inner, _) | ArrayElemTypeDef::Qualified(inner, _) => Some(inner.as_ref()),
        ArrayElemTypeDef::AngleBracket(inner) | ArrayElemTypeDef::Parenthesis(inner) => Some(inner.as_ref()),
        _ => None,
    }
}

fn is_serial_array(dt: &DataType) -> bool {
    array_element(dt).is_some_and(|inner| serial_kind(inner).is_some())
}

/// 1-based attnum to 0-based index (system columns and 0 have none).
fn attnum_index(attnum: i16) -> Option<usize> {
    attnum.checked_sub(1).and_then(|v| usize::try_from(v).ok())
}

/// 42601 for a per-column rule: `<msg> for column "c" of table "t"`.
fn column_error(msg: &str, col: &str, table: &str) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, format!("{msg} for column \"{col}\" of table \"{table}\""))
}

/// `syntax error at or near "<first word of text>"` (the grammar rejects the construct).
fn syntax_near(text: &str, pos: Option<u32>) -> PgError {
    let word = text.split_whitespace().next().unwrap_or("");
    diag::syntax_error_near(word, pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlparser::ast::ObjectName;

    fn custom(name: &str) -> DataType {
        DataType::Custom(ObjectName::from(vec![Ident::new(name)]), Vec::new())
    }

    fn kv(key: &str, value: &str) -> SqlOption {
        SqlOption::KeyValue { key: Ident::new(key), value: Expr::Identifier(Ident::new(value)) }
    }

    #[test]
    fn serial_pseudo_types_map_to_kinds() {
        assert_eq!(serial_kind(&custom("serial")), Some(SerialKind::Int));
        assert_eq!(serial_kind(&custom("serial4")), Some(SerialKind::Int));
        assert_eq!(serial_kind(&custom("bigserial")), Some(SerialKind::Big));
        assert_eq!(serial_kind(&custom("serial8")), Some(SerialKind::Big));
        assert_eq!(serial_kind(&custom("smallserial")), Some(SerialKind::Small));
        assert_eq!(serial_kind(&custom("serial2")), Some(SerialKind::Small));
        assert_eq!(serial_kind(&custom("text")), None);
    }

    #[test]
    fn serial_arrays_are_detected() {
        let arr = DataType::Array(ArrayElemTypeDef::SquareBracket(Box::new(custom("serial")), None));
        assert!(is_serial_array(&arr));
        assert!(!is_serial_array(&custom("serial")));
    }

    #[test]
    fn fillfactor_option_is_range_checked() {
        assert_eq!(storage_option(&kv("fillfactor", "70")).ok().flatten().as_deref(), Some("fillfactor=70"));
        let err = storage_option(&kv("fillfactor", "5")).err();
        assert_eq!(err.as_ref().map(|e| e.sqlstate), Some(SqlState::INVALID_PARAMETER_VALUE));
        assert_eq!(err.map(|e| e.into_inner().message).as_deref(), Some("value 5 out of bounds for option \"fillfactor\""));
        let err = storage_option(&kv("nosuch_parameter", "on")).err();
        assert_eq!(err.map(|e| e.into_inner().message).as_deref(), Some("unrecognized parameter \"nosuch_parameter\""));
    }

    #[test]
    fn column_errors_use_pg_text() {
        let e = column_error("multiple default values specified", "a", "t");
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR);
        assert_eq!(e.message, "multiple default values specified for column \"a\" of table \"t\"");
    }

    #[test]
    fn attnum_index_maps_one_based_positions() {
        assert_eq!(attnum_index(0), None);
        assert_eq!(attnum_index(-1), None);
        assert_eq!(attnum_index(1), Some(0));
        assert_eq!(attnum_index(3), Some(2));
    }

    #[test]
    fn query_without_into_drops_only_the_statement_target() {
        let dialect = sqlparser::dialect::PostgreSqlDialect {};
        let mut p = sqlparser::parser::Parser::new(&dialect).try_with_sql("SELECT DISTINCT 1 AS z INTO t FROM generate_series(1, 2) n ORDER BY z LIMIT 1").expect("tokenizes");
        let q = p.parse_query().expect("parses");
        let inner = query_without_into(&q);
        assert!(matches!(&*inner.body, SetExpr::Select(sel) if sel.into.is_none() && sel.distinct.is_some()));
        assert!(matches!(&*q.body, SetExpr::Select(sel) if sel.into.is_some()));
        assert_eq!(inner.limit_clause, q.limit_clause);
    }

    #[test]
    fn query_without_into_drops_the_leftmost_set_operation_target() {
        let dialect = sqlparser::dialect::PostgreSqlDialect {};
        let mut p = sqlparser::parser::Parser::new(&dialect).try_with_sql("SELECT 1 AS x INTO su UNION SELECT 2").expect("tokenizes");
        let q = p.parse_query().expect("parses");
        let inner = query_without_into(&q);
        assert!(select::leftmost_select_into(&inner.body).is_none());
        assert!(select::leftmost_select_into(&q.body).is_some());
        assert!(matches!(&*inner.body, SetExpr::SetOperation { right, .. } if matches!(&**right, SetExpr::Select(sel) if sel.into.is_none())));
    }

    #[test]
    fn identity_three_part_sequence_name_ignores_catalog() {
        let mut g = crate::identity_opts::IdentityGroup::default();
        g.sequence_catalog = Some("otherdb".to_string());
        g.sequence_schema = Some("public".to_string());
        g.sequence_name = Some("my_seq".to_string());
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let ctx = crate::binder::BindContext {
            env: &env,
            session: crate::binder::BindSession { database: "postgres".to_string() },
            io_config: pgarbor_types::context::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = crate::source::SourceMap::new("");
        let mut b = Binder::new(&ctx, &src);
        b.identity_groups.push_back(g);
        b.scratch.insert("identity_schema", "public".to_string());
        let (_, seq_name, _) = identity_option_list(&mut b, None).expect("catalog should be ignored");
        assert_eq!(seq_name.as_deref(), Some("my_seq"));
    }
}
