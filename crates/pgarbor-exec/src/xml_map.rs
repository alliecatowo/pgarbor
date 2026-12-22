//! The SQL/XML mapping functions (`table_to_xml`, `query_to_xml`, `cursor_to_xml`,
//! `schema_to_xml`, `database_to_xml` and their `xmlschema` forms; PG `xml.c`). Like PG they read
//! the tables by running SQL, so privileges and row security apply as for any query.

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_plan::plan::{CteBodyPlan, NodeKind, PlanNode};
use pgarbor_sql::ir::{BoundQuery, BoundStatement, CteBody, LockStrength, QueryBody, RangeKind};
use pgarbor_types::catalog_data::BuiltinProc;
use pgarbor_types::xml::{self, mapping, mapping::SchemaType};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::cursors::{self, Direction};
use crate::{spi, Executor};

const LEASE: &str = "w3b-006";

pub fn handles(name: &str) -> bool {
    pgarbor_types::func::XML_MAPPING_PROCS.contains(&name)
}

/// The rows of a query or cursor with their column names and types.
struct Data {
    columns: Vec<(String, TypeId)>,
    rows: Vec<Vec<Datum>>,
}

/// What the arguments after the source say about the output.
#[derive(Clone, Copy)]
struct Options<'a> {
    nulls: bool,
    tableforest: bool,
    targetns: &'a str,
}

struct Table {
    oid: u32,
    namespace: String,
    name: String,
}

fn text(args: &[Datum], i: usize) -> Result<&str> {
    crate::eval_call::text_arg(args, i)
}

fn options(args: &[Datum], first: usize) -> Result<Options<'_>> {
    let flag = |i: usize| match args.get(i) {
        Some(Datum::Bool(b)) => Ok(*b),
        _ => Err(PgError::internal("missing boolean argument")),
    };
    Ok(Options { nulls: flag(first)?, tableforest: flag(first + 1)?, targetns: text(args, first + 2)? })
}

fn oid_value(d: Option<&Datum>) -> Result<u32> {
    match d {
        Some(Datum::Oid(o)) => Ok(*o),
        _ => Err(PgError::internal("missing oid value")),
    }
}

fn literal(s: &str) -> String {
    format!("E'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
}

fn identifier(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Run a catalog query the mapping needs.
fn catalog_rows(cx: &mut ExecContext, sql: &str) -> Result<Vec<Vec<Datum>>> {
    Ok(spi::query_rows(cx, sql)?.1)
}

fn name_value(d: Option<&Datum>) -> Result<String> {
    d.and_then(Datum::as_str).map(str::to_string).ok_or_else(|| PgError::internal("missing name value"))
}

/// PG's error for a statement that writes, run by a read-only SPI call.
fn read_only_error(statement: &BoundStatement, sql: &str) -> PgError {
    let command = match statement {
        BoundStatement::Insert(_) => "INSERT",
        BoundStatement::Update(_) => "UPDATE",
        BoundStatement::Delete(_) => "DELETE",
        BoundStatement::Merge(_) => "MERGE",
        _ => return PgError::unimplemented(LEASE, "utility statements in XML mapping queries"),
    };
    not_in_read_only(command, sql)
}

fn not_in_read_only(command: &str, sql: &str) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("{command} is not allowed in a non-volatile function"))
        .with_context_line(format!("SQL statement \"{sql}\""))
}

/// The strength of the query's own locking clauses that reach a table, through subqueries and views.
fn clause_lock(query: &BoundQuery) -> Option<LockStrength> {
    fn has_table(kind: &RangeKind) -> bool {
        match kind {
            RangeKind::Relation { .. } => true,
            RangeKind::Subquery { query } => match &query.body {
                QueryBody::Select(select) => select.range_table.iter().any(|e| has_table(&e.kind)),
                _ => false,
            },
            _ => false,
        }
    }
    let QueryBody::Select(select) = &query.body else { return None };
    let locks = |of: &[u32]| {
        (1..).zip(&select.range_table).any(|(i, e)| (of.is_empty() || of.contains(&i)) && has_table(&e.kind))
    };
    query.locking.iter().find(|clause| locks(&clause.of)).map(|clause| clause.strength)
}

