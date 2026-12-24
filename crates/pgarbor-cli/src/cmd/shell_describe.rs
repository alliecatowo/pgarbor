//! Catalog listings of the shell: `\du` and `\dg` (roles), `\dx` (extensions), `\dT` (types), `\dD`
//! (domains), `\dm` (materialized views), `\dE` (foreign tables) and `\df` (functions), plus the
//! definitions printed by `\sf` and `\sv` (lease CLI-09). The layouts follow psql 18
//! (`src/bin/psql/describe.c` and `command.c`); every query reads PGArbor's own catalogs.
use std::io::Write;

use pgarbor::{Session, StatementResult};

use pgarbor_common::PgError;

use crate::cmd::shell_meta::{pattern_to_regex, sql_literal, ShellSettings};
use crate::cmd::shell_describe_verbose;
use crate::ctx::{CliError, Ctx};
use crate::render;
use crate::table::Table;

/// One of the `\d` listings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listing {
    EventTriggers,
    Privileges,
    DefaultPrivileges,
    Roles,
    Extensions,
    Types,
    Domains,
    MaterializedViews,
    ForeignTables,
    Functions,
    Tables,
    Indexes,
    Views,
    Sequences,
    /// `\d` without a name.
    Relations,
    Schemas,
    Databases,
}

/// The object a definition command prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Definition {
    Function,
    View,
}

/// Builds the SQL of a listing. `plus` is the `+` modifier (roles also show system roles).
pub fn listing_sql(listing: Listing, plus: bool, pattern: &str) -> String {
    listing_sql_with(listing, plus, false, pattern)
}

/// `listing_sql` with the `S` modifier: `system` also lists the system catalogs (relation listings only).
pub fn listing_sql_with(listing: Listing, plus: bool, system: bool, pattern: &str) -> String {
    match listing {
        Listing::Tables => relations_sql("'r', 'p'", false, pattern, plus, system),
        Listing::Indexes => relations_sql("'i', 'I'", true, pattern, plus, system),
        Listing::Views => relations_sql("'v'", false, pattern, plus, system),
        Listing::Sequences => relations_sql("'S'", false, pattern, plus, system),
        Listing::Relations => relations_sql("'r', 'p', 'v', 'm', 'S', 'f'", false, pattern, plus, system),
        Listing::Schemas => {
            let filter = if pattern.is_empty() {
                "nspname !~ '^pg_' AND nspname <> 'information_schema'".to_string()
            } else {
                format!("nspname ~ {}", sql_literal(&pattern_to_regex(pattern)))
            };
            // `+` adds the access privileges (one line per grant, as psql's printACLColumn) and the comment.
            let extra = if plus {
                ", CASE WHEN pg_catalog.array_length(nspacl, 1) = 0 THEN '(none)' ELSE pg_catalog.array_to_string(nspacl, E'\\n') END AS \"Access privileges\", pg_catalog.obj_description(oid, 'pg_namespace') AS \"Description\""
            } else {
                ""
            };
            format!("SELECT nspname AS \"Name\", pg_catalog.pg_get_userbyid(nspowner) AS \"Owner\"{extra} FROM pg_catalog.pg_namespace WHERE {filter} ORDER BY 1")
        }
        Listing::Databases => {
            let filter = if pattern.is_empty() { String::new() } else { format!("WHERE d.datname ~ {}", sql_literal(&pattern_to_regex(pattern))) };
            format!("SELECT d.datname AS \"Name\", pg_catalog.pg_get_userbyid(d.datdba) AS \"Owner\", \
                 pg_catalog.pg_encoding_to_char(d.encoding) AS \"Encoding\", \
                 CASE d.datlocprovider WHEN 'b' THEN 'builtin' WHEN 'c' THEN 'libc' WHEN 'i' THEN 'icu' END AS \"Locale Provider\", \
                 d.datcollate AS \"Collate\", d.datctype AS \"Ctype\", d.datlocale AS \"Locale\", d.daticurules AS \"ICU Rules\", \
                 CASE WHEN pg_catalog.array_length(d.datacl, 1) = 0 THEN '(none)' ELSE pg_catalog.array_to_string(d.datacl, E'\\n') END AS \"Access privileges\" \
                 FROM pg_catalog.pg_database d {filter} ORDER BY 1")
        }
        Listing::Roles => {
            let description = if plus { ", pg_catalog.shobj_description(r.oid, 'pg_authid') AS \"Description\"" } else { "" };
            let filter = if !pattern.is_empty() {
                format!("WHERE r.rolname ~ {}", sql_literal(&pattern_to_regex(pattern)))
            } else if plus {
                String::new()
            } else {
                "WHERE r.rolname !~ '^pg_'".to_owned()
            };
            format!(
                "SELECT r.rolname AS \"Role name\", NULLIF(concat_ws(E'\\n', NULLIF(concat_ws(', ', \
                 CASE WHEN r.rolsuper THEN 'Superuser' END, \
                 CASE WHEN NOT r.rolinherit THEN 'No inheritance' END, \
                 CASE WHEN r.rolcreaterole THEN 'Create role' END, \
                 CASE WHEN r.rolcreatedb THEN 'Create DB' END, \
                 CASE WHEN NOT r.rolcanlogin THEN 'Cannot login' END, \
                 CASE WHEN r.rolreplication THEN 'Replication' END, \
                 CASE WHEN r.rolbypassrls THEN 'Bypass RLS' END), ''), \
                 CASE WHEN r.rolconnlimit = 0 THEN 'No connections' \
                      WHEN r.rolconnlimit = 1 THEN '1 connection' \
                      WHEN r.rolconnlimit > 1 THEN r.rolconnlimit::text || ' connections' END, \
                 CASE WHEN r.rolvaliduntil IS NOT NULL THEN 'Password valid until ' || r.rolvaliduntil::text END), '') AS \"Attributes\"{description} \
                 FROM pg_catalog.pg_roles r {filter} ORDER BY 1"
            )
        }
        Listing::Extensions => {
            let filter = if pattern.is_empty() { String::new() } else { format!("WHERE e.extname ~ {}", sql_literal(&pattern_to_regex(pattern))) };
            format!(
                "SELECT e.extname AS \"Name\", e.extversion AS \"Version\", x.default_version AS \"Default version\", \
                 n.nspname AS \"Schema\", pg_catalog.obj_description(e.oid, 'pg_extension') AS \"Description\" \
                 FROM pg_catalog.pg_extension e \
                 LEFT JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace \
                 LEFT JOIN pg_catalog.pg_available_extensions x ON x.name = e.extname {filter} ORDER BY 1"
            )
        }
        Listing::Types => {
            let filter = name_clause(pattern, "n.nspname", "t.typname", "pg_catalog.pg_type_is_visible(t.oid)");
            format!(
                "SELECT n.nspname AS \"Schema\", pg_catalog.format_type(t.oid, NULL) AS \"Name\", \
                 pg_catalog.obj_description(t.oid, 'pg_type') AS \"Description\" \
                 FROM pg_catalog.pg_type t LEFT JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
                 WHERE (t.typrelid = 0 OR (SELECT c.relkind = 'c' FROM pg_catalog.pg_class c WHERE c.oid = t.typrelid)) \
                 AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_type el WHERE el.oid = t.typelem AND el.typarray = t.oid) \
                 {filter} ORDER BY 1, 2"
            )
        }
        Listing::Domains => {
            let filter = name_clause(pattern, "n.nspname", "t.typname", "pg_catalog.pg_type_is_visible(t.oid)");
            format!(
                "SELECT n.nspname AS \"Schema\", t.typname AS \"Name\", pg_catalog.format_type(t.typbasetype, t.typtypmod) AS \"Type\", \
                 CASE WHEN t.typcollation <> bt.typcollation THEN co.collname END AS \"Collation\", \
                 CASE WHEN t.typnotnull THEN 'not null' END AS \"Nullable\", t.typdefault AS \"Default\", \
                 pg_catalog.array_to_string(ARRAY(SELECT pg_catalog.pg_get_constraintdef(r.oid, true) \
                 FROM pg_catalog.pg_constraint r WHERE t.oid = r.contypid AND r.contype = 'c' ORDER BY 1), ' ') AS \"Check\" \
                 FROM pg_catalog.pg_type t \
                 LEFT JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
                 LEFT JOIN pg_catalog.pg_type bt ON bt.oid = t.typbasetype \
                 LEFT JOIN pg_catalog.pg_collation co ON co.oid = t.typcollation \
                 WHERE t.typtype = 'd' {filter} ORDER BY 1, 2"
            )
        }
        Listing::MaterializedViews => relations_sql("'m'", false, pattern, plus, system),
        Listing::Privileges => privileges_sql(pattern, system),
        Listing::EventTriggers => event_triggers_sql(pattern, plus),
        Listing::DefaultPrivileges => default_privileges_sql(pattern),
        Listing::ForeignTables => {
            let kind = 'f';
            let type_name = "foreign table";
            let filter = name_clause(pattern, "n.nspname", "c.relname", "pg_catalog.pg_table_is_visible(c.oid)");
            format!(
                "SELECT n.nspname AS \"Schema\", c.relname AS \"Name\", '{type_name}'::text AS \"Type\", \
                 pg_catalog.pg_get_userbyid(c.relowner) AS \"Owner\" \
                 FROM pg_catalog.pg_class c LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind = '{kind}' {filter} ORDER BY 1, 2"
            )
        }
        Listing::Functions => {
            let filter = name_clause(pattern, "n.nspname", "p.proname", "pg_catalog.pg_function_is_visible(p.oid)");
            format!(
                "SELECT n.nspname AS \"Schema\", p.proname AS \"Name\", pg_catalog.pg_get_function_result(p.oid) AS \"Result data type\", \
                 pg_catalog.pg_get_function_arguments(p.oid) AS \"Argument data types\", \
                 CASE p.prokind WHEN 'a' THEN 'agg' WHEN 'w' THEN 'window' WHEN 'p' THEN 'proc' ELSE 'func' END AS \"Type\" \
                 FROM pg_catalog.pg_proc p LEFT JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
                 WHERE true {filter} ORDER BY 1, 2, 4"
            )
        }
    }
}

