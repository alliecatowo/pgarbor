use std::collections::HashSet;

use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec, SerialKind};
use pgarbor_catalog::model::{Persistence, RelKind};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::oids;
use sqlparser::ast::{
    ArrayElemTypeDef, CreateTable, CreateTableOptions, DataType, Expr, Ident, ObjectNamePart,
    Query, SelectInto, SetExpr, SqlOption, Statement, UnaryOperator,
};

use super::super::context::Binder;
use super::super::ddl_partition;
use super::super::order;
use super::super::select::{self, QueryCtx};
use crate::diag;
use crate::ir::{BoundCreateTableAs, BoundQuery, BoundStatement};
use crate::names::{fold_ident, QualName};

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
        let BoundStatement::Execute(exe) = super::super::plhook::without_variables(b.src, || super::super::utility::bind_execute(b, execute))? else {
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
pub(super) fn with_access_method(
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

pub(super) fn reject_unsupported_table(ct: &CreateTable, pos: Option<u32>) -> Result<()> {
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
pub(super) fn bind_table_options(opts: &CreateTableOptions) -> Result<Vec<String>> {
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
pub(in crate::binder) fn storage_option(opt: &SqlOption) -> Result<Option<String>> {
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
pub(super) fn check_catalog(b: &Binder, qn: &QualName) -> Result<()> {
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
pub(super) fn creation_target(b: &Binder, qn: &QualName, persistence: Persistence) -> Result<(Oid, Persistence)> {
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
pub(in crate::binder) fn remember_identity_table(b: &mut Binder, namespace: Oid, relname: &str) {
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

pub(super) fn set_implied_not_null(col: &mut ColumnSpec) {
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
pub fn ctas_columns_in(ctx: &super::super::context::BindContext<'_>, bq: &BoundQuery, aliases: &[String]) -> Result<Vec<ColumnSpec>> {
    let src = crate::SourceMap::new("");
    let b = Binder::new(ctx, &src);
    ctas_columns(&b, bq, aliases)
}

// ---------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------

/// `serial`, `bigserial`, `smallserial` and the `serialN` spellings (only an unqualified,
/// unparameterized name, as the grammar would tokenize it).
pub(super) fn serial_kind(dt: &DataType) -> Option<SerialKind> {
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

pub(super) fn is_serial_array(dt: &DataType) -> bool {
    array_element(dt).is_some_and(|inner| serial_kind(inner).is_some())
}

/// 1-based attnum to 0-based index (system columns and 0 have none).
pub(super) fn attnum_index(attnum: i16) -> Option<usize> {
    attnum.checked_sub(1).and_then(|v| usize::try_from(v).ok())
}

/// 42601 for a per-column rule: `<msg> for column "c" of table "t"`.
pub(super) fn column_error(msg: &str, col: &str, table: &str) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, format!("{msg} for column \"{col}\" of table \"{table}\""))
}

/// `syntax error at or near "<first word of text>"` (the grammar rejects the construct).
pub(super) fn syntax_near(text: &str, pos: Option<u32>) -> PgError {
    let word = text.split_whitespace().next().unwrap_or("");
    diag::syntax_error_near(word, pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::identity_option_list;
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
