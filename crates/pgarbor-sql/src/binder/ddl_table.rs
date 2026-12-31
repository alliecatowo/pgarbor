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
use pgarbor_catalog::ddl::common::validate_column_specs;
use pgarbor_catalog::ddl::spec::{
    ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec, LikeClauseParts, LikeComment,
};
use pgarbor_catalog::errors;
use pgarbor_catalog::model::{Persistence, RelKind};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::{TypeEnv, TypeId};
use sqlparser::ast::{ColumnDef, CreateTable, CreateTableOptions};

use super::context::Binder;
use super::ddl_constraint::ConstraintTableCtx;
use super::ddl_like::{self, LikeSource};
use super::ddl_partition;
use super::stored;
use super::types;
use crate::diag;
use crate::ir::BoundStatement;
use crate::table_layout::{LikeClause, TableElement};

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
pub(super) fn user_function_name(bound: &crate::ir::BoundExpr) -> Option<String> {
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
    if !layout.syntax_markers.is_empty() {
        b.table_layout = Some(crate::table_layout::TableLayout {
            syntax_markers: layout.syntax_markers.clone(),
            ..Default::default()
        });
    }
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
        transform_column(
            b,
            ColumnTransform { def, written, ct, typed: spec.extra.of_type.is_some(), table: &table, entry: i },
            &mut list,
        )?;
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
pub(super) struct ColumnList {
    pub(super) columns: Vec<ColumnSpec>,
    /// Index in `columns` of each written column definition.
    pub(super) written: Vec<usize>,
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

#[path = "ddl_table_cols.rs"]
mod ddl_table_cols;
#[path = "ddl_table_ctas.rs"]
mod ddl_table_ctas;

pub(super) use ddl_table_cols::{
    identity_option_list, mark_not_null, needs_inherited_not_null, place_constraint_clause,
    reject_generated_refs,
};
use ddl_table_cols::{
    bind_column_exprs, bind_key_constraints, check_unique_keys_cover_partition_key,
    pending_constraints, transform_column, ColumnTransform,
};
pub use ddl_table_ctas::{
    bind_create_table_as, bind_create_table_as_execute, bind_select_into, ctas_columns,
    ctas_columns_in,
};
pub(super) use ddl_table_ctas::{remember_identity_table, storage_option};
use ddl_table_ctas::{
    attnum_index, bind_table_options, check_catalog, column_error, creation_target,
    is_serial_array, reject_unsupported_table, serial_kind, set_implied_not_null, syntax_near,
    with_access_method,
};
