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
//! `CREATE TABLE AS EXECUTE` 0A000. Result `BoundStatement::CreateTableAs`.
use std::collections::HashSet;

use pgarbor_catalog::ddl::common::{is_system_column_name, validate_column_specs};
use pgarbor_catalog::ddl::spec::{
    ColumnSpec, ConstraintSpec, ConstraintSpecKind, CreateTableSpec, GeneratedSpec, IdentitySpec, LikeComment, SerialKind,
};
use pgarbor_catalog::errors;
use pgarbor_catalog::model::{GeneratedKind, IdentityKind, Persistence, RelKind};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, TypeEnv, TypeId};
use sqlparser::ast::{
    ArrayElemTypeDef, ColumnDef, ColumnOption, ColumnOptionDef, CreateTable, CreateTableOptions, DataType, Expr,
    GeneratedAs, GeneratedExpressionMode, Ident, ObjectNamePart, Query, SelectInto, SetExpr,
    SequenceOptions as AstSequenceOption, SqlOption, TableConstraint,
};

use super::context::{Binder, ExprCtx};
use super::ddl_constraint::{self, ConstraintTableCtx};
use super::ddl_like::{self, LikeSource};
use super::ddl_objects::bind_sequence_options;
use super::ddl_partition;
use super::select::{self, QueryCtx};
use super::stored;
use super::types;
use crate::diag;
use crate::ir::{BoundCreateTableAs, BoundQuery, BoundStatement};
use crate::names::{fold_ident, QualName};
use crate::table_layout::{LikeClause, TableElement, TableLayout};

/// heap.c `CheckAttributeType` with `CHKATYPE_IS_VIRTUAL`: 0A000 for a user-defined column type.
pub(super) fn check_virtual_generated_type(col_name: &str, type_oid: Oid) -> Result<()> {
    if type_oid >= pgarbor_common::FIRST_NORMAL_OID {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("virtual generated column \"{col_name}\" cannot have a user-defined type"),
        )
        .with_detail("Virtual generated columns that make use of user-defined types are not yet supported."));
    }
    Ok(())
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

/// PostgreSQL `MaxHeapAttributeNumber`.
const MAX_TABLE_COLUMNS: usize = 1600;
/// 54011 `tables can have at most 1600 columns` (heap.c `MergeAttributes`).
const TOO_MANY_COLUMNS: SqlState = SqlState(*b"54011");