/// The title psql prints above a listing.
pub fn listing_title(listing: Listing) -> &'static str {
    match listing {
        Listing::Roles => "List of roles",
        Listing::Extensions => "List of installed extensions",
        Listing::Types => "List of data types",
        Listing::Domains => "List of domains",
        Listing::MaterializedViews => "List of materialized views",
        Listing::ForeignTables => "List of foreign tables",
        Listing::Functions => "List of functions",
        Listing::Tables => "List of tables",
        Listing::Indexes => "List of indexes",
        Listing::Views => "List of views",
        Listing::Sequences => "List of sequences",
        Listing::Relations => "List of relations",
        Listing::Schemas => "List of schemas",
        Listing::Databases => "List of databases",
        Listing::Privileges => "Access privileges",
        Listing::EventTriggers => "List of event triggers",
        Listing::DefaultPrivileges => "Default access privileges",
    }
}

/// Runs a listing and prints it as psql does: a title centred over the table, then the table.
/// Roles have no row count; the other listings end with `(N rows)`. An empty materialized view or
/// foreign table list prints psql's "Did not find" message instead of a table.
pub fn run_listing(ctx: &mut Ctx, session: &mut Session, settings: &ShellSettings, listing: Listing, plus: bool, system: bool, pattern: &str) -> Result<(), CliError> {
    let sql = listing_sql_with(listing, plus, system, pattern);
    let output = session.simple_query_raw(&sql);
    if let Some(error) = output.error {
        return render::print_error(ctx, &sql, &error);
    }
    for statement in &output.statements {
        if let StatementResult::Rows { columns, rows, .. } = &statement.result {
            // psql's relation listings say so instead of printing an empty table.
            let relations = matches!(listing, Listing::MaterializedViews | Listing::ForeignTables | Listing::Tables
                | Listing::Indexes | Listing::Views | Listing::Sequences | Listing::Relations);
            if rows.is_empty() && relations {
                let what = listing_title(listing).trim_start_matches("List of ");
                let message = if pattern.is_empty() {
                    format!("Did not find any {what}.")
                } else {
                    format!("Did not find any {what} named \"{pattern}\".")
                };
                crate::cmd::shell_meta::write_diagnostic(ctx, &message);
                continue;
            }
            let table = render::rows_to_table(session, columns, rows)?;
            print_listing(ctx, settings, listing, &table)?;
        }
    }
    Ok(())
}