/// The strength of the outermost row lock below `node`.
fn node_lock(node: &PlanNode) -> Option<LockStrength> {
    match &node.kind {
        NodeKind::LockRows(lock) => Some(lock.strength),
        _ => node.children().into_iter().find_map(node_lock),
    }
}

/// PG refuses row locks in a read-only SPI call, wherever in the statement they are.
fn check_no_row_locks(query: &BoundQuery, plan: Option<&pgarbor_plan::Plan>, sql: &str) -> Result<()> {
    let planned = plan.and_then(|plan| {
        let ctes = plan.ctes.iter().flat_map(|cte| match &cte.body {
            CteBodyPlan::Query(node) | CteBodyPlan::Modify(node) => vec![node],
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => vec![non_recursive, recursive],
        });
        std::iter::once(&plan.root).chain(ctes).chain(plan.subplans.iter().map(|s| &s.plan)).find_map(node_lock)
    });
    let Some(strength) = clause_lock(query).or(planned) else { return Ok(()) };
    let clause = match strength {
        LockStrength::Update => "FOR UPDATE",
        LockStrength::NoKeyUpdate => "FOR NO KEY UPDATE",
        LockStrength::Share => "FOR SHARE",
        LockStrength::KeyShare => "FOR KEY SHARE",
    };
    Err(not_in_read_only(&format!("SELECT {clause}"), sql))
}

/// The query of `query_to_xml`: it runs read-only, and the last result is the one mapped.
fn run_query(cx: &mut ExecContext, sql: &str, execute: bool) -> Result<Data> {
    let mut data = None;
    for raw in &spi::parse(sql)? {
        let bound = spi::bind(cx, raw, &[], None)?;
        let BoundStatement::Query(query) = &bound.statement else {
            return Err(read_only_error(&bound.statement, sql));
        };
        if let Some(statement) = query.ctes.iter().find_map(|cte| match &cte.body {
            CteBody::Modify(statement) => Some(statement),
            _ => None,
        }) {
            return Err(read_only_error(statement, sql));
        }
        let columns = pgarbor_plan::planner::output_columns(query).into_iter().map(|c| (c.name, c.type_id)).collect();
        // Planned even when only the schema is wanted: a subquery's row lock shows in the plan.
        let types = spi::merged_types(&[], &bound.param_types);
        let plan = spi::plan(cx, &bound.statement, &types)?;
        check_no_row_locks(query, plan.as_ref(), sql)?;
        let rows = if execute {
            spi::execute_bound(cx, &bound.statement, plan.as_ref(), &types, &[])?.rows
        } else {
            Vec::new()
        };
        data = Some(Data { columns, rows });
    }
    data.ok_or_else(|| PgError::new(SqlState(*b"42601"), "invalid query"))
}

fn table_of(cx: &mut ExecContext, oid: u32) -> Result<Table> {
    let rows = catalog_rows(
        cx,
        &format!(
            "SELECT n.nspname, c.relname FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n \
             ON n.oid = c.relnamespace WHERE c.oid = {oid}"
        ),
    )?;
    let row = rows.first().ok_or_else(|| {
        PgError::new(SqlState(*b"42P01"), format!("relation with OID {oid} does not exist"))
    })?;
    Ok(Table { oid, namespace: name_value(row.first())?, name: name_value(row.get(1))? })
}

fn table_data(cx: &mut ExecContext, table: &Table) -> Result<Data> {
    let sql = format!("SELECT * FROM {}.{}", identifier(&table.namespace), identifier(&table.name));
    run_query(cx, &sql, true)
}

fn table_columns(cx: &mut ExecContext, oid: u32) -> Result<Vec<(String, TypeId)>> {
    let rows = catalog_rows(
        cx,
        &format!(
            "SELECT attname, atttypid FROM pg_catalog.pg_attribute \
             WHERE attrelid = {oid} AND attnum > 0 AND NOT attisdropped ORDER BY attnum"
        ),
    )?;
    rows.iter().map(|r| Ok((name_value(r.first())?, TypeId::of(oid_value(r.get(1))?)))).collect()
}