/// Bind CREATE TABLE (module docs). Errors come in PostgreSQL's order: column definitions and LIKE
/// clauses, key constraints, the relation itself (`DefineRelation`), then defaults, partitioning, CHECKs
/// and foreign keys.
pub fn bind_create_table(b: &mut Binder, ct: &CreateTable) -> Result<BoundStatement> {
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
    let layout = b.table_layout.take().unwrap_or_default();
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
    let exists = b.env.snapshot().class_in_namespace(namespace, &table).is_some();
    if exists && ct.if_not_exists {
        // transformCreateStmt stops here; the catalog reports the notice.
        return Ok(BoundStatement::CreateTable(Box::new(spec)));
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
            likes.push(add_like(b, like, &mut list, &mut comments)?);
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
        likes.push(add_like(b, like, &mut list, &mut comments)?);
    }
    let hierarchy = ddl_partition::bind_hierarchy(b, ct)?;
    let mut columns = list.columns;
    let scope: Vec<(String, TypeId)> = hierarchy.scope(&columns);
    let schema = b.env.snapshot().namespace(namespace).map(|n| n.name.clone());
    let tctx = ConstraintTableCtx { table_name: table.clone(), table_oid: None, columns: scope.clone(), schema };
    let pending = pending_constraints(ct, &layout, &columns, &list.written);
    let mut constraints = bind_key_constraints(b, &pending, &tctx)?;

    // DefineRelation.
    spec.extra.on_commit = ddl_partition::bind_on_commit(ct, persistence == Persistence::Temp)?;
    if ct.partition_by.is_some() {
        spec.kind = RelKind::PartitionedTable;
        if !hierarchy.inherits.is_empty() {
            return Err(PgError::new(
                SqlState::INVALID_OBJECT_DEFINITION,
                "cannot create partitioned table as inheritance child",
            ));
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
    stored::table_expr_scope(b, &table, &scope)?;
    let outcome = bind_column_exprs(b, ct, &likes, &mut columns, &list.written, &list.like_of, &scope);
    b.scopes.pop();
    outcome?;
    spec.extra.partition_of = match (hierarchy.partition_parent, &ct.for_values) {
        (Some(parent), Some(fv)) => {
            let after = ct.partition_of.as_ref().and_then(|n| ddl_partition::after_parent_name(b, n));
            Some(ddl_partition::bind_partition_bound(b, parent, fv, after)?)
        }
        (Some(_), None) => return Err(diag::syntax_error_near("FOR", pos)),
        _ => None,
    };
    if let Some(by) = &ct.partition_by {
        stored::table_expr_scope(b, &table, &scope)?;
        let key = ddl_partition::bind_partition_by(b, by, &scope, &columns, &layout);
        b.scopes.pop();
        spec.extra.partition_key = Some(key?);
    }
    for fk in [false, true] {
        for p in pending.iter().filter(|p| !p.is_key() && p.is_foreign_key() == fk) {
            constraints.extend(p.bind(b, &tctx)?);
        }
    }
    for like in &likes {
        spec.extra.like_objects.extend(ddl_like::like_objects(b, like, &scope)?);
    }
    spec.extra.comments = comments;
    spec.columns = columns;
    spec.constraints = constraints;
    spec.inherits = hierarchy.parent_oids();
    Ok(BoundStatement::CreateTable(Box::new(spec)))
}

/// `CREATE TABLE name [(cols)] AS query [WITH [NO] DATA]` (called by `bind_create_table` when
/// `ct.query` is set).
/// The identity option list of the next `AS IDENTITY` in the statement: the parsed group from
/// `identity_opts` (its options and `SEQUENCE NAME`), or, when the statement was not extracted, the
/// sqlparser option list with no name.
pub(super) fn identity_option_list(
    b: &mut Binder,
    ast_options: Option<&[AstSequenceOption]>,
) -> Result<(Vec<AstSequenceOption>, Option<String>)> {
    match b.identity_groups.pop_front() {
        Some(g) => {
            if g.sequence_name_multipart {
                return Err(PgError::unimplemented("SQL-30", "SEQUENCE NAME with a catalog-qualified name"));
            }
            // PG 18 resolves the table by its name in the sequence's schema, so a schema that is not
            // the table's own fails as an unknown relation (42P01), not as a schema mismatch.
            if let Some(schema) = &g.sequence_schema {
                let table_schema = b.scratch.get("identity_schema").map(String::as_str);
                if table_schema != Some(schema.as_str()) {
                    let table = b.scratch.get("identity_relname").cloned().unwrap_or_default();
                    return Err(pgarbor_catalog::errors::relation_does_not_exist(Some(schema), &table));
                }
            }
            Ok((g.options, g.sequence_name))
        }
        None => Ok((ast_options.map(|o| o.to_vec()).unwrap_or_default(), None)),
    }
}

/// `CREATE TABLE name [(cols)] AS query [WITH [NO] DATA]` (called by `bind_create_table` when
/// `ct.query` is set).
pub fn bind_create_table_as(b: &mut Binder, ct: &CreateTable) -> Result<BoundStatement> {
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
            let npos = b.pos_span(def.name.span.clone());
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
    let columns = ctas_columns(&bq, &aliases)?;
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
    let with_data = ct.with_data.as_ref().map_or(true, |w| w.data);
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
    Ok(BoundStatement::CreateTableAs(Box::new(BoundCreateTableAs { table, query: Box::new(bq), with_data })))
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
        SetExpr::SetOperation { left, .. } => clear_leftmost_into(&mut **left),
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
    let columns = ctas_columns(&bq, &[])?;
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
    Ok(BoundStatement::CreateTableAs(Box::new(BoundCreateTableAs { table, query: Box::new(bq), with_data: true })))
}

// ---------------------------------------------------------------------------------------------
// Table level
// ---------------------------------------------------------------------------------------------

/// Rejects CREATE TABLE forms PGArbor does not implement (0A000) and syntax PostgreSQL does not have.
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
                out.extend(storage_option(opt)?);
            }
            Ok(out)
        }
        _ => Err(diag::unsupported_construct("table options other than WITH (...)", None)),
    }
}