/// One listing under the `\pset` options of the shell, with psql's title: centred over an aligned
/// table, on its own line when unaligned, and left out in CSV and rows-only output.
fn print_listing(ctx: &mut Ctx, settings: &ShellSettings, listing: Listing, table: &Table) -> Result<(), CliError> {
    let mut style = settings.display.style.clone();
    style.footer &= listing != Listing::Roles;
    if style.format == crate::table::Format::Csv {
        ctx.out_line(crate::table::render_psql_csv(table, &style).trim_end_matches('\n'));
        return Ok(());
    }
    let width = crate::display::width_for(&settings.display);
    let text = crate::table::render(table, &style, width)?;
    if style.tuples_only {
        ctx.out_line(&text);
    } else if style.format == crate::table::Format::Unaligned {
        ctx.out_line(listing_title(listing));
        ctx.out_line(&text);
    } else {
        print_titled(ctx, listing_title(listing), &text);
    }
    Ok(())
}

/// Prints a title centred over the first line of an aligned table, then the table, as psql does.
pub fn print_titled(ctx: &mut Ctx, title: &str, table_text: &str) {
    let width = table_text.lines().next().map_or(0, |line| line.chars().count());
    let indent = width.saturating_sub(title.chars().count()) / 2;
    ctx.out_line(&format!("{}{title}", " ".repeat(indent)));
    for line in table_text.lines() {
        ctx.out_line(line);
    }
}

/// Runs a query for the describe commands. A failing query is printed and gives `None`.
fn fetch(ctx: &mut Ctx, session: &mut Session, sql: &str) -> Result<Option<Table>, CliError> {
    let output = session.simple_query_raw(sql);
    if let Some(error) = &output.error {
        render::print_error(ctx, sql, error)?;
        return Ok(None);
    }
    for statement in &output.statements {
        if let StatementResult::Rows { columns, rows, .. } = &statement.result {
            return render::rows_to_table(session, columns, rows).map(Some);
        }
    }
    Ok(Some(Table { headers: Vec::new(), rows: Vec::new(), right_align: Vec::new() }))
}