fn schema_type(cx: &mut ExecContext, oid: u32) -> Result<SchemaType> {
    let rows = catalog_rows(
        cx,
        &format!(
            "SELECT n.nspname, t.typname, t.typbasetype FROM pg_catalog.pg_type t \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace WHERE t.oid = {oid}"
        ),
    )?;
    let row = rows.first().ok_or_else(|| PgError::internal(format!("cache lookup failed for type {oid}")))?;
    let base = match oid_value(row.get(2))? {
        0 => None,
        mut base => {
            // The restriction names the type at the bottom of a chain of domains.
            loop {
                let next = catalog_rows(cx, &format!("SELECT typbasetype FROM pg_catalog.pg_type WHERE oid = {base}"))?;
                match oid_value(next.first().and_then(|r| r.first()))? {
                    0 => break,
                    below => base = below,
                }
            }
            Some(Box::new(schema_type(cx, base)?))
        }
    };
    Ok(SchemaType {
        oid,
        database: cx.se.services.database_name(),
        namespace: name_value(row.first())?,
        name: name_value(row.get(1))?,
        base,
    })
}

fn typed_columns(cx: &mut ExecContext, columns: &[(String, TypeId)]) -> Result<Vec<(String, SchemaType)>> {
    columns.iter().map(|(name, ty)| Ok((name.clone(), schema_type(cx, ty.oid)?))).collect()
}

fn binary_hex(cx: &ExecContext) -> bool {
    cx.se.io_ctx().config.xml_binary_hex
}

/// The schema document of one table or query.
fn single_schema(
    cx: &mut ExecContext,
    table: Option<&Table>,
    columns: &[(String, TypeId)],
    opts: Options,
) -> Result<String> {
    let columns = typed_columns(cx, columns)?;
    let database = cx.se.services.database_name();
    let types: Vec<SchemaType> = columns.iter().map(|(_, t)| t.clone()).collect();
    let mut out = mapping::schema_start(opts.targetns);
    out.push_str(&mapping::type_definitions(&types, binary_hex(cx)));
    let table = table.map(|t| (database.as_str(), t.namespace.as_str(), t.name.as_str()));
    out.push_str(&mapping::table_declarations(table, &columns, opts.nulls, opts.tableforest));
    out.push_str(mapping::SCHEMA_END);
    Ok(out)
}

fn rows_xml(
    cx: &ExecContext,
    out: &mut String,
    table: Option<&str>,
    data: &Data,
    opts: Options,
    top_level: bool,
) -> Result<()> {
    let io = cx.se.io_ctx();
    let names: Vec<String> = data.columns.iter().map(|(n, _)| xml::map_name(n, true, false)).collect();
    for row in &data.rows {
        let mut values = Vec::with_capacity(row.len());
        for ((name, (_, ty)), value) in names.iter().zip(&data.columns).zip(row) {
            let value = if value.is_null() { None } else { Some(xml::sql_value(&io, *ty, value, true)?) };
            values.push((name.clone(), value));
        }
        mapping::row(out, table, &values, opts.nulls, opts.tableforest, opts.targetns, top_level);
    }
    Ok(())
}

/// The mapping of one table or query result.
fn single_xml(
    cx: &ExecContext,
    table: Option<&str>,
    data: &Data,
    schema: Option<&str>,
    opts: Options,
    top_level: bool,
) -> Result<String> {
    let element = table.map_or_else(|| "table".to_string(), |t| xml::map_name(t, true, false));
    let row_element = table.map(|_| element.as_str());
    let mut out = String::new();
    if !opts.tableforest {
        mapping::root_start(&mut out, &element, schema.is_some(), opts.targetns, top_level);
        out.push('\n');
    }
    if let Some(schema) = schema {
        out.push_str(schema);
        out.push_str("\n\n");
    }
    rows_xml(cx, &mut out, row_element, data, opts, top_level)?;
    if !opts.tableforest {
        mapping::root_end(&mut out, &element);
    }
    Ok(out)
}