/// One storage parameter. Only `fillfactor` exists for heap tables in this engine (reloptions.c
/// messages: 22023 `unrecognized parameter`, `invalid value for integer option`, `value N out of bounds`).
pub(super) fn storage_option(opt: &SqlOption) -> Result<Option<String>> {
    let SqlOption::KeyValue { key, value } = opt else {
        return Err(syntax_near(&opt.to_string(), None));
    };
    let name = fold_ident(key);
    if name == "oids" {
        // tablecmds.c `interpretOidsOption`: `oids = false` is the default and stores nothing; true is
        // rejected. The value is a Boolean (defGetBoolean: 42601 `oids requires a Boolean value`).
        let text = value.to_string();
        let on = match text.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "on" | "yes" | "y" | "1" => true,
            "false" | "f" | "off" | "no" | "n" | "0" => false,
            _ => return Err(diag::syntax("\"oids\" requires a Boolean value", None)),
        };
        if on {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "tables declared WITH OIDS are not supported"));
        }
        return Ok(None);
    }
    let raw = value.to_string();
    if name != "fillfactor" {
        // Other heap parameters (autovacuum_*, vacuum_*, parallel_workers, ...) are checked by the catalog.
        // A quoted value ('off') is the same value as the bare word.
        let text = raw.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')).map_or(raw.as_str(), |t| t).replace("''", "'");
        pgarbor_catalog::ddl::alter_column::check_heap_option(&name, &text)?;
        return Ok(Some(format!("{name}={text}")));
    }
    let text = raw;
    let n: i64 = match text.trim().parse() {
        Ok(n) => n,
        Err(_) => {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for integer option \"fillfactor\": {text}"),
            ))
        }
    };
    if !(10..=100).contains(&n) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("value {n} out of bounds for option \"fillfactor\""),
        )
        .with_detail("Valid values are between \"10\" and \"100\"."));
    }
    Ok(Some(format!("fillfactor={n}")))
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
    let (ns, persistence) = target.map_err(|e| diag::with_position(e, qn.pos))?;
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

fn ctas_creation_target(b: &Binder, qn: &QualName, persistence: Persistence) -> Result<(Oid, Persistence)> {
    let (ns, persistence) = b.env.relation_creation_target(qn.schema.as_deref(), &qn.name, persistence)?;
    b.env.check_schema_create(ns)?;
    Ok((ns, persistence))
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
    let mut parts: Vec<String> = idents.iter().map(|id| b.ident(*id)).collect();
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
/// than columns; 42701 for duplicate output names).
fn ctas_columns(bq: &BoundQuery, aliases: &[String]) -> Result<Vec<ColumnSpec>> {
    if aliases.len() > bq.output.len() {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "too many column names were specified"));
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(bq.output.len());
    let mut columns: Vec<ColumnSpec> = Vec::with_capacity(bq.output.len());
    for (i, out) in bq.output.iter().enumerate() {
        let name: &str = match aliases.get(i) {
            Some(alias) => alias.as_str(),
            None => out.name.as_str(),
        };
        if !seen.insert(name) {
            return Err(PgError::new(SqlState::DUPLICATE_COLUMN, format!("column \"{name}\" specified more than once")));
        }
        columns.push(ColumnSpec::new(name, out.ty.clone()));
    }
    Ok(columns)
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
        assert_eq!(err.map(|e| e.message).as_deref(), Some("value 5 out of bounds for option \"fillfactor\""));
        let err = storage_option(&kv("nosuch_parameter", "on")).err();
        assert_eq!(err.map(|e| e.message).as_deref(), Some("unrecognized parameter \"nosuch_parameter\""));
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
}