pub(crate) fn cell(row: &[Option<String>], index: usize) -> String {
    row.get(index).and_then(|value| value.clone()).unwrap_or_default()
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `\d NAME` (psql's `describeOneTableDetails`): a title, the columns and the footer sections of a
/// table, view, index or sequence. Verbose `\d+` is not supported yet and says so.
pub fn describe_relation(ctx: &mut Ctx, session: &mut Session, name: &str, plus: bool) -> Result<(), CliError> {
    let lookup = format!(
        "SELECT c.oid::text, n.nspname, c.relname, c.relkind::text, c.relpersistence::text, c.relispartition::text, \
         c.relrowsecurity::text, c.relforcerowsecurity::text, c.relreplident::text FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = pg_catalog.to_regclass({})::oid",
        sql_literal(name)
    );
    let Some(found) = fetch(ctx, session, &lookup)? else { return Ok(()) };
    let Some(row) = found.rows.first() else {
        crate::cmd::shell_meta::write_diagnostic(ctx, &format!("Did not find any relation named \"{name}\"."));
        return Ok(());
    };
    let relation = Relation {
        oid: cell(row, 0),
        schema: cell(row, 1),
        kind: cell(row, 3),
        partition: cell(row, 5) == "true",
        row_security: cell(row, 6) == "true",
        forced: cell(row, 7) == "true",
        replident: cell(row, 8),
    };
    if plus {
        // Verbose output of these is not written yet (partition bounds, child lists, index columns).
        let children = partition_count(ctx, session, &relation.oid)?;
        if !shell_describe_verbose::supported_kind(&relation.kind) || relation.partition || children > 0 {
            return Err(shell_describe_verbose::unimplemented("\\d+ of this relation kind"));
        }
    }
    let unlogged = cell(row, 4) == "u";
    let word = match relation.kind.as_str() {
        "r" if unlogged => "Unlogged table",
        "r" => "Table",
        "p" => "Partitioned table",
        "v" => "View",
        "m" => "Materialized view",
        "f" => "Foreign table",
        "c" => "Composite type",
        "i" if unlogged => "Unlogged index",
        "i" => "Index",
        "I" => "Partitioned index",
        "S" if unlogged => "Unlogged sequence",
        "S" => "Sequence",
        _ => return Err(CliError::from(PgError::unimplemented("CLI-09", "\\d for this relation kind"))),
    };
    let title = format!("{word} {}", quoted(&format!("{}.{}", cell(row, 1), cell(row, 2))));
    let oid = relation.oid.as_str();
    let extra = if plus { shell_describe_verbose::verbose_columns(&relation.kind) } else { String::new() };
    let columns = match relation.kind.as_str() {
        "S" => format!(
            "SELECT pg_catalog.format_type(seqtypid, NULL) AS \"Type\", seqstart AS \"Start\", seqmin AS \"Minimum\", \
             seqmax AS \"Maximum\", seqincrement AS \"Increment\", CASE WHEN seqcycle THEN 'yes' ELSE 'no' END AS \"Cycles?\", \
             seqcache AS \"Cache\" FROM pg_catalog.pg_sequence WHERE seqrelid = {oid}::oid"
        ),
        "i" | "I" => format!(
            "SELECT a.attname AS \"Column\", pg_catalog.format_type(a.atttypid, a.atttypmod) AS \"Type\", \
             CASE WHEN a.attnum <= i.indnkeyatts THEN 'yes' ELSE 'no' END AS \"Key?\", \
             pg_catalog.pg_get_indexdef(a.attrelid, a.attnum, true) AS \"Definition\"{extra} \
             FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_index i ON i.indexrelid = a.attrelid \
             WHERE a.attrelid = {oid}::oid AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
        ),
        _ => format!(
            "SELECT a.attname AS \"Column\", pg_catalog.format_type(a.atttypid, a.atttypmod) AS \"Type\", \
             CASE WHEN a.attcollation <> t.typcollation THEN co.collname END AS \"Collation\", \
             CASE WHEN a.attnotnull THEN 'not null' END AS \"Nullable\", \
             CASE WHEN a.attidentity = 'a' THEN 'generated always as identity' \
                  WHEN a.attidentity = 'd' THEN 'generated by default as identity' \
                  WHEN a.attgenerated = 's' THEN 'generated always as (' || pg_catalog.pg_get_expr(d.adbin, d.adrelid, true) || ') stored' \
                  WHEN a.attgenerated = 'v' THEN 'generated always as (' || pg_catalog.pg_get_expr(d.adbin, d.adrelid, true) || ')' \
                  ELSE pg_catalog.pg_get_expr(d.adbin, d.adrelid, true) END AS \"Default\"{extra} \
             FROM pg_catalog.pg_attribute a \
             JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
             LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             LEFT JOIN pg_catalog.pg_collation co ON co.oid = a.attcollation \
             WHERE a.attrelid = {oid}::oid AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
        ),
    };
    let Some(table) = fetch(ctx, session, &columns)? else { return Ok(()) };
    let text = crate::table::render_aligned(&table, false)?;
    print_titled(ctx, &title, &text);
    match relation.kind.as_str() {
        "i" | "I" => describe_index(ctx, session, &relation, plus)?,
        "S" => describe_sequence(ctx, session, oid)?,
        // psql shows a view's definition only with `+`.
        "c" => describe_triggers(ctx, session, oid)?,
        "v" => {
            if plus {
                shell_describe_verbose::footers_before_triggers(ctx, session, &relation)?;
            }
            describe_triggers(ctx, session, oid)?
        }
        _ => describe_sections(ctx, session, &relation, plus)?,
    }
    ctx.out_line("");
    Ok(())
}

/// What the footers of `\d` depend on.
pub(crate) struct Relation {
    pub(crate) oid: String,
    pub(crate) schema: String,
    pub(crate) replident: String,
    pub(crate) kind: String,
    partition: bool,
    row_security: bool,
    forced: bool,
}

/// Runs a footer query and gives its rows; a failed query has printed its error and gives none.
pub(crate) fn rows(ctx: &mut Ctx, session: &mut Session, sql: &str) -> Result<Vec<Vec<Option<String>>>, CliError> {
    Ok(fetch(ctx, session, sql)?.map(|table| table.rows).unwrap_or_default())
}

/// The partition count of a partitioned table or index.
fn partition_count(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<usize, CliError> {
    let sql = format!("SELECT inhrelid::text FROM pg_catalog.pg_inherits WHERE inhparent = {oid}::oid");
    Ok(rows(ctx, session, &sql)?.len())
}

fn describe_index(ctx: &mut Ctx, session: &mut Session, relation: &Relation, plus: bool) -> Result<(), CliError> {
    let oid = &relation.oid;
    if relation.partition {
        let sql = format!("SELECT inhparent::pg_catalog.regclass::text FROM pg_catalog.pg_inherits WHERE inhrelid = {oid}::oid");
        for row in rows(ctx, session, &sql)? {
            ctx.out_line(&format!("Partition of: {} ", cell(&row, 0)));
        }
    }
    let sql = format!(
        "SELECT i.indisprimary::text, i.indisunique::text, am.amname, n.nspname || '.' || t.relname, \
         pg_catalog.pg_get_expr(i.indpred, i.indrelid, true), i.indisclustered::text, i.indisvalid::text, \
         COALESCE(con.condeferrable, false)::text, COALESCE(con.condeferred, false)::text, i.indnullsnotdistinct::text \
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
         JOIN pg_catalog.pg_am am ON am.oid = c.relam JOIN pg_catalog.pg_class t ON t.oid = i.indrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
         LEFT JOIN pg_catalog.pg_constraint con ON con.conrelid = i.indrelid AND con.conindid = i.indexrelid AND con.contype IN ('p', 'u', 'x') \
         WHERE i.indexrelid = {oid}::oid"
    );
    for row in rows(ctx, session, &sql)? {
        let on = |index: usize| cell(&row, index) == "true";
        let mut line = String::new();
        if on(0) {
            line.push_str("primary key, ");
        } else if on(1) {
            line.push_str(if on(9) { "unique nulls not distinct, " } else { "unique, " });
        }
        line.push_str(&format!("{}, for table \"{}\"", cell(&row, 2), cell(&row, 3)));
        if !cell(&row, 4).is_empty() { line.push_str(&format!(", predicate ({})", cell(&row, 4))); }
        if on(5) { line.push_str(", clustered"); }
        if !on(6) { line.push_str(", invalid"); }
        if on(7) { line.push_str(", deferrable"); }
        if on(8) { line.push_str(", initially deferred"); }
        ctx.out_line(&line);
    }
    if relation.kind == "I" {
        let count = partition_count(ctx, session, oid)?;
        ctx.out_line(&match count {
            0 => "Number of partitions: 0".to_string(),
            _ => format!("Number of partitions: {count} (Use \\d+ to list them.)"),
        });
    }
    if plus {
        shell_describe_verbose::options_footer(ctx, session, oid)?;
    }
    Ok(())
}

fn describe_sequence(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<(), CliError> {
    let sql = format!(
        "SELECT pg_catalog.quote_ident(n.nspname) || '.' || pg_catalog.quote_ident(c.relname) || '.' || pg_catalog.quote_ident(a.attname), d.deptype::text \
         FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_class c ON c.oid = d.refobjid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = d.refobjsubid \
         WHERE d.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND d.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass \
         AND d.objid = {oid}::oid AND d.deptype IN ('a', 'i')"
    );
    for row in rows(ctx, session, &sql)? {
        let label = if cell(&row, 1) == "i" { "Sequence for identity column" } else { "Owned by" };
        ctx.out_line(&format!("{label}: {}", cell(&row, 0)));
    }
    Ok(())
}

/// The footer sections of a table description in psql's order, each printed only when it has entries.
fn describe_sections(ctx: &mut Ctx, session: &mut Session, relation: &Relation, plus: bool) -> Result<(), CliError> {
    let oid = relation.oid.as_str();
    if relation.partition {
        let sql = format!(
            "SELECT i.inhparent::pg_catalog.regclass::text, pg_catalog.pg_get_expr(c.relpartbound, c.oid) \
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_inherits i ON c.oid = i.inhrelid WHERE c.oid = {oid}::oid"
        );
        for row in rows(ctx, session, &sql)? {
            ctx.out_line(&format!("Partition of: {} {}", cell(&row, 0), cell(&row, 1)));
        }
    }
    if relation.kind == "p" {
        for row in rows(ctx, session, &format!("SELECT pg_catalog.pg_get_partkeydef({oid}::oid)"))? {
            ctx.out_line(&format!("Partition key: {}", cell(&row, 0)));
        }
    }
    let indexes = format!(
        "SELECT c2.relname, CASE WHEN i.indisprimary THEN 'p' WHEN i.indisunique THEN 'u' ELSE '' END, \
         COALESCE(con.contype::text, ''), COALESCE(pg_catalog.pg_get_constraintdef(con.oid, true), ''), \
         pg_catalog.pg_get_indexdef(i.indexrelid, 0, true), COALESCE(con.condeferrable, false)::text, \
         COALESCE(con.condeferred, false)::text, i.indisclustered::text, i.indisvalid::text \
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c2 ON c2.oid = i.indexrelid \
         LEFT JOIN pg_catalog.pg_constraint con ON con.conrelid = i.indrelid AND con.conindid = i.indexrelid AND con.contype IN ('p', 'u', 'x') \
         WHERE i.indrelid = {oid}::oid ORDER BY i.indisprimary DESC, c2.relname"
    );
    let found = rows(ctx, session, &indexes)?;
    if !found.is_empty() {
        ctx.out_line("Indexes:");
    }
    for row in &found {
        let (flag, contype, definition) = (cell(row, 1), cell(row, 2), cell(row, 4));
        let mut line = format!("    {}", quoted(&cell(row, 0)));
        if contype == "x" {
            line.push_str(&format!(" {}", cell(row, 3)));
        } else {
            line.push_str(match (flag.as_str(), contype.as_str()) {
                ("p", _) => " PRIMARY KEY,",
                ("u", "u") => " UNIQUE CONSTRAINT,",
                ("u", _) => " UNIQUE,",
                _ => "",
            });
            let using = definition.find(" USING ").map_or(definition.as_str(), |at| &definition[at + " USING ".len()..]);
            line.push_str(&format!(" {using}"));
            if cell(row, 5) == "true" { line.push_str(" DEFERRABLE"); }
            if cell(row, 6) == "true" { line.push_str(" INITIALLY DEFERRED"); }
        }
        if cell(row, 7) == "true" { line.push_str(" CLUSTER"); }
        if cell(row, 8) != "true" { line.push_str(" INVALID"); }
        ctx.out_line(&line);
    }
    let checks = format!(
        "SELECT conname, pg_catalog.pg_get_constraintdef(oid, true) FROM pg_catalog.pg_constraint \
         WHERE conrelid = {oid}::oid AND contype = 'c' ORDER BY conname"
    );
    let found = rows(ctx, session, &checks)?;
    if !found.is_empty() {
        ctx.out_line("Check constraints:");
    }
    for row in &found {
        ctx.out_line(&format!("    {} {}", quoted(&cell(row, 0)), cell(row, 1)));
    }
    let foreign = format!(
        "SELECT conname, pg_catalog.pg_get_constraintdef(oid, true), conrelid::pg_catalog.regclass::text, \
         (conparentid <> 0)::text FROM pg_catalog.pg_constraint c WHERE conrelid = {oid}::oid AND contype = 'f' \
         AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint p WHERE p.oid = c.conparentid AND p.conrelid = c.conrelid) \
         ORDER BY conname"
    );
    let found = rows(ctx, session, &foreign)?;
    if !found.is_empty() {
        ctx.out_line("Foreign-key constraints:");
    }
    for row in &found {
        ctx.out_line(&format!("    {} {}", quoted(&cell(row, 0)), cell(row, 1)));
    }
    let referenced = format!(
        "SELECT conrelid::pg_catalog.regclass::text, conname, pg_catalog.pg_get_constraintdef(oid, true) \
         FROM pg_catalog.pg_constraint WHERE confrelid = {oid}::oid AND contype = 'f' AND conparentid = 0 ORDER BY conname"
    );
    let found = rows(ctx, session, &referenced)?;
    if !found.is_empty() {
        ctx.out_line("Referenced by:");
    }
    for row in &found {
        ctx.out_line(&format!("    TABLE {} CONSTRAINT {} {}", quoted(&cell(row, 0)), quoted(&cell(row, 1)), cell(row, 2)));
    }
    describe_policies(ctx, session, relation)?;
    describe_statistics(ctx, session, oid)?;
    if plus {
        shell_describe_verbose::footers_before_triggers(ctx, session, relation)?;
    }
    describe_triggers(ctx, session, oid)?;
    if relation.kind == "p" {
        let count = partition_count(ctx, session, oid)?;
        ctx.out_line(&match count {
            0 => "Number of partitions: 0".to_string(),
            _ => format!("Number of partitions: {count} (Use \\d+ to list them.)"),
        });
    } else {
        let parents = format!(
            "SELECT inhparent::pg_catalog.regclass::text FROM pg_catalog.pg_inherits i \
             JOIN pg_catalog.pg_class c ON c.oid = i.inhrelid WHERE i.inhrelid = {oid}::oid AND NOT c.relispartition ORDER BY inhseqno"
        );
        let found = rows(ctx, session, &parents)?;
        for (i, row) in found.iter().enumerate() {
            let label = if i == 0 { "Inherits: " } else { "          " };
            let comma = if i + 1 < found.len() { "," } else { "" };
            ctx.out_line(&format!("{label}{}{comma}", cell(row, 0)));
        }
        let count = partition_count(ctx, session, oid)?;
        if count > 0 {
            ctx.out_line(&format!("Number of child tables: {count} (Use \\d+ to list them.)"));
        }
    }
    if plus {
        shell_describe_verbose::footers_after_partitions(ctx, session, relation)?;
    }
    Ok(())
}

fn describe_policies(ctx: &mut Ctx, session: &mut Session, relation: &Relation) -> Result<(), CliError> {
    let sql = format!(
        "SELECT pol.polname, pol.polpermissive::text, CASE WHEN pol.polroles = '{{0}}' THEN NULL ELSE \
         pg_catalog.array_to_string(array(SELECT rolname FROM pg_catalog.pg_roles WHERE oid = ANY (pol.polroles) ORDER BY 1), ',') END, \
         pg_catalog.pg_get_expr(pol.polqual, pol.polrelid), pg_catalog.pg_get_expr(pol.polwithcheck, pol.polrelid), \
         CASE pol.polcmd WHEN 'r' THEN 'SELECT' WHEN 'a' THEN 'INSERT' WHEN 'w' THEN 'UPDATE' WHEN 'd' THEN 'DELETE' END \
         FROM pg_catalog.pg_policy pol WHERE pol.polrelid = {}::oid ORDER BY 1",
        relation.oid
    );
    let found = rows(ctx, session, &sql)?;
    let header = match (relation.row_security, relation.forced, found.is_empty()) {
        (true, false, false) => "Policies:",
        (true, true, false) => "Policies (forced row security enabled):",
        (true, false, true) => "Policies (row security enabled): (none)",
        (true, true, true) => "Policies (forced row security enabled): (none)",
        (false, _, false) => "Policies (row security disabled):",
        (false, _, true) => return Ok(()),
    };
    ctx.out_line(header);
    for row in &found {
        let mut line = format!("    POLICY {}", quoted(&cell(row, 0)));
        if cell(row, 1) != "true" { line.push_str(" AS RESTRICTIVE"); }
        if !cell(row, 5).is_empty() { line.push_str(&format!(" FOR {}", cell(row, 5))); }
        ctx.out_line(&line);
        if !cell(row, 2).is_empty() { ctx.out_line(&format!("      TO {}", cell(row, 2))); }
        if !cell(row, 3).is_empty() { ctx.out_line(&format!("      USING ({})", cell(row, 3))); }
        if !cell(row, 4).is_empty() { ctx.out_line(&format!("      WITH CHECK ({})", cell(row, 4))); }
    }
    Ok(())
}

fn describe_statistics(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<(), CliError> {
    let sql = format!(
        "SELECT stxnamespace::pg_catalog.regnamespace::text, stxname, pg_catalog.pg_get_statisticsobjdef_columns(oid), \
         ('d' = ANY (stxkind))::text, ('f' = ANY (stxkind))::text, ('m' = ANY (stxkind))::text, stxrelid::pg_catalog.regclass::text \
         FROM pg_catalog.pg_statistic_ext WHERE stxrelid = {oid}::oid ORDER BY 1, 2"
    );
    let found = rows(ctx, session, &sql)?;
    if !found.is_empty() {
        ctx.out_line("Statistics objects:");
    }
    for row in &found {
        let kinds: Vec<&str> = [(3, "ndistinct"), (4, "dependencies"), (5, "mcv")]
            .iter()
            .filter(|(index, _)| cell(row, *index) == "true")
            .map(|(_, name)| *name)
            .collect();
        let kinds = if kinds.len() == 3 || kinds.is_empty() { String::new() } else { format!(" ({})", kinds.join(", ")) };
        ctx.out_line(&format!("    \"{}.{}\"{kinds} ON {} FROM {}", cell(row, 0), cell(row, 1), cell(row, 2), cell(row, 6)));
    }
    Ok(())
}

fn describe_triggers(ctx: &mut Ctx, session: &mut Session, oid: &str) -> Result<(), CliError> {
    let sql = format!(
        "SELECT pg_catalog.pg_get_triggerdef(t.oid, true), t.tgenabled::text FROM pg_catalog.pg_trigger t \
         WHERE t.tgrelid = {oid}::oid AND NOT t.tgisinternal ORDER BY t.tgname"
    );
    let found = rows(ctx, session, &sql)?;
    for (state, header) in [("O", "Triggers:"), ("D", "Disabled user triggers:"), ("A", "Triggers firing always:"), ("R", "Triggers firing on replica only:")] {
        let listed: Vec<String> = found.iter().filter(|row| cell(row, 1) == state).map(|row| cell(row, 0)).collect();
        if !listed.is_empty() {
            ctx.out_line(header);
        }
        for definition in listed {
            let body = definition.split_once(" TRIGGER ").map_or(definition.as_str(), |(_, body)| body);
            ctx.out_line(&format!("    {body}"));
        }
    }
    Ok(())
}

/// Prints the definition of a function (`\sf`) or the `CREATE OR REPLACE VIEW` text of a view
/// (`\sv`). `target` is the name, or `name(argument types)` for an overloaded function.
/// The query for a function's `CREATE OR REPLACE` text (`\sf` and `\ef`).
pub fn function_definition_sql(name: &str) -> String {
    let cast = if name.contains('(') { "regprocedure" } else { "regproc" };
    format!("SELECT pg_catalog.pg_get_functiondef(({}::{cast})::oid) AS \"definition\"", sql_literal(name))
}

pub fn show_definition(ctx: &mut Ctx, session: &mut Session, definition: Definition, target: &str) -> Result<(), CliError> {
    let literal = sql_literal(target);
    let sql = match definition {
        Definition::Function => {
            function_definition_sql(target)
        }
        Definition::View => format!(
            "SELECT n.nspname AS \"schema\", c.relname AS \"name\", c.relkind::text AS \"kind\", pg_catalog.pg_get_viewdef(c.oid) AS \"definition\" \
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = ({literal}::regclass)::oid"
        ),
    };
    let output = session.simple_query_raw(&sql);
    if let Some(error) = output.error {
        return render::print_error(ctx, &sql, &error);
    }
    for statement in &output.statements {
        let StatementResult::Rows { columns, rows, .. } = &statement.result else { continue };
        let table = render::rows_to_table(session, columns, rows)?;
        let Some(row) = table.rows.first() else { continue };
        let cell = |index: usize| row.get(index).and_then(|value| value.clone()).unwrap_or_default();
        let text = match definition {
            Definition::Function => cell(0),
            Definition::View => {
                if cell(2) != "v" {
                    return Err(CliError::failure(format!("\"{}.{}\" is not a view", cell(0), cell(1))));
                }
                let body = cell(3);
                let body = body.strip_suffix(';').unwrap_or(&body);
                format!("CREATE OR REPLACE VIEW {}.{} AS\n{body}", quote_identifier(&cell(0)), quote_identifier(&cell(1)))
            }
        };
        let mut text = text;
        if !text.ends_with('\n') {
            text.push('\n');
        }
        ctx.out.write_all(text.as_bytes()).and_then(|()| ctx.out.flush()).map_err(|e| CliError::io("could not write output", &e))?;
    }
    Ok(())
}

/// `\dt`, `\di`, `\dv`, `\ds` and `\d` (psql `listTables`). Without a pattern the system schemas are
/// left out.
fn relations_sql(kinds: &str, indexes: bool, pattern: &str, plus: bool, system: bool) -> String {
    let (table, mut join) = if indexes {
        (", t.relname AS \"Table\"", "LEFT JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid LEFT JOIN pg_catalog.pg_class t ON t.oid = i.indrelid ".to_string())
    } else {
        ("", String::new())
    };
    // The `+` columns of psql's listTables: Persistence, then Access method where tables, indexes or
    // materialized views are listed, then Size and Description.
    let mut extra = String::new();
    if plus {
        extra.push_str(", CASE c.relpersistence WHEN 'p' THEN 'permanent' WHEN 't' THEN 'temporary' WHEN 'u' THEN 'unlogged' END AS \"Persistence\"");
        if kinds.contains("'r'") || kinds.contains("'m'") || indexes {
            join.push_str("LEFT JOIN pg_catalog.pg_am am ON am.oid = c.relam ");
            extra.push_str(", am.amname AS \"Access method\"");
        }
        extra.push_str(", pg_catalog.pg_size_pretty(pg_catalog.pg_table_size(c.oid)) AS \"Size\", pg_catalog.obj_description(c.oid, 'pg_class') AS \"Description\"");
    }
    format!(
        "SELECT n.nspname AS \"Schema\", c.relname AS \"Name\", CASE c.relkind WHEN 'r' THEN 'table' WHEN 'v' THEN 'view' \
         WHEN 'm' THEN 'materialized view' WHEN 'i' THEN 'index' WHEN 'S' THEN 'sequence' WHEN 't' THEN 'TOAST table' \
         WHEN 'f' THEN 'foreign table' WHEN 'p' THEN 'partitioned table' WHEN 'I' THEN 'partitioned index' END AS \"Type\", \
         pg_catalog.pg_get_userbyid(c.relowner) AS \"Owner\"{table}{extra} FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace {join}WHERE c.relkind IN ({kinds}) {} ORDER BY 1, 2",
        // `\dtS` without a pattern lists the system schemas too, but still only the visible objects.
        if system && pattern.is_empty() {
            "AND pg_catalog.pg_table_is_visible(c.oid)".to_string()
        } else {
            name_clause(pattern, "n.nspname", "c.relname", "pg_catalog.pg_table_is_visible(c.oid)")
        }
    )
}

/// `\dy` (psql's `listEventTriggers`): the event triggers by name; `+` adds the description.
fn event_triggers_sql(pattern: &str, plus: bool) -> String {
    let filter = if pattern.is_empty() {
        String::new()
    } else {
        format!(" WHERE evtname ~ {}", sql_literal(&pattern_to_regex(pattern)))
    };
    let description = if plus { ", pg_catalog.obj_description(e.oid, 'pg_event_trigger') AS \"Description\"" } else { "" };
    format!(
        r#"SELECT evtname AS "Name", evtevent AS "Event", pg_catalog.pg_get_userbyid(e.evtowner) AS "Owner", CASE evtenabled WHEN 'O' THEN 'enabled' WHEN 'R' THEN 'replica' WHEN 'A' THEN 'always' WHEN 'D' THEN 'disabled' END AS "Enabled", e.evtfoid::pg_catalog.regproc AS "Function", pg_catalog.array_to_string(ARRAY(SELECT x FROM pg_catalog.unnest(evttags) AS t(x)), ', ') AS "Tags"{description} FROM pg_catalog.pg_event_trigger e{filter} ORDER BY 1"#
    )
}

/// `\ddp` (psql's `listDefaultACLs`): the default access privileges per owner, schema and object type.
/// A pattern matches the schema name or the owner name.
fn default_privileges_sql(pattern: &str) -> String {
    let filter = if pattern.is_empty() {
        String::new()
    } else {
        let regex = sql_literal(&pattern_to_regex(pattern));
        format!(" WHERE (n.nspname ~ {regex} OR pg_catalog.pg_get_userbyid(d.defaclrole) ~ {regex})")
    };
    format!(
        r#"SELECT pg_catalog.pg_get_userbyid(d.defaclrole) AS "Owner", n.nspname AS "Schema", CASE d.defaclobjtype WHEN 'r' THEN 'table' WHEN 'S' THEN 'sequence' WHEN 'f' THEN 'function' WHEN 'T' THEN 'type' WHEN 'n' THEN 'schema' WHEN 'L' THEN 'large object' END AS "Type", CASE WHEN pg_catalog.array_length(d.defaclacl, 1) = 0 THEN '(none)' ELSE pg_catalog.array_to_string(d.defaclacl, E'\n') END AS "Access privileges" FROM pg_catalog.pg_default_acl d LEFT JOIN pg_catalog.pg_namespace n ON n.oid = d.defaclnamespace{filter} ORDER BY 1, 2, 3"#
    )
}

/// `\dp` (psql's `listPrivileges`): the access privileges of the tables, views, materialized views,
/// sequences, foreign tables and partitioned tables, with the column privileges and the policies.
fn privileges_sql(pattern: &str, system: bool) -> String {
    let filter = if system && pattern.is_empty() {
        "AND pg_catalog.pg_table_is_visible(c.oid)".to_string()
    } else {
        name_clause(pattern, "n.nspname", "c.relname", "pg_catalog.pg_table_is_visible(c.oid)")
    };
    format!(
        r#"SELECT n.nspname AS "Schema", c.relname AS "Name", CASE c.relkind WHEN 'r' THEN 'table' WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' WHEN 'S' THEN 'sequence' WHEN 'f' THEN 'foreign table' WHEN 'p' THEN 'partitioned table' END AS "Type", CASE WHEN pg_catalog.array_length(c.relacl, 1) = 0 THEN '(none)' ELSE pg_catalog.array_to_string(c.relacl, E'\n') END AS "Access privileges", pg_catalog.array_to_string(ARRAY(SELECT a.attname || E':\n  ' || pg_catalog.array_to_string(a.attacl, E'\n  ') FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND NOT a.attisdropped AND a.attacl IS NOT NULL), E'\n') AS "Column privileges", pg_catalog.array_to_string(ARRAY(SELECT pol.polname || CASE WHEN NOT pol.polpermissive THEN E' (RESTRICTIVE)' ELSE '' END || CASE WHEN pol.polcmd != '*' THEN E' (' || pol.polcmd::pg_catalog.text || E'):' ELSE E':' END || CASE WHEN pol.polqual IS NOT NULL THEN E'\n  (u): ' || pg_catalog.pg_get_expr(pol.polqual, pol.polrelid) ELSE E'' END || CASE WHEN pol.polwithcheck IS NOT NULL THEN E'\n  (c): ' || pg_catalog.pg_get_expr(pol.polwithcheck, pol.polrelid) ELSE E'' END || CASE WHEN pol.polroles <> '{{0}}' THEN E'\n  to: ' || pg_catalog.array_to_string(ARRAY(SELECT rolname FROM pg_catalog.pg_roles WHERE oid = ANY (pol.polroles) ORDER BY 1), E', ') ELSE E'' END FROM pg_catalog.pg_policy pol WHERE pol.polrelid = c.oid), E'\n') AS "Policies" FROM pg_catalog.pg_class c LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'v', 'm', 'S', 'f', 'p') {filter} ORDER BY 1, 2"#
    )
}

/// A name pattern as a WHERE clause for a catalog listing. Without a pattern, system schemas are
/// left out and only visible objects are listed. A `schema.name` pattern matches both parts, and
/// is not checked for visibility (as in psql).
fn name_clause(pattern: &str, schema_column: &str, name_column: &str, visible: &str) -> String {
    if pattern.is_empty() {
        format!("AND {schema_column} <> 'pg_catalog' AND {schema_column} <> 'information_schema' AND {visible}")
    } else if let Some((schema, name)) = pattern.split_once('.') {
        format!(
            "AND {schema_column} ~ {} AND {name_column} ~ {}",
            sql_literal(&pattern_to_regex(schema)),
            sql_literal(&pattern_to_regex(name))
        )
    } else {
        format!("AND {name_column} ~ {} AND {visible}", sql_literal(&pattern_to_regex(pattern)))
    }
}

/// Quotes an identifier only when it needs quoting (psql's `fmtId` rule, without the keyword list).
pub fn quote_identifier(name: &str) -> String {
    let plain = name.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if plain {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

#[cfg(test)]
mod tests {
    use super::{listing_sql, name_clause, quote_identifier, Listing};

    #[test]
    fn name_clause_checks_visibility_only_without_a_schema() {
        let visible = "pg_catalog.pg_type_is_visible(t.oid)";
        assert_eq!(name_clause("", "n.nspname", "t.typname", visible), format!("AND n.nspname <> 'pg_catalog' AND n.nspname <> 'information_schema' AND {visible}"));
        assert_eq!(name_clause("a*", "n.nspname", "t.typname", visible), format!("AND t.typname ~ '^a.*$' AND {visible}"));
        assert_eq!(name_clause("s.a*", "n.nspname", "t.typname", visible), "AND n.nspname ~ '^s$' AND t.typname ~ '^a.*$'");
    }

    #[test]
    fn roles_hide_system_roles_unless_asked() {
        assert!(listing_sql(Listing::Roles, false, "").contains("rolname !~ '^pg_'"));
        assert!(!listing_sql(Listing::Roles, true, "").contains("rolname !~ '^pg_'"));
        assert!(listing_sql(Listing::Roles, false, "pg_x").contains("rolname ~ '^pg_x$'"));
    }

    #[test]
    fn identifiers_are_quoted_only_when_needed() {
        assert_eq!(quote_identifier("users_1"), "users_1");
        assert_eq!(quote_identifier("Users"), "\"Users\"");
        assert_eq!(quote_identifier("a\"b"), "\"a\"\"b\"");
    }
}