/// The tables of a schema the user may read.
fn tables_in(cx: &mut ExecContext, namespace: &str) -> Result<Vec<Table>> {
    let rows = catalog_rows(
        cx,
        &format!(
            "SELECT c.oid, c.relname FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n \
             ON n.oid = c.relnamespace WHERE n.nspname = {} AND c.relkind IN ('r', 'm', 'v') \
             AND pg_catalog.has_table_privilege(c.oid, 'SELECT') ORDER BY c.relname",
            literal(namespace)
        ),
    )?;
    rows.iter()
        .map(|r| {
            Ok(Table { oid: oid_value(r.first())?, namespace: namespace.to_string(), name: name_value(r.get(1))? })
        })
        .collect()
}

/// The schemas of the database the user may use.
fn namespaces(cx: &mut ExecContext) -> Result<Vec<String>> {
    let rows = catalog_rows(
        cx,
        "SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname !~ '^pg_' AND nspname <> 'information_schema' \
         AND pg_catalog.has_schema_privilege(nspname, 'USAGE') ORDER BY nspname",
    )?;
    rows.iter().map(|r| name_value(r.first())).collect()
}

/// The type definitions for every column of `tables`.
fn types_of(cx: &mut ExecContext, tables: &[Table]) -> Result<String> {
    let mut types = Vec::new();
    for table in tables {
        let columns = table_columns(cx, table.oid)?;
        types.extend(typed_columns(cx, &columns)?.into_iter().map(|(_, t)| t));
    }
    Ok(mapping::type_definitions(&types, binary_hex(cx)))
}

fn namespace_schema(cx: &mut ExecContext, namespace: &str, opts: Options) -> Result<String> {
    let tables = tables_in(cx, namespace)?;
    let names: Vec<String> = tables.iter().map(|t| t.name.clone()).collect();
    let database = cx.se.services.database_name();
    let mut out = mapping::schema_start(opts.targetns);
    out.push_str(&types_of(cx, &tables)?);
    out.push_str(&mapping::schema_declarations(&database, namespace, &names, opts.tableforest));
    out.push_str(mapping::SCHEMA_END);
    Ok(out)
}

fn database_schema(cx: &mut ExecContext, opts: Options) -> Result<String> {
    let schemas = namespaces(cx)?;
    let mut tables = Vec::new();
    for namespace in &schemas {
        tables.extend(tables_in(cx, namespace)?);
    }
    let database = cx.se.services.database_name();
    let mut out = mapping::schema_start(opts.targetns);
    out.push_str(&types_of(cx, &tables)?);
    out.push_str(&mapping::catalog_declarations(&database, &schemas));
    out.push_str(mapping::SCHEMA_END);
    Ok(out)
}

fn namespace_xml(
    cx: &mut ExecContext,
    namespace: &str,
    schema: Option<&str>,
    opts: Options,
    top_level: bool,
) -> Result<String> {
    let element = xml::map_name(namespace, true, false);
    let mut out = String::new();
    mapping::root_start(&mut out, &element, schema.is_some(), opts.targetns, top_level);
    out.push('\n');
    if let Some(schema) = schema {
        out.push_str(schema);
        out.push_str("\n\n");
    }
    for table in tables_in(cx, namespace)? {
        let data = table_data(cx, &table)?;
        out.push_str(&single_xml(cx, Some(&table.name), &data, None, opts, false)?);
        out.push('\n');
    }
    mapping::root_end(&mut out, &element);
    Ok(out)
}

fn database_xml(cx: &mut ExecContext, schema: Option<&str>, opts: Options) -> Result<String> {
    let element = xml::map_name(&cx.se.services.database_name(), true, false);
    let mut out = String::new();
    mapping::root_start(&mut out, &element, schema.is_some(), opts.targetns, true);
    out.push('\n');
    if let Some(schema) = schema {
        out.push_str(schema);
        out.push_str("\n\n");
    }
    for namespace in namespaces(cx)? {
        out.push_str(&namespace_xml(cx, &namespace, None, opts, false)?);
        out.push('\n');
    }
    mapping::root_end(&mut out, &element);
    Ok(out)
}

fn existing_namespace(cx: &mut ExecContext, name: &str) -> Result<()> {
    let found = catalog_rows(
        cx,
        &format!("SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = {}", literal(name)),
    )?;
    if found.is_empty() {
        return Err(PgError::new(SqlState(*b"3F000"), format!("schema \"{name}\" does not exist")));
    }
    Ok(())
}

/// Fetch `count` rows from an open cursor (negative fetches backward); `None` fetches nothing.
fn cursor_data(cx: &mut ExecContext, name: &str, count: Option<i64>) -> Result<Data> {
    let pid = cx.se.services.backend_pid();
    let txn = cx.txn.txn_id();
    cursors::with_portal(pid, txn, name, |portal| {
        let rows = match count {
            Some(n) => portal.fetch(Direction::Forward, n, true)?.0,
            None => Vec::new(),
        };
        let columns = portal.columns.iter().map(|c| (c.name.clone(), c.type_id)).collect();
        Ok(Data { columns, rows })
    })
}

pub fn call(ex: &mut Executor, proc: &BuiltinProc, args: &[Datum]) -> Result<Datum> {
    let cx: &mut ExecContext = ex.cx;
    let out = match proc.name {
        name @ ("table_to_xml" | "table_to_xmlschema" | "table_to_xml_and_xmlschema") => {
            let opts = options(args, 1)?;
            let table = table_of(cx, oid_value(args.first())?)?;
            if name == "table_to_xmlschema" {
                let columns = table_columns(cx, table.oid)?;
                single_schema(cx, Some(&table), &columns, opts)?
            } else {
                let data = table_data(cx, &table)?;
                let schema = match name {
                    "table_to_xml" => None,
                    _ => Some(single_schema(cx, Some(&table), &data.columns, opts)?),
                };
                single_xml(cx, Some(&table.name), &data, schema.as_deref(), opts, true)?
            }
        }
        name @ ("query_to_xml" | "query_to_xmlschema" | "query_to_xml_and_xmlschema") => {
            let opts = options(args, 1)?;
            let data = run_query(cx, text(args, 0)?, name != "query_to_xmlschema")?;
            let schema = match name {
                "query_to_xml" => None,
                _ => Some(single_schema(cx, None, &data.columns, opts)?),
            };
            match schema {
                Some(schema) if name == "query_to_xmlschema" => schema,
                schema => single_xml(cx, None, &data, schema.as_deref(), opts, true)?,
            }
        }
        "cursor_to_xml" => {
            let opts = options(args, 2)?;
            let count = match args.get(1) {
                Some(Datum::Int4(n)) => i64::from(*n),
                _ => return Err(PgError::internal("missing fetch count")),
            };
            let data = cursor_data(cx, text(args, 0)?, Some(count))?;
            let mut out = String::new();
            if !opts.tableforest {
                mapping::root_start(&mut out, "table", false, opts.targetns, true);
                out.push('\n');
            }
            rows_xml(cx, &mut out, None, &data, opts, true)?;
            if !opts.tableforest {
                mapping::root_end(&mut out, "table");
            }
            out
        }
        "cursor_to_xmlschema" => {
            let opts = options(args, 1)?;
            let data = cursor_data(cx, text(args, 0)?, None)?;
            single_schema(cx, None, &data.columns, opts)?
        }
        name @ ("schema_to_xml" | "schema_to_xmlschema" | "schema_to_xml_and_xmlschema") => {
            let opts = options(args, 1)?;
            let namespace = text(args, 0)?;
            existing_namespace(cx, namespace)?;
            match name {
                "schema_to_xmlschema" => namespace_schema(cx, namespace, opts)?,
                "schema_to_xml" => namespace_xml(cx, namespace, None, opts, true)?,
                _ => {
                    let schema = namespace_schema(cx, namespace, opts)?;
                    namespace_xml(cx, namespace, Some(&schema), opts, true)?
                }
            }
        }
        "database_to_xmlschema" => database_schema(cx, options(args, 0)?)?,
        "database_to_xml" => database_xml(cx, None, options(args, 0)?)?,
        "database_to_xml_and_xmlschema" => {
            let opts = options(args, 0)?;
            let schema = database_schema(cx, opts)?;
            database_xml(cx, Some(&schema), opts)?
        }
        other => return Err(PgError::internal(format!("{other} is not an XML mapping function"))),
    };
    Ok(Datum::Text(out))
}
