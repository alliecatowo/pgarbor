//! `pgarbor dump` (lease CLI-26): pg_dump-like plain SQL schema + data.
//!
//! The catalog query surface is still being implemented by the embedded SQL leases. This command
//! refuses to write a partial dump until those catalog queries can provide a complete inventory.
use pgarbor_common::PgError;
use crate::cli::DumpArgs;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;

/// Run a consistent plain SQL dump. A partial dump is never presented as successful output.
pub fn run(ctx: &mut Ctx, args: &DumpArgs) -> CliResult<Exit> {
    if ctx.json && args.output.is_none() {
        return Err(CliError::usage("--json requires --output for dump"));
    }
    let target = crate::paths::resolve_target(args.file.as_deref(), &args.target)?;
    let db = crate::open::open_database(&target.db_path, &crate::open::OpenSpec::read_only())?;
    let branch = crate::paths::bind_branch(&db, &target)?;
    let mut session = db.session(&branch, pgarbor::SessionOptions::default())?;
    session.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")?;
    let work = build_dump(&mut session, args, ctx);
    ctx.progress_clear();
    let _ = session.simple_query("ROLLBACK");
    session.close();
    db.close()?;
    let (text, tables, rows) = work?;
    if let Some(path) = &args.output {
        use std::io::Write;
        let mut tmp = path.as_os_str().to_os_string();
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d|d.as_nanos()).unwrap_or(0);
        tmp.push(format!(".tmp-{}-{nonce}", std::process::id()));
        let tmp = std::path::PathBuf::from(tmp);
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        let published = (|| -> std::io::Result<()> {file.write_all(text.as_bytes())?;file.sync_all()?;std::fs::rename(&tmp,path)?;Ok(())})();
        if let Err(e) = published {let _=std::fs::remove_file(&tmp);return Err(CliError::io("write dump", &e));}
        if ctx.json {ctx.emit_json(&serde_json::json!({"path":path.display().to_string(),"tables":tables,"rows":rows,"bytes":text.len()}))?;}
        if ctx.progress {ctx.info(&format!("dumped {tables} tables, {rows} rows to {}", path.display()));}
    } else {use std::io::Write;ctx.out.write_all(text.as_bytes())?;ctx.out.flush()?;}
    Ok(Exit::OK)
}

/// PostgreSQL `quote_ident`: leaves simple lowercase non-keywords bare; otherwise quotes and
/// doubles embedded double quotes.
pub fn quote_ident(s: &str) -> Result<String, CliError> {
    // The engine's keyword table, so dumps quote exactly what `quote_ident()` quotes.
    Ok(pgarbor::quote_identifier(s)?)
}

/// PostgreSQL literal quoting under `standard_conforming_strings = on`.
pub fn quote_literal(s: &str) -> Result<String, CliError> {
    let escaped = s.contains(['\\', '\n', '\r']);
    let mut out = String::with_capacity(s.len() + if escaped { 3 } else { 2 });
    if escaped { out.push('E'); }
    out.push('\'');
    for c in s.chars() {
        match c {
            '\'' => out.push_str("''"),
            '\\' if escaped => out.push_str("\\\\"),
            '\n' if escaped => out.push_str("\\n"),
            '\r' if escaped => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out.push('\'');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_quoting() {
        for (input, expected) in [("simple_name", "simple_name"), ("select", "\"select\""),
            ("Mixed", "\"Mixed\""), ("a\"b", "\"a\"\"b\""),
            ("join", "\"join\""), ("like", "\"like\""), ("left", "\"left\""), ("between", "\"between\""), ("name", "name")] {
            assert_eq!(quote_ident(input).expect("quote identifier"), expected);
        }
    }

    #[test]
    fn literal_quoting() {
        assert_eq!(quote_literal("plain").expect("quote literal"), "'plain'");
        assert_eq!(quote_literal("it's").expect("quote literal"), "'it''s'");
        assert_eq!(quote_literal("a\\b").expect("quote literal"), "E'a\\\\b'");
        assert_eq!(quote_literal("a\nb\rc").expect("quote literal"), r"E'a\nb\rc'");
    }

    #[test]
    fn calls_are_found_outside_literals_and_comments() {
        assert_eq!(called_names(r#"CHECK ((pg_catalog."nextval" /* a /* b */ ' */ ('s''(') > Random ()))"#),
            ["check", "nextval", "random"]);
        assert!(called_names("x <> E'\\' random(' -- random(").is_empty());
    }

    #[test]
    fn table_statements_name_their_parents_and_clauses() {
        assert_eq!(create_table_statement("public.t", "a integer", " WITH (fillfactor='70')", None),
            "CREATE TABLE public.t (a integer) WITH (fillfactor='70')");
        assert_eq!(create_table_statement("public.z", "", "", None), "CREATE TABLE public.z ()");
        assert_eq!(create_table_statement("public.c", "x integer", " INHERITS (public.p)", None),
            "CREATE TABLE public.c (x integer) INHERITS (public.p)");
        assert_eq!(create_table_statement("public.p1", "", " TABLESPACE fast", Some("PARTITION OF public.p FOR VALUES IN (1)")),
            "CREATE TABLE public.p1 PARTITION OF public.p FOR VALUES IN (1) TABLESPACE fast");
    }

    #[test]
    fn refusal_names_every_blocker_and_keeps_unsupported_exit() {
        let blockers = vec!["public.items_id_seq (sequence)".to_owned(), "public.item_view (view)".to_owned()];
        let err = refuse(&blockers);
        assert_eq!(err.exit, crate::exit::Exit::UNSUPPORTED);
        assert_eq!(err.exit.code(), 8);
        assert_eq!(err.sqlstate.as_deref(), Some("0A000"));
        assert!(err.message.contains("2 unsupported objects"), "{}", err.message);
        assert!(err.message.contains("public.items_id_seq (sequence)"), "{}", err.message);
        assert!(err.message.contains("public.item_view (view)"), "{}", err.message);
        assert!(err.detail.as_deref().is_some_and(|d| d.starts_with("pgarbor-unimplemented: CLI-26")));
        assert!(err.hint.as_deref().is_some_and(|h| h.contains("rerun dump")));
        assert_eq!(qualified_name("Odd Schema", "t").expect("qualify"), "\"Odd Schema\".t");
        assert_eq!(relkind_name("S"), "sequence");
    }

    #[test]
    fn table_grant_target_skips_quoted_privileges_and_reads_qualified_name() {
        assert_eq!(table_grant_target("REVOKE ALL ON TABLE public.t FROM PUBLIC, r;\n"), Some("public.t"));
        assert_eq!(table_grant_target("GRANT SELECT ON TABLE \"Odd\".\"a TO b\" TO r;\n"), Some("\"Odd\".\"a TO b\""));
        assert_eq!(table_grant_target("GRANT SELECT(\" ON TABLE \") ON TABLE public.v TO r;\n"), Some("public.v"));
        assert_eq!(table_grant_target("GRANT SELECT(\"a\"\"b\") ON TABLE \"s.1\".\"v\"\"2\" TO r;\n"), Some("\"s.1\".\"v\"\"2\""));
        assert_eq!(table_grant_target("REVOKE ALL ON SEQUENCE public.s FROM PUBLIC, r;\n"), None);
    }
}

/// For a `GRANT ... ON TABLE <schema.name> ...` or `REVOKE ... ON TABLE <schema.name> ...`
/// statement emitted by `dump_extras`, return the target `<schema.name>` slice.
fn table_grant_target(stmt: &str) -> Option<&str> {
    let bytes = stmt.as_bytes();
    let mut i = 0;
    let mut prev_word_is_on = false;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        i += 1;
                        if bytes.get(i) == Some(&b'"') { i += 1; } else { break; }
                    } else {
                        i += 1;
                    }
                }
                prev_word_is_on = false;
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$') {
                    i += 1;
                }
                let word = &stmt[start..i];
                if prev_word_is_on && word.eq_ignore_ascii_case("TABLE") {
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() { i += 1; }
                    let target_start = i;
                    let read_ident = |pos: &mut usize| -> bool {
                        if bytes.get(*pos) == Some(&b'"') {
                            *pos += 1;
                            while *pos < bytes.len() {
                                if bytes[*pos] == b'"' {
                                    *pos += 1;
                                    if bytes.get(*pos) == Some(&b'"') { *pos += 1; } else { return true; }
                                } else {
                                    *pos += 1;
                                }
                            }
                            false
                        } else {
                            let s = *pos;
                            while *pos < bytes.len() && (bytes[*pos].is_ascii_alphanumeric() || matches!(bytes[*pos], b'_' | b'$')) {
                                *pos += 1;
                            }
                            *pos > s
                        }
                    };
                    if !read_ident(&mut i) || bytes.get(i) != Some(&b'.') { return None; }
                    i += 1;
                    if !read_ident(&mut i) { return None; }
                    return Some(&stmt[target_start..i]);
                }
                prev_word_is_on = word.eq_ignore_ascii_case("ON");
            }
            b if b.is_ascii_whitespace() => { i += 1; }
            _ => { prev_word_is_on = false; i += 1; }
        }
    }
    None
}


pub(super) fn text_rows(session: &mut pgarbor::Session, sql: &str) -> CliResult<Vec<Vec<Option<String>>>> {
    let outputs=session.simple_query(sql)?;let mut data=Vec::new();
    for out in outputs {
        if let pgarbor::StatementResult::Rows {columns,rows,..}=out.result {
            for row in rows {
                let encoded=session.encode_row(&columns,&vec![pgarbor::FormatCode::Text;columns.len()],&row)?;
                data.push(encoded.into_iter().map(|value|value.map(String::from_utf8).transpose().map_err(|_|CliError::internal("dump catalog text is not UTF8"))).collect::<CliResult<Vec<_>>>()?);
            }
        }
    }
    Ok(data)
}
pub(super) fn required(row: &[Option<String>], slot: usize) -> CliResult<&str> {
    row.get(slot).and_then(|v|v.as_deref()).ok_or_else(||CliError::internal("missing dump catalog field"))
}
/// The blockers of `build_dump` that stay in force for a data-only dump.
const DATA_READING_BLOCKERS: [&str; 3] = ["table inheritance or partitioning", "row-level security policies", "large objects"];

/// One refusal naming every blocker (`schema.object (kind)[: reason]`). Stays 0A000 (exit 8).
fn refuse(blockers: &[String]) -> CliError {
    let plural=if blockers.len()==1 {""} else {"s"};
    CliError::from(PgError::unimplemented("CLI-26",format!("dump of {} unsupported object{plural} [{}]",blockers.len(),blockers.join("; ")))
        .with_hint("nothing was written; drop or replace the listed objects and rerun dump, or back up the database file itself while no writer has it open"))
}
/// `ALTER VIEW ... ALTER COLUMN ... SET DEFAULT` for each column default of a view. It must follow the
/// view's definition, so it is emitted after the views.
fn view_column_defaults(s: &mut pgarbor::Session, relations: &[Vec<Option<String>>]) -> CliResult<String> {
    let mut text = String::new();
    for row in text_rows(s, "SELECT a.attrelid, a.attname, pg_get_expr(d.adbin, d.adrelid) FROM pg_attrdef d JOIN pg_attribute a ON a.attrelid=d.adrelid AND a.attnum=d.adnum JOIN pg_class c ON c.oid=d.adrelid WHERE c.relkind='v' ORDER BY d.adrelid, d.adnum")? {
        let oid = required(&row, 0)?;
        let Some(view) = relations.iter().find(|r| r.first().and_then(|v| v.as_deref()) == Some(oid)) else {
            return Err(CliError::internal("view column default without a relation"));
        };
        text.push_str(&format!("ALTER VIEW {} ALTER COLUMN {} SET DEFAULT {};\n", qualified_name(required(view, 1)?, required(view, 2)?)?, quote_ident(required(&row, 1)?)?, required(&row, 2)?));
    }
    Ok(text)
}
/// `CREATE TABLE` for a table, or for a partition, which takes its columns from its parent.
fn create_table_statement(qualified: &str, defs: &str, clauses: &str, partition_of: Option<&str>) -> String {
    match partition_of {
        Some(clause) => format!("CREATE TABLE {qualified} {clause}{clauses}"),
        None => format!("CREATE TABLE {qualified} ({defs}){clauses}"),
    }
}
/// The ` WITH (...)` clause of a relation's storage parameters, or nothing when it has none.
pub(super) fn reloptions_clause(s: &mut pgarbor::Session, oid: u32) -> CliResult<String> {
    let mut items = Vec::new();
    for row in text_rows(s, &format!("SELECT o.option_name, o.option_value FROM pg_catalog.pg_class c, pg_catalog.pg_options_to_table(c.reloptions) o WHERE c.oid={oid}"))? {
        // A parameter name may be qualified by a namespace, as in toast.autovacuum_enabled.
        let name = required(&row, 0)?.split('.').map(quote_ident).collect::<CliResult<Vec<_>>>()?.join(".");
        items.push(format!("{name}={}", quote_literal(required(&row, 1)?)?));
    }
    for row in text_rows(s, &format!("SELECT o.option_name, o.option_value FROM pg_catalog.pg_class c JOIN pg_catalog.pg_class t ON t.oid=c.reltoastrelid, pg_catalog.pg_options_to_table(t.reloptions) o WHERE c.oid={oid}"))? {
        items.push(format!("toast.{}={}", quote_ident(required(&row, 0)?)?, quote_literal(required(&row, 1)?)?));
    }
    Ok(if items.is_empty() { String::new() } else { format!(" WITH ({})", items.join(", ")) })
}
fn relkind_name(kind: &str) -> &'static str {
    match kind {"r"=>"table","i"=>"index","S"=>"sequence","v"=>"view","m"=>"materialized view","c"=>"composite type","f"=>"foreign table","p"=>"partitioned table","I"=>"partitioned index",_=>"relation"}
}
pub(super) fn qualified_name(schema: &str, name: &str) -> CliResult<String> {Ok(format!("{}.{}",quote_ident(schema)?,quote_ident(name)?))}

/// One sequence of the dump, with its `OWNED BY` column when it has one.
struct SequenceDef {
    oid: String,
    qualified: String,
    /// `AS type` of `CREATE SEQUENCE`; identity sequences take their type from the column.
    data_type: String,
    /// Option clauses in pg_dump order, shared by `CREATE SEQUENCE` and `ADD ... AS IDENTITY`.
    options: String,
    owner: Option<SequenceOwner>,
}
struct SequenceOwner {
    table_oid: String,
    column: String,
    /// Internal dependency: the sequence backs an identity column.
    identity: bool,
}

/// The sequences among `relations`, the dump's relation inventory.
fn read_sequences(s: &mut pgarbor::Session, relations: &[Vec<Option<String>>]) -> CliResult<Vec<SequenceDef>> {
    let owners=text_rows(s,"SELECT d.objid, d.refobjid, a.attname, d.deptype FROM pg_depend d JOIN pg_attribute a ON a.attrelid=d.refobjid AND a.attnum=d.refobjsubid WHERE d.classid=1259 AND d.refclassid=1259 AND d.deptype IN ('a','i')")?;
    let mut sequences=Vec::new();
    for q in text_rows(s,"SELECT s.seqrelid, n.nspname, c.relname, format_type(s.seqtypid, NULL), s.seqstart, s.seqincrement, s.seqmin, s.seqmax, s.seqcache, s.seqcycle FROM pg_sequence s JOIN pg_class c ON c.oid=s.seqrelid JOIN pg_namespace n ON n.oid=c.relnamespace ORDER BY s.seqrelid")? {
        let oid=required(&q,0)?.to_owned();
        if !relations.iter().any(|r|r.first().and_then(|v|v.as_deref())==Some(oid.as_str())) {continue;}
        let mut options=format!("START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {} CACHE {}",required(&q,4)?,required(&q,5)?,required(&q,6)?,required(&q,7)?,required(&q,8)?);
        if required(&q,9)?=="t" {options.push_str(" CYCLE");}
        let owner=match owners.iter().find(|o|o.first().and_then(|v|v.as_deref())==Some(oid.as_str())) {
            Some(o)=>Some(SequenceOwner {table_oid:required(o,1)?.to_owned(),column:required(o,2)?.to_owned(),identity:required(o,3)?=="i"}),
            None=>None,
        };
        sequences.push(SequenceDef {qualified:qualified_name(required(&q,1)?,required(&q,2)?)?,data_type:required(&q,3)?.to_owned(),options,owner,oid});
    }
    Ok(sequences)
}

/// The user relations that are not among `relations`, the dump's relation inventory.
fn omitted_relations(s: &mut pgarbor::Session, relations: &[Vec<Option<String>>]) -> CliResult<Vec<super::dump_data::Omitted>> {
    let mut omitted=Vec::new();
    for r in text_rows(s,"SELECT c.oid, n.nspname, c.relname, c.relkind, c.reltype, t.typarray FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace LEFT JOIN pg_type t ON t.oid=c.reltype WHERE c.oid>=16384")? {
        let oid=required(&r,0)?;
        if relations.iter().any(|listed|listed.first().and_then(|v|v.as_deref())==Some(oid) && !matches!(listed.get(3).and_then(|v|v.as_deref()),Some("v"|"m"))) {continue;}
        let number=|slot:usize|->CliResult<u32> {r.get(slot).and_then(|v|v.as_deref()).map_or(Ok(0),|v|v.parse().map_err(|_|CliError::internal("invalid catalog oid")))};
        omitted.push(super::dump_data::Omitted {
            oid:number(0)?,
            types:[number(4)?,number(5)?],
            what:format!("{} {}",relkind_name(required(&r,3)?),qualified_name(required(&r,1)?,required(&r,2)?)?),
        });
    }
    Ok(omitted)
}

/// `setval` call restoring the position of `sequence`, including `is_called = false` states.
fn sequence_position(s: &mut pgarbor::Session, sequence: &SequenceDef) -> CliResult<String> {
    let oid=sequence.oid.parse::<u32>().map_err(|_|CliError::internal("invalid sequence oid"))?;
    let state=text_rows(s,&format!("SELECT last_value, is_called FROM pg_get_sequence_data({oid}::oid::regclass)"))?;
    let row=state.first().ok_or_else(||CliError::internal("missing sequence state"))?;
    let is_called=if required(row,1)?=="t" {"true"} else {"false"};
    Ok(format!("SELECT pg_catalog.setval({}, {}, {is_called});\n",quote_literal(&sequence.qualified)?,required(row,0)?))
}

/// The names that `sql` calls as functions: every word or quoted identifier before a `(`, outside
/// string literals and comments. Keywords and type names are among them.
fn called_names(sql: &str) -> Vec<String> {
    let mut chars = sql.chars().peekable();
    let (mut names, mut word) = (Vec::new(), None::<String>);
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                // A doubled quote reads as two adjacent literals.
                let escapes = word.take().is_some_and(|w| w == "e");
                while let Some(c) = chars.next() {
                    match c {
                        '\\' if escapes => { chars.next(); }
                        '\'' => break,
                        _ => {}
                    }
                }
            }
            '"' => {
                let mut name = String::new();
                while let Some(c) = chars.next() {
                    if c == '"' && chars.next_if_eq(&'"').is_none() { break; }
                    name.push(c);
                }
                word = Some(name);
            }
            '-' if chars.next_if_eq(&'-').is_some() => { chars.find(|&c| c == '\n'); }
            '/' if chars.next_if_eq(&'*').is_some() => {
                let (mut depth, mut last) = (1, ' ');
                for c in chars.by_ref() {
                    match (last, c) {
                        ('*', '/') => { depth -= 1; last = ' '; }
                        ('/', '*') => { depth += 1; last = ' '; }
                        _ => last = c,
                    }
                    if depth == 0 { break; }
                }
            }
            '(' => names.extend(word.take()),
            c if c.is_alphanumeric() || c == '_' => {
                let mut name = c.to_ascii_lowercase().to_string();
                while let Some(c) = chars.next_if(|&c| c.is_alphanumeric() || c == '_' || c == '$') {
                    name.push(c.to_ascii_lowercase());
                }
                word = Some(name);
            }
            c if c.is_whitespace() => {}
            _ => word = None,
        }
    }
    names
}

// The supported inventory is deliberately checked before publishing any bytes. A database
// containing unsupported objects gets 0A000, never a deceptively successful partial dump.
// Blockers are collected across the whole inventory so one refusal lists all of them.
/// One column of a `CREATE TABLE`, with what must exist before it can be declared.
struct ColumnDdl {
    def: String,
    attnum: i32,
    /// Relations that table creation has yet to make: the tables whose row types the column has,
    /// and those the generation expression names.
    needs: Vec<String>,
    /// Other tables whose row types the generation expression uses, which needs all their fields.
    needs_complete: Vec<String>,
    /// The table whose row type, or array of it, is the column's type.
    row_type: Option<String>,
    /// Columns of the same table the generation expression reads.
    reads: Vec<i32>,
    /// Oid of the column's identity sequence and the statement that creates it.
    identity: Option<(String, String)>,
}
struct TableDdl {
    oid: String,
    qualified: String,
    columns: Vec<ColumnDdl>,
    /// What follows the column list: `PARTITION BY`, then the ` WITH (...)` storage parameters.
    clauses: String,
    /// Tables that must exist before this one is created.
    needs: Vec<String>,
    /// For a partition: `PARTITION OF parent FOR VALUES ...`, which takes the place of the columns.
    partition_of: Option<String>,
}

/// Emit table DDL so that everything a column uses exists before it. A table is created
/// whole when possible, since only `CREATE TABLE` accepts a generated column that reads a later
/// one. A table waiting on something that depends on its own existence is created up to such a
/// column and completed with `ADD COLUMN`, which keeps the column order. A row type is complete
/// once its table has every column and the row types of those columns are complete too. Tables for
/// which neither works are returned. Routines are placed among the tables, each as soon as the
/// routines and tables it depends on exist, and those that never can be are returned too.
fn schedule_tables(tables: &[TableDdl], routines: &[RoutineDdl], text: &mut String) -> Vec<String> {
    let mut defined = vec![false; routines.len()];
    let mut created = std::collections::HashSet::<&str>::new();
    let mut complete = std::collections::HashSet::<&str>::new();
    // Tables that have every column. A column of the row type of a table waits for that: once the type is in use,
    // PostgreSQL refuses to add a column that rewrites the table.
    let mut whole = std::collections::HashSet::<&str>::new();
    let ready = |c: &ColumnDdl,
                 created: &std::collections::HashSet<&str>,
                 complete: &std::collections::HashSet<&str>,
                 whole: &std::collections::HashSet<&str>| {
        c.row_type.as_deref().is_none_or(|oid| whole.contains(oid))
            && c.needs.iter().all(|oid| created.contains(oid.as_str()))
            && c.needs_complete.iter().all(|oid| complete.contains(oid.as_str()))
    };
    // Number of columns of each table emitted so far; `None` until the table exists.
    let mut emitted: Vec<Option<usize>> = vec![None; tables.len()];
    let create = |table: &TableDdl, count: usize, text: &mut String| {
        let columns = &table.columns[..count];
        let defs = columns.iter().map(|c| c.def.as_str()).collect::<Vec<_>>().join(", ");
        text.push_str(&format!("{};\n", create_table_statement(&table.qualified, &defs, &table.clauses, table.partition_of.as_deref())));
        for (_, ddl) in columns.iter().filter_map(|c| c.identity.as_ref()) {
            text.push_str(ddl);
        }
    };
    // What exists once the first `count` columns of a table have been created.
    fn provides(table: &TableDdl, count: usize) -> impl Iterator<Item = &str> {
        std::iter::once(table.oid.as_str()).chain(table.columns[..count].iter().filter_map(|c| c.identity.as_ref()).map(|i| i.0.as_str()))
    }
    loop {
        let mut progressed = false;
        for (table, done) in tables.iter().zip(&emitted) {
            if *done == Some(table.columns.len()) {
                progressed |= whole.insert(table.oid.as_str());
            }
            if *done == Some(table.columns.len()) && table.columns.iter().all(|c| c.row_type.as_deref().is_none_or(|oid| complete.contains(oid))) {
                progressed |= complete.insert(table.oid.as_str());
            }
        }
        for (routine, done) in routines.iter().zip(&mut defined) {
            if !*done
                && routine.needs.iter().all(|oid| created.contains(oid.as_str()))
                && routine.needs_complete.iter().all(|oid| complete.contains(oid.as_str()))
            {
                text.push_str(routine.def.trim_end());
                text.push_str(";\n");
                created.insert(routine.oid.as_str());
                *done = true;
                progressed = true;
            }
        }
        for (table, done) in tables.iter().zip(&mut emitted) {
            match done {
                None if table.needs.iter().all(|oid| created.contains(oid.as_str())) && table.columns.iter().all(|c| ready(c, &created, &complete, &whole)) => {
                    create(table, table.columns.len(), text);
                    created.extend(provides(table, table.columns.len()));
                    *done = Some(table.columns.len());
                    progressed = true;
                }
                None => {}
                Some(count) => {
                    while let Some(column) = table.columns.get(*count).filter(|c| ready(c, &created, &complete, &whole)) {
                        text.push_str(&format!("ALTER TABLE {} ADD COLUMN {};\n", table.qualified, column.def));
                        if let Some((oid, ddl)) = &column.identity {
                            text.push_str(ddl);
                            created.insert(oid);
                        }
                        *count += 1;
                        progressed = true;
                    }
                }
            }
        }
        if progressed {
            continue;
        }
        // Nothing can be created whole: split one table to make it and its first identity sequences.
        let split = tables.iter().zip(&emitted).enumerate().find_map(|(index, (table, done))| {
            if done.is_some() {
                return None;
            }
            let columns = &table.columns;
            let count = (0..columns.len()).rev().find(|&count| {
                let (head, tail) = columns.split_at(count);
                head.iter().all(|c| ready(c, &created, &complete, &whole) && c.reads.iter().all(|read| head.iter().any(|h| h.attnum == *read)))
                    && tail.iter().all(|c| c.reads.iter().all(|read| *read <= c.attnum))
            })?;
            Some((index, count))
        });
        let Some((index, count)) = split else { break };
        create(&tables[index], count, text);
        created.extend(provides(&tables[index], count));
        emitted[index] = Some(count);
    }
    tables.iter().zip(emitted).filter(|(table, done)| *done != Some(table.columns.len())).map(|(table, _)| format!("{} (table): columns that cannot be declared after what they use", table.qualified))
        .chain(routines.iter().zip(defined).filter(|(_, done)| !done).map(|(routine, _)| format!("{} (routine): depends on objects that cannot be created before it", routine.qualified)))
        .collect()
}

/// One function or procedure, with what must exist before it can be defined.
struct RoutineDdl {
    oid: String,
    qualified: String,
    /// `pg_get_functiondef`, without the terminating semicolon.
    def: String,
    /// Routines and identity sequences the definition uses.
    needs: Vec<String>,
    /// Tables the definition uses, which needs all their columns.
    needs_complete: Vec<String>,
}

/// The user's functions and procedures. Those the dump cannot reproduce are added to `blockers`.
fn read_routines(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<RoutineDdl>> {
    let mut routines=Vec::new();
    // A type's constructor functions are created with the type (PG: an internal dependency).
    let constructors: std::collections::HashSet<String> = text_rows(s,"SELECT objid FROM pg_depend WHERE classid=1255 AND refclassid=1247 AND deptype='i'")?
        .into_iter().filter_map(|r|r.into_iter().next().flatten()).collect();
    for p in text_rows(s,"SELECT p.oid, n.nspname, p.proname, p.prokind FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname NOT IN ('pg_catalog','information_schema') ORDER BY p.oid")? {
        let oid=required(&p,0)?.to_owned();
        if constructors.contains(&oid) {continue;}
        let qualified=qualified_name(required(&p,1)?,required(&p,2)?)?;
        // Aggregates are written by dump_extras::aggregates; window functions are not dumped.
        if required(&p,3)?=="a" {continue;}
        if !matches!(required(&p,3)?,"f"|"p") {blockers.push(format!("{qualified} (routine): aggregate or window function"));continue;}
        let number=oid.parse::<u32>().map_err(|_|CliError::internal("invalid routine oid"))?;
        let rows=text_rows(s,&format!("SELECT pg_get_functiondef({number}::oid)"))?;
        let def=required(rows.first().ok_or_else(||CliError::internal("missing routine definition"))?,0)?.to_owned();
        routines.push(RoutineDdl {oid,qualified,def,needs:Vec::new(),needs_complete:Vec::new()});
    }
    Ok(routines)
}

/// The oids of the routines that call a user aggregate or operator, and of the routines that call those.
/// Such a routine is written after the aggregates and operators. An aggregate or operator whose own
/// function is one of them cannot be ordered, so it is refused.
fn deferred_routines(s: &mut pgarbor::Session, routines: &[RoutineDdl], data_only: bool, blockers: &mut Vec<String>) -> CliResult<std::collections::HashSet<String>> {
    let mut deferred = std::collections::HashSet::<String>::new();
    for row in text_rows(s,"SELECT d.objid, d.refclassid, d.refobjid FROM pg_depend d WHERE d.classid=1255 AND ((d.refclassid=2617 AND d.refobjid>=16384) OR (d.refclassid=1255 AND d.refobjid IN (SELECT aggfnoid::oid FROM pg_aggregate WHERE aggfnoid::oid>=16384)))")? {
        deferred.insert(required(&row,0)?.to_owned());
    }
    while let Some(r) = routines.iter().find(|r| !deferred.contains(&r.oid) && r.needs.iter().any(|n| deferred.contains(n))) {
        deferred.insert(r.oid.clone());
    }
    if !data_only {
        for row in text_rows(s,"SELECT n.nspname, p.proname, a.aggtransfn::oid, a.aggfinalfn::oid FROM pg_aggregate a JOIN pg_proc p ON p.oid=a.aggfnoid JOIN pg_namespace n ON n.oid=p.pronamespace WHERE a.aggfnoid::oid>=16384")? {
            if deferred.contains(required(&row,2)?) || deferred.contains(required(&row,3)?) {
                blockers.push(format!("{} (aggregate): a support function calls a user aggregate or operator", qualified_name(required(&row,0)?,required(&row,1)?)?));
            }
        }
        for row in text_rows(s,"SELECT n.nspname, o.oprname, o.oprcode::oid FROM pg_operator o JOIN pg_namespace n ON n.oid=o.oprnamespace WHERE o.oid>=16384 AND o.oprcode<>0")? {
            if deferred.contains(required(&row,2)?) {
                blockers.push(format!("{}.{} (operator): its function calls a user aggregate or operator", quote_ident(required(&row,0)?)?, required(&row,1)?));
            }
        }
    }
    Ok(deferred)
}

/// Writes the routines of `pending` once the routines of `pending` that they call are written. The
/// others are already created by then. Returns a blocker for each one that cannot be written.
fn write_late_routines(mut pending: Vec<RoutineDdl>, text: &mut String) -> Vec<String> {
    let late: std::collections::HashSet<String> = pending.iter().map(|r| r.oid.clone()).collect();
    let mut created = std::collections::HashSet::<String>::new();
    while let Some(i) = pending.iter().position(|r| r.needs.iter().all(|n| !late.contains(n) || created.contains(n))) {
        let r = pending.remove(i);
        text.push_str(r.def.trim_end());
        text.push_str(";\n");
        created.insert(r.oid);
    }
    pending.iter().map(|r| format!("{} (routine): depends on objects that cannot be created before it", r.qualified)).collect()
}

/// `CREATE TRIGGER` for every user trigger, each followed by its firing state when not the default.
fn read_triggers(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    let mut triggers=Vec::new();
    let state_of=|enabled:&str|match enabled {"D"=>"DISABLE","R"=>"ENABLE REPLICA","A"=>"ENABLE ALWAYS",_=>"ENABLE"};
    // The clone a partition has of its parent's trigger is made with it; only its own firing state is stated,
    // after the state of its parent, whose ALTER TABLE sets the clones too.
    let mut clones=Vec::new();
    let all=text_rows(s,"SELECT oid, tgparentid, tgenabled FROM pg_trigger")?;
    let parent_of:std::collections::HashMap<&str,(&str,&str)>=all.iter().map(|r|Ok((required(r,0)?,(required(r,1)?,required(r,2)?)))).collect::<CliResult<_>>()?;
    for t in text_rows(s,"SELECT pg_get_triggerdef(t.oid), t.tgenabled, t.tgisinternal, n.nspname, c.relname, t.tgname, t.tgparentid FROM pg_trigger t JOIN pg_class c ON c.oid=t.tgrelid JOIN pg_namespace n ON n.oid=c.relnamespace ORDER BY t.tgrelid, t.tgname")? {
        let table=qualified_name(required(&t,3)?,required(&t,4)?)?;
        let state=Some(state_of(required(&t,1)?)).filter(|state|*state!="ENABLE");
        if required(&t,2)?=="t" {
            // Reloading the constraint recreates its triggers in the default state only.
            if state.is_some() {blockers.push(format!("{table} (table): disabled or replica constraint triggers"));}
            continue;
        }
        let mut ancestor=required(&t,6)?;
        if ancestor!="0" {
            if parent_of.get(ancestor).is_some_and(|(_,enabled)|required(&t,1).is_ok_and(|own|own!=*enabled)) {
                let mut depth=0;
                while let Some((next,_))=parent_of.get(ancestor).filter(|_|depth<parent_of.len()) {ancestor=next;depth+=1;}
                clones.push((depth,format!("ALTER TABLE {table} {} TRIGGER {};\n",state_of(required(&t,1)?),quote_ident(required(&t,5)?)?)));
            }
            continue;
        }
        triggers.push(format!("{};\n",required(&t,0)?));
        if let Some(state)=state {triggers.push(format!("ALTER TABLE {table} {state} TRIGGER {};\n",quote_ident(required(&t,5)?)?));}
    }
    clones.sort_by_key(|(depth,_)|*depth);
    triggers.extend(clones.into_iter().map(|(_,ddl)|ddl));
    Ok(triggers)
}

fn build_dump(s: &mut pgarbor::Session, args: &DumpArgs, ctx: &mut Ctx) -> CliResult<(String,usize,u64)> {
    let relations=text_rows(s,"SELECT c.oid, n.nspname, c.relname, c.relkind, c.relrowsecurity, c.relforcerowsecurity, c.relacl, c.relowner, c.relpersistence, c.reloptions, c.relreplident, c.reltablespace, c.reloftype FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname NOT IN ('pg_catalog','information_schema') AND n.nspname NOT LIKE 'pg_toast%' ORDER BY c.oid")?;
    let mut blockers:Vec<String>=Vec::new();
    for r in &relations {
        let kind=required(r,3)?;let object=qualified_name(required(r,1)?,required(r,2)?)?;let what=relkind_name(kind);
        // A composite type's relation is dumped as its type.
        if kind=="c" {continue;}
        if !matches!(kind,"r"|"i"|"S"|"v"|"m"|"p"|"I") {blockers.push(format!("{object} ({what})"));continue;}
        // Indexes print reloptions inside pg_get_indexdef(); views and matviews emit WITH (...) via reloptions_clause().
        if required(r,8)?!="p" || (!matches!(kind,"r"|"p"|"i"|"I"|"v"|"m") && r.get(9).is_some_and(Option::is_some)) || required(r,10)?!=if matches!(kind,"r"|"m"|"p") {"d"} else {"n"} {blockers.push(format!("{object} ({what}): custom ownership, persistence, options or replica identity"));}
    }
    let collations=super::dump_extras::collations(s,&mut blockers)?;
    // Tablespaces are in-place (a PGArbor database is one file), so each is recreated with LOCATION ''.
    let tablespace_names:std::collections::HashMap<String,String>=text_rows(s,"SELECT oid, spcname FROM pg_tablespace")?
        .iter().map(|r|Ok((required(r,0)?.to_owned(),quote_ident(required(r,1)?)?))).collect::<CliResult<_>>()?;
    let mut tablespaces=String::new();
    for r in text_rows(s,"SELECT spcname, spcowner, spcacl IS NOT NULL, spcoptions IS NOT NULL FROM pg_tablespace WHERE oid >= 16384 ORDER BY oid")? {
        if required(&r,1)?!="10" || required(&r,2)?=="t" || required(&r,3)?=="t" {blockers.push(format!("{} (tablespace): custom owner, privileges or options",quote_ident(required(&r,0)?)?));continue;}
        tablespaces.push_str(&format!("CREATE TABLESPACE {} LOCATION '';\n",quote_ident(required(&r,0)?)?));
    }

    let types=super::dump_objects::types(s,&mut blockers)?;
    let (foreign_servers,foreign_after)=super::dump_extras::foreign_servers(s,&mut blockers)?;
    let mut routines=read_routines(s,&mut blockers)?;
    let triggers=read_triggers(s,&mut blockers)?;
    // With --no-comments no COMMENT statement is written, so no comment can block the dump.
    let comments=if args.no_comments {Vec::new()} else {super::dump_extras::comments(s,&mut blockers)?};
    let rules=super::dump_extras::rules(s,&mut blockers)?;
    let mut early_privileges=super::dump_extras::schema_privileges(s,&mut blockers)?;
    let access=super::dump_extras::relation_privileges(s,&mut blockers)?;
    let view_names:std::collections::HashSet<String>=relations.iter()
        .filter(|r|matches!(r.get(3).and_then(|v|v.as_deref()),Some("v"|"m")))
        .map(|r|qualified_name(required(r,1)?,required(r,2)?))
        .collect::<CliResult<_>>()?;
    let mut relation_privileges=Vec::new();
    for stmt in access.privileges.into_iter().chain(super::dump_extras::column_privileges(s,&mut blockers)?) {
        if table_grant_target(&stmt).is_some_and(|target|view_names.contains(target)) {
            relation_privileges.push(stmt);
        } else {
            early_privileges.push(stmt);
        }
    }
    relation_privileges.extend(super::dump_extras::default_privileges(s,&mut blockers)?);
    relation_privileges.extend(foreign_after);
    relation_privileges.extend(super::dump_extras::conversions(s)?);
    let routine_privileges=super::dump_extras::routine_privileges(s,&mut blockers)?;
    relation_privileges.extend(super::dump_extras::language_privileges(s,&mut blockers)?);
    let (large_creates,large_contents,large_definitions)=super::dump_extras::large_objects(s,&mut blockers,args.data_only)?;
    // A sequence outside the inventory is not created, so nothing that names it can be reloaded.
    if !args.data_only {
        let listed=|oid:&str|relations.iter().find(|r|r.first().and_then(|v|v.as_deref())==Some(oid));
        let outside=text_rows(s,"SELECT c.oid, n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE c.relkind='S'")?;
        for d in text_rows(s,"SELECT COALESCE(a.adrelid, k.conrelid, i.indrelid), d.refobjid FROM pg_depend d LEFT JOIN pg_attrdef a ON d.classid=2604 AND a.oid=d.objid LEFT JOIN pg_constraint k ON d.classid=2606 AND k.oid=d.objid LEFT JOIN pg_index i ON d.classid=1259 AND i.indexrelid=d.objid WHERE d.refclassid=1259")? {
            let Some(user)=d.first().and_then(|v|v.as_deref()).and_then(listed) else {continue;};
            let referenced=required(&d,1)?;
            if listed(referenced).is_some() {continue;}
            for q in &outside {
                if required(q,0)?==referenced {
                    blockers.push(format!("{} ({}): uses sequence {}, which the dump excludes",qualified_name(required(user,1)?,required(user,2)?)?,relkind_name(required(user,3)?),qualified_name(required(q,1)?,required(q,2)?)?));
                }
            }
        }
    }
    let volatile: std::collections::HashSet<String> = text_rows(s,"SELECT proname FROM pg_proc WHERE provolatile = 'v'")?
        .into_iter().filter_map(|r|r.into_iter().next().flatten()).collect();
    // Anything else the dump cannot reproduce: refuse rather than silently drop it.
    for (sql,what) in [
        ("SELECT oid FROM pg_opclass WHERE oid >= 16384","user-defined operator classes"),
        ("SELECT oid FROM pg_opfamily WHERE oid >= 16384","user-defined operator families"),
        ("SELECT oid FROM pg_extension WHERE extname <> 'plpgsql'","installed extensions"),
        ("SELECT oid FROM pg_am WHERE oid >= 16384","user-defined access methods"),
        // A column grant cannot be written on a materialized view or a foreign table.
        ("SELECT a.attrelid FROM pg_attribute a JOIN pg_class c ON c.oid=a.attrelid WHERE a.attacl IS NOT NULL AND c.oid>=16384 AND c.relkind NOT IN ('r','p','v')","column privileges of a materialized view or foreign table"),
        ("SELECT oid FROM pg_publication","publications"),
        ("SELECT oid FROM pg_transform WHERE oid >= 16384","user-defined transforms"),
        ("SELECT oid FROM pg_language WHERE oid >= 16384","user-defined languages"),
        ("SELECT objoid FROM pg_seclabel","security labels"),
    ] {
        // A data-only dump writes no schema object, so a schema object does not block it (PG writes these in
        // SECTION_PRE_DATA or SECTION_POST_DATA, and `--data-only` keeps only SECTION_DATA). Inheritance, row
        // policies and large objects change which rows or values the dump reads, so they still block it.
        if args.data_only && !DATA_READING_BLOCKERS.contains(&what) {continue;}
        if !text_rows(s,sql)?.is_empty() {blockers.push(what.to_owned());}
    }
    let schemas=text_rows(s,"SELECT nspname FROM pg_namespace WHERE nspname NOT IN ('pg_catalog','information_schema','public') AND nspname NOT LIKE 'pg_toast%' AND nspname NOT LIKE 'pg_temp%' ORDER BY nspname")?;
    let mut text=String::from("-- PGArbor plain SQL dump\nSET standard_conforming_strings = on;\n");
    if !args.data_only {for r in schemas {text.push_str(&format!("CREATE SCHEMA {};\n",quote_ident(required(&r,0)?)?));}
        if !tablespaces.is_empty() {text.push_str(&format!("SET allow_in_place_tablespaces = on;\n{tablespaces}RESET allow_in_place_tablespaces;\n"));}
        text.push_str(&collations);text.push_str(&types);text.push_str(&foreign_servers);
}
    // A data-only dump writes none of these objects, so they must not block it either.
    let text_search=if args.data_only {String::new()} else {super::dump_extras::text_search(s,&mut blockers)?};
    if !args.data_only {text.push_str(&text_search);}
    // A string body may name what a later statement creates, so it is not checked on reload.
    if !args.data_only && !routines.is_empty() {text.push_str("SET check_function_bodies = false;\n");}
    let sequences=read_sequences(s,&relations)?;
    // Identity sequences are created by ADD ... AS IDENTITY; all others precede the tables whose
    // defaults call them.
    if !args.data_only {for q in &sequences {
        if q.owner.as_ref().is_some_and(|o|o.identity) {continue;}
        text.push_str(&format!("CREATE SEQUENCE {} AS {} {};\n",q.qualified,q.data_type,q.options));
    }}
    // Defaults that name a table, an index or an identity sequence must follow whatever creates
    // it. So must generated columns, which cannot be moved to the end without changing column order.
    let dependencies=text_rows(s,"SELECT d.objid, d.refobjid, d.refobjsubid, a.adrelid, a.adnum FROM pg_depend d JOIN pg_attrdef a ON a.oid=d.objid WHERE d.classid=2604 AND d.refclassid=1259")?;
    // Per column default: the other columns of its table that it reads.
    let mut column_reads=std::collections::HashMap::<String,Vec<i32>>::new();
    let mut relation_needs=std::collections::HashMap::<String,Vec<String>>::new();
    // Defaults that name an index, which only exists after the data is loaded.
    let mut index_needs=std::collections::HashSet::<String>::new();
    for row in &dependencies {
        let referenced=required(row,1)?;
        let column=required(row,2)?;
        let kind=relations.iter().find(|r|r.first().and_then(|v|v.as_deref())==Some(referenced)).map(|r|required(r,3)).transpose()?;
        // A default also depends on its own column; only a whole-relation reference names a table.
        if sequences.iter().any(|q|q.oid==referenced && q.owner.as_ref().is_some_and(|o|o.identity)) || (column=="0" && matches!(kind,Some("r"|"i"))) {
            relation_needs.entry(required(row,0)?.to_owned()).or_default().push(referenced.to_owned());
        }
        if kind==Some("i") {index_needs.insert(required(row,0)?.to_owned());}
        if referenced==required(row,3)? && column!="0" && column!=required(row,4)? {
            column_reads.entry(required(row,0)?.to_owned()).or_default().push(column.parse().map_err(|_|CliError::internal("invalid column number"))?);
        }
    }
    // A table's row type, and the array of it, exist once the table does.
    let row_types=text_rows(s,"SELECT t.oid, c.oid FROM pg_type t LEFT JOIN pg_type e ON e.oid=t.typelem JOIN pg_class c ON c.reltype=COALESCE(e.oid,t.oid) WHERE c.oid>=16384 AND c.relkind='r'")?
        .iter().map(|r|Ok((required(r,0)?.to_owned(),required(r,1)?.to_owned()))).collect::<CliResult<std::collections::HashMap<_,_>>>()?;
    // Per column default: the tables whose row types its expression uses.
    let mut type_needs=std::collections::HashMap::<String,Vec<String>>::new();
    for row in text_rows(s,"SELECT objid, refobjid FROM pg_depend WHERE classid=2604 AND refclassid=1247")? {
        if let Some(table)=row_types.get(required(&row,1)?) {
            type_needs.entry(required(&row,0)?.to_owned()).or_default().push(table.clone());
        }
    }
    // Per column default: the routines it calls, which are defined after some tables.
    let mut routine_needs=std::collections::HashMap::<String,Vec<String>>::new();
    for row in text_rows(s,"SELECT objid, refobjid FROM pg_depend WHERE classid=2604 AND refclassid=1255")? {
        let routine=required(&row,1)?;
        if routines.iter().any(|r|r.oid==routine) {routine_needs.entry(required(&row,0)?.to_owned()).or_default().push(routine.to_owned());}
    }
    for row in text_rows(s,"SELECT objid, refclassid, refobjid FROM pg_depend WHERE classid=1255")? {
        let (routine,class,referenced)=(required(&row,0)?,required(&row,1)?,required(&row,2)?);
        let is_routine=class=="1255" && referenced!=routine && routines.iter().any(|r|r.oid==referenced);
        let Some(entry)=routines.iter_mut().find(|r|r.oid==routine) else {continue;};
        if is_routine {entry.needs.push(referenced.to_owned());}
        else if class=="1247" {entry.needs_complete.extend(row_types.get(referenced).cloned());}
        else if class=="1259" {
            if sequences.iter().any(|q|q.oid==referenced && q.owner.as_ref().is_some_and(|o|o.identity)) {entry.needs.push(referenced.to_owned());}
            else if relations.iter().any(|r|r.first().and_then(|v|v.as_deref())==Some(referenced) && r.get(3).and_then(|v|v.as_deref())==Some("r")) {entry.needs_complete.push(referenced.to_owned());}
        }
    }
    // Each table that inherits from others (and is not a partition), with its parents in order.
    let mut inherits=std::collections::HashMap::<String,Vec<(String,String)>>::new();
    for row in text_rows(s,"SELECT i.inhrelid, i.inhparent FROM pg_inherits i JOIN pg_class c ON c.oid=i.inhrelid WHERE NOT c.relispartition AND c.relkind='r' ORDER BY i.inhrelid, i.inhseqno")? {
        let parent=required(&row,1)?;
        let Some(parent_row)=relations.iter().find(|r|r.first().and_then(|v|v.as_deref())==Some(parent)) else {return Err(CliError::internal("parent table is not listed"));};
        let parent_name=qualified_name(required(parent_row,1)?,required(parent_row,2)?)?;
        inherits.entry(required(&row,0)?.to_owned()).or_default().push((parent.to_owned(),parent_name));
    }
    // Each partition's parent, and the bound that its `PARTITION OF` clause states.
    let mut partition_of=std::collections::HashMap::<String,(String,String)>::new();
    for row in text_rows(s,"SELECT i.inhrelid, i.inhparent, pg_get_expr(c.relpartbound, c.oid) FROM pg_inherits i JOIN pg_class c ON c.oid=i.inhrelid WHERE c.relispartition AND c.relkind IN ('r','p')")? {
        let parent=required(&row,1)?;
        let Some(parent_row)=relations.iter().find(|r|r.first().and_then(|v|v.as_deref())==Some(parent)) else {return Err(CliError::internal("partition parent is not listed"));};
        let parent_name=qualified_name(required(parent_row,1)?,required(parent_row,2)?)?;
        partition_of.insert(required(&row,0)?.to_owned(),(parent.to_owned(),format!("PARTITION OF {parent_name} {}",required(&row,2)?)));
    }
    // The columns that have a default, by table OID and column name.
    let defaulted:std::collections::HashSet<(String,String)>=text_rows(s,"SELECT d.adrelid, a.attname FROM pg_attrdef d JOIN pg_attribute a ON a.attrelid=d.adrelid AND a.attnum=d.adnum")?
        .iter().map(|r|Ok((required(r,0)?.to_owned(),required(r,1)?.to_owned()))).collect::<CliResult<_>>()?;
    // The default that each column of a table has, by table OID and column name.
    let default_exprs:std::collections::HashMap<(String,String),String>=text_rows(s,"SELECT d.adrelid, a.attname, pg_get_expr(d.adbin, d.adrelid) FROM pg_attrdef d JOIN pg_attribute a ON a.attrelid=d.adrelid AND a.attnum=d.adnum")?
        .iter().map(|r|Ok(((required(r,0)?.to_owned(),required(r,1)?.to_owned()),required(r,2)?.to_owned()))).collect::<CliResult<_>>()?;
    let mut delayed_defaults=Vec::new();let mut index_defaults=Vec::new();
    let mut table_ddl=Vec::new();let mut owned=Vec::new();let mut tables=Vec::new();let mut constraints=Vec::new();let mut foreign_keys=Vec::new();let mut indexes=Vec::new();
    for r in &relations {
        let kind=required(r,3)?;
        if !matches!(kind,"r"|"p") {continue;}
        let oid=required(r,0)?.parse::<u32>().map_err(|_|CliError::internal("invalid relation oid"))?;
        let schema=required(r,1)?.to_owned();let name=required(r,2)?.to_owned();
        let qualified=format!("{}.{}",quote_ident(&schema)?,quote_ident(&name)?);
        let constraint_rows=text_rows(s,&format!("SELECT conname, pg_get_constraintdef(oid), condeferrable, condeferred, convalidated, contype, conenforced, conislocal, coninhcount FROM pg_constraint WHERE conrelid={oid} ORDER BY oid"))?;
        let columns=text_rows(s,&format!("SELECT a.attname, format_type(a.atttypid,a.atttypmod), a.attnotnull, pg_get_expr(d.adbin,d.adrelid), a.attidentity, a.attgenerated, d.oid, a.attnum, a.atttypid, a.attislocal FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum WHERE a.attrelid={oid} AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum"))?;
        let collated=super::dump_extras::column_collations(s,oid)?;
        let mut ddl_columns=Vec::new();let mut names=Vec::new();let mut identity_always=Vec::new();
        let typed=match required(r,12)? {"0"=>None,of=>Some(text_rows(s,&format!("SELECT format_type({of}::pg_catalog.oid, NULL)"))?.into_iter().next().and_then(|r|r.into_iter().next().flatten())
            .ok_or_else(||CliError::internal("typed table without a type"))?)};
        // PARTITION OF gives a partition its parent's column order and generation expressions. One that has
        // other ones is created on its own and attached.
        let reordered=match partition_of.get(&oid.to_string()) {
            Some((parent,_))=>{
                let above=text_rows(s,&format!("SELECT a.attname, a.attgenerated, pg_get_expr(d.adbin, d.adrelid) FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum WHERE a.attrelid={parent} AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum"))?;
                // The kind and the expression of a generated column; a plain one has neither.
                let generation=|row:&[Option<String>],kind:usize,expression:usize|{
                    let kind=row.get(kind).cloned().flatten().unwrap_or_default();
                    let expression=if kind.is_empty() {None} else {row.get(expression).cloned().flatten()};
                    (kind,expression)
                };
                above.iter().map(|r|r.first()).ne(columns.iter().map(|c|c.first()))
                    || above.iter().zip(&columns).any(|(p,c)|generation(p,1,2)!=generation(c,5,3))
            }
            None=>false,
        };
        // The NOT NULL constraints that CREATE TABLE states with its columns.
        let mut declared_not_null=std::collections::HashSet::<String>::new();
        let mut column_types=std::collections::HashMap::<i32,String>::new();
        for col in &columns {
            if let Some(table)=row_types.get(required(col,8)?) {
                column_types.insert(required(col,7)?.parse().map_err(|_|CliError::internal("invalid column number"))?,table.clone());
            }
        }
        for col in columns {
            let name=required(&col,0)?.to_owned();
            // An inherited column is declared by its parent; only the local ones are in CREATE TABLE.
            let attislocal=required(&col,9)?=="t";
            // Parents with different defaults for a column make CREATE TABLE refuse to inherit it, so a
            // column that the child does not declare is declared with a default of its own.
            let conflicting=typed.is_none() && !reordered && {
                let defaults:std::collections::HashSet<&String>=inherits.get(&oid.to_string()).into_iter().flatten()
                    .filter_map(|(parent,_)|default_exprs.get(&(parent.clone(),name.clone()))).collect();
                defaults.len()>1
            };
            let local=(attislocal || reordered || conflicting) && typed.is_none();
            let identity=match required(&col,4)? {_ if !attislocal=>None,"a"=>Some("ALWAYS"),"d"=>Some("BY DEFAULT"),_=>None};
            let generated=match required(&col,5)? {"s"=>Some("STORED"),"v"=>Some("VIRTUAL"),_=>None};
            let mut def=format!("{} {}",quote_ident(&name)?,required(&col,1)?);
            if let Some(collation)=collated.get(&name) {def.push_str(&format!(" COLLATE {collation}"));}
            let expression=col.get(3).and_then(|v|v.as_deref());
            let default_oid=col.get(6).and_then(|v|v.as_deref());
            let needs=default_oid.and_then(|oid|relation_needs.get(oid));
            if let Some(kind)=generated {
                let expression=expression.ok_or_else(||CliError::internal("generated column without an expression"))?;
                def.push_str(&format!(" GENERATED ALWAYS AS ({expression}) {kind}"));
            } else if let Some(default)=expression {
                if needs.is_some() || default_oid.is_some_and(|oid|type_needs.contains_key(oid) || routine_needs.contains_key(oid)) {
                    let delayed=if default_oid.is_some_and(|oid|index_needs.contains(oid)) {&mut index_defaults} else {&mut delayed_defaults};
                    delayed.push(format!("ALTER TABLE {qualified} ALTER COLUMN {} SET DEFAULT {default};\n",quote_ident(&name)?));
                } else {def.push_str(" DEFAULT ");def.push_str(default);}
            } else if conflicting {
                def.push_str(" DEFAULT NULL");
            }
            // An inherited column takes its default from its parents when the child is created, which
            // misses a parent default set later and a child default that differs. So each one is stated.
            // A local column that declares no default still takes its parents' default when the child is created.
            if generated.is_none() {
                let parents=inherits.get(&oid.to_string()).into_iter().flatten().map(|(parent,_)|parent.as_str())
                    .chain(partition_of.get(&oid.to_string()).map(|(parent,_)|parent.as_str()));
                let parent_has_default=parents.into_iter().any(|parent|defaulted.contains(&(parent.to_owned(),name.clone())));
                match expression {
                    Some(default) if !local=>delayed_defaults.push(format!("ALTER TABLE {qualified} ALTER COLUMN {} SET DEFAULT {default};\n",quote_ident(&name)?)),
                    None if parent_has_default=>delayed_defaults.push(format!("ALTER TABLE {qualified} ALTER COLUMN {} DROP DEFAULT;\n",quote_ident(&name)?)),
                    _=>{}
                }
            }
            let mut identity_ddl=None;
            // A partition inherits its identity from the parent and has no DDL for it, but its rows still
            // need OVERRIDING SYSTEM VALUE to be loaded with the saved values.
            if required(&col,4)?=="a" {identity_always.push(name.clone());}
            if let Some(kind)=identity {
                let sequence=sequences.iter().find(|q|q.owner.as_ref().is_some_and(|o|o.identity && o.table_oid==oid.to_string() && o.column==name))
                    .ok_or_else(||CliError::internal("identity column without a sequence"))?;
                identity_ddl=Some((sequence.oid.clone(),format!("ALTER TABLE {qualified} ALTER COLUMN {} ADD GENERATED {kind} AS IDENTITY (SEQUENCE NAME {} {});\n",quote_ident(&name)?,sequence.qualified,sequence.options)));
            }
            if local && required(&col,2)?=="t" {declared_not_null.insert(format!("NOT NULL {}",quote_ident(&name)?));}
            if required(&col,2)?=="t" {
                let expected=format!("NOT NULL {}",quote_ident(&name)?);
                let mut named=None;
                for c in &constraint_rows {if required(c,5)?=="n" && required(c,1)?==expected {named=Some(required(c,0)?);break;}}
                if let Some(constraint)=named {def.push_str(&format!(" CONSTRAINT {} NOT NULL",quote_ident(constraint)?));}
                else {def.push_str(" NOT NULL");}
            }
            if generated.is_none() {names.push(name);}
            let attnum=required(&col,7)?.parse().map_err(|_|CliError::internal("invalid column number"))?;
            let (mut needs,reads)=match default_oid.filter(|_|generated.is_some()) {
                Some(oid)=>(needs.cloned().unwrap_or_default(),column_reads.get(oid).cloned().unwrap_or_default()),
                None=>Default::default(),
            };
            if generated.is_some() {needs.extend(default_oid.and_then(|oid|routine_needs.get(oid)).into_iter().flatten().cloned());}
            let row_type=column_types.get(&attnum).cloned();
            needs.extend(row_type.clone());
            // A generation expression may build, or take apart, the values of its own column and
            // of those it reads. A table's own row type cannot be complete before the column is.
            let mut needs_complete=Vec::new();
            if let Some(default)=default_oid.filter(|_|generated.is_some()) {
                let own=oid.to_string();
                let used=type_needs.get(default).into_iter().flatten()
                    .chain(std::iter::once(&attnum).chain(&reads).filter_map(|n|column_types.get(n)));
                for table in used {
                    if *table==own {needs.push(table.clone());} else {needs_complete.push(table.clone());}
                }
            }
            if local {ddl_columns.push(ColumnDdl {def,attnum,needs,needs_complete,row_type,reads,identity:identity_ddl.filter(|_|!args.data_only)});}
        }
        // Column statistics, storage and privileges are written only by a full dump.
        if !args.data_only {delayed_defaults.extend(super::dump_extras::column_settings(s,oid,&qualified,&mut blockers)?);}
        let zero_columns=ddl_columns.is_empty();
        let parents=inherits.get(&oid.to_string()).cloned().unwrap_or_default();
        let mut clauses=String::new();
        if !parents.is_empty() {
            clauses.push_str(&format!(" INHERITS ({})", parents.iter().map(|(_,name)|name.as_str()).collect::<Vec<_>>().join(", ")));
        }
        if kind=="p" {
            let key=text_rows(s,&format!("SELECT pg_get_partkeydef({oid}::pg_catalog.oid)"))?.into_iter().next().and_then(|r|r.into_iter().next().flatten())
                .ok_or_else(||CliError::internal("partitioned table without a partition key"))?;
            clauses.push_str(&format!(" PARTITION BY {key}"));
        }
        clauses.push_str(&reloptions_clause(s,oid)?);
        let tablespace=required(r,11)?;
        if tablespace!="0" {clauses.push_str(&format!(" TABLESPACE {}",tablespace_names.get(tablespace).ok_or_else(||CliError::internal("table in an unlisted tablespace"))?));}
        // A partition has no columns of its own: CREATE TABLE ... PARTITION OF gives it its parent's.
        let (ddl_columns,needs,partition_of)=match partition_of.get(&oid.to_string()) {
            Some((parent,clause)) if reordered=>{
                let above=relations.iter().find(|r|r.first().and_then(|v|v.as_deref())==Some(parent.as_str())).ok_or_else(||CliError::internal("partition parent is not listed"))?;
                let parent_name=qualified_name(required(above,1)?,required(above,2)?)?;
                let bound=clause.strip_prefix(&format!("PARTITION OF {parent_name} ")).ok_or_else(||CliError::internal("partition clause without its parent"))?;
                delayed_defaults.push(format!("ALTER TABLE ONLY {parent_name} ATTACH PARTITION {qualified} {bound};\n"));
                (ddl_columns,vec![parent.clone()],None)
            }
            Some((parent,clause))=>{declared_not_null.clear();(Vec::new(),vec![parent.clone()],Some(clause.clone()))}
            None if typed.is_some()=>(Vec::new(),Vec::new(),typed.map(|of|format!("OF {of}"))),
            None=>(ddl_columns,parents.iter().map(|(parent,_)|parent.clone()).collect(),None),
        };
        if !args.data_only {
            table_ddl.push(TableDdl {oid:oid.to_string(),qualified:qualified.clone(),columns:ddl_columns,clauses,needs,partition_of});
            for q in &sequences {
                if let Some(owner)=q.owner.as_ref().filter(|o|!o.identity && o.table_oid==oid.to_string()) {
                    owned.push(format!("ALTER SEQUENCE {} OWNED BY {qualified}.{};\n",q.qualified,quote_ident(&owner.column)?));
                }
            }
        }
        // Deferrable and NOT VALID constraints: pg_get_constraintdef spells out the timing and the
        // validation state, and NOT ENFORCED, so the ADD CONSTRAINT below restores all three.
        for c in constraint_rows {
            // An inherited copy (on a partition, say) comes with the constraint of its parent.
            if required(&c,7)?=="f" {continue;}
            let contype=required(&c,5)?;
            if contype=="n" {
                // A constraint of the table's own on a column that another statement declares.
                let def=required(&c,1)?;
                let stated=declared_not_null.contains(def.strip_suffix(" NO INHERIT").unwrap_or(def));
                if !stated && required(&c,8)?=="0" && !args.data_only {
                    delayed_defaults.push(format!("ALTER TABLE {qualified} ADD CONSTRAINT {} {def};\n",quote_ident(required(&c,0)?)?));
                }
                continue;
            }
            // A reload checks the rows again, before sequences have their positions back, and a
            // volatile function need not answer as it did when the row was accepted.
            if contype=="c" && !args.schema_only {
                if let Some(function)=called_names(required(&c,1)?).into_iter().find(|n|volatile.contains(n)) {
                    if text_rows(s,&format!("SELECT 1 FROM ONLY {qualified} LIMIT 1"))?.len()==1 {
                        blockers.push(format!("{qualified} (table): constraint {} calls volatile function {function}, so its rows may not reload",quote_ident(required(&c,0)?)?));continue;
                    }
                }
            }
            let ddl=format!("ALTER TABLE {qualified} ADD CONSTRAINT {} {};\n",quote_ident(required(&c,0)?)?,required(&c,1)?);
            match contype {
                "f"=>foreign_keys.push(ddl),
                "c"=>constraints.push((false,ddl)),
                "p"|"u"=>constraints.push((true,ddl)),
                _=>blockers.push(format!("{qualified} (table): constraint {} has an unsupported type",quote_ident(required(&c,0)?)?)),
            }
        }
        for i in text_rows(s,&format!("SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i LEFT JOIN pg_constraint c ON c.conindid=i.indexrelid AND c.contype IN ('p','u','x') WHERE i.indrelid={oid} AND c.oid IS NULL ORDER BY i.indexrelid"))? {indexes.push(format!("{};\n",required(&i,0)?));}
        // A table with no columns at all is loaded as DEFAULT VALUES rows; one whose columns are all
        // generated has no way to receive its rows yet.
        if names.is_empty() && !zero_columns {
            blockers.push(format!("{qualified} (table): table with only generated columns"));continue;
        }
        // A partitioned table holds no rows of its own; its partitions are dumped instead.
        if kind=="r" {tables.push(super::dump_data::TableRef {schema,name,columns:names,identity_always});}
    }
    // A partition's index joins its parent's index once both exist. A constraint that creates an index
    // attaches it itself. A foreign key only names one, so it does not count here or above.
    let constraint_indexes:std::collections::HashSet<String>=text_rows(s,"SELECT conindid FROM pg_constraint WHERE contype IN ('p','u','x')")?.iter().map(|r|required(r,0).map(str::to_owned)).collect::<CliResult<_>>()?;
    for row in text_rows(s,"SELECT i.inhparent, i.inhrelid FROM pg_inherits i JOIN pg_class c ON c.oid=i.inhrelid WHERE c.relkind IN ('i','I') ORDER BY i.inhrelid")? {
        if constraint_indexes.contains(required(&row,0)?) {continue;}
        let name=|oid:&str|->CliResult<String>{
            let Some(r)=relations.iter().find(|r|r.first().and_then(|v|v.as_deref())==Some(oid)) else {return Err(CliError::internal("partition index is not listed"));};
            qualified_name(required(r,1)?,required(r,2)?)
        };
        indexes.push(format!("ALTER INDEX {} ATTACH PARTITION {};\n",name(required(&row,0)?)?,name(required(&row,1)?)?));
    }
    let statistics=if args.data_only {Vec::new()} else {super::dump_extras::extended_statistics(s,&mut blockers)?};
    let index_settings=super::dump_extras::index_settings(s)?;
    if args.data_only {routines.clear();}
    let views=super::dump_objects::views(s,&relations,&access.view_owners,&mut blockers)?;
    // Indexes and materialized views take their tablespace after they are created.
    let mut moves=String::new();
    if !args.data_only {for r in &relations {
        let kind=required(r,3)?;
        let tablespace=required(r,11)?;
        if !matches!(kind,"i"|"m"|"S") || tablespace=="0" {continue;}
        // The engine cannot move a sequence (ALTER SEQUENCE ... SET TABLESPACE), so such a dump is refused.
        if kind=="S" {blockers.push(format!("{} (sequence): tablespace",qualified_name(required(r,1)?,required(r,2)?)?));continue;}
        let keyword=match kind {"m"=>"MATERIALIZED VIEW",_=>"INDEX"};
        let target=tablespace_names.get(tablespace).ok_or_else(||CliError::internal("relation in an unlisted tablespace"))?;
        moves.push_str(&format!("ALTER {keyword} {} SET TABLESPACE {target};\n",qualified_name(required(r,1)?,required(r,2)?)?));
    }}
    let view_defaults=if args.data_only {String::new()} else {view_column_defaults(s,&relations)?};
    // The operators are created after the tables, so a column expression that uses a user-defined operator cannot
    // be created before it. The dump refuses that, rather than write a table that the restore rejects.
    if !args.data_only {for r in text_rows(s,"SELECT n.nspname, c.relname, o.oprname FROM pg_depend d JOIN pg_attrdef a ON a.oid=d.objid JOIN pg_class c ON c.oid=a.adrelid JOIN pg_namespace n ON n.oid=c.relnamespace JOIN pg_operator o ON o.oid=d.refobjid WHERE d.classid=2604 AND d.refclassid=2617 AND o.oid>=16384 ORDER BY 1, 2, 3")? {
        blockers.push(format!("{} (table): an expression uses the user-defined operator {}",qualified_name(required(&r,0)?,required(&r,1)?)?,required(&r,2)?));
    }}
    // A routine that calls a user aggregate or operator is written after them: PostgreSQL records the call as a
    // dependency, and a SQL-standard body is checked when it is created.
    let deferred=deferred_routines(s,&routines,args.data_only,&mut blockers)?;
    let (early,late):(Vec<RoutineDdl>,Vec<RoutineDdl>)=routines.into_iter().partition(|r|!deferred.contains(&r.oid));
    blockers.extend(schedule_tables(&table_ddl,&early,&mut text));
    // The owners of the routines come before any constraint that may call one of them.
    if !args.data_only {text.push_str(&super::dump_extras::routine_owners(s,&deferred,false)?.concat());}
    let aggregates=super::dump_extras::aggregates(s,&mut blockers)?;
    let operators=super::dump_extras::operators(s,&mut blockers)?;
    if !args.data_only {text.push_str(&operators);text.push_str(&super::dump_extras::casts(s)?);text.push_str(&aggregates);blockers.extend(write_late_routines(late,&mut text));text.push_str(&super::dump_extras::routine_owners(s,&deferred,true)?.concat());text.push_str(&routine_privileges.concat());}
    if !blockers.is_empty() {
        let mut seen=std::collections::HashSet::new();
        blockers.retain(|b|seen.insert(b.clone()));
        return Err(refuse(&blockers));
    }
    // Index builds and refreshes run as the owner, so owners are set before any of them. An owned
    // sequence follows its table, so the tables change owner after OWNED BY. Schema, table,
    // sequence, and table-column privileges are restored before any index build runs under its
    // owner (while view privileges wait until after views are created).
    if !args.data_only {for ddl in owned.into_iter().chain(delayed_defaults).chain(access.owners).chain(early_privileges) {text.push_str(&ddl);}}
    let mut rows=0;
    // Rows that name an index or an index-backed constraint only load once it exists, so such a dump
    // builds them all before its rows. A row type may hold such a name in any of its fields.
    let mut indexes_first=false;
    if !args.data_only && !args.schema_only && !table_ddl.is_empty() {
        let oids=table_ddl.iter().map(|t|t.oid.as_str()).collect::<Vec<_>>().join(", ");
        indexes_first = !text_rows(s,&format!("SELECT 1 FROM pg_attribute a JOIN pg_type t ON t.oid=a.atttypid LEFT JOIN pg_type e ON e.oid=t.typelem WHERE a.attrelid IN ({oids}) AND a.attnum>0 AND NOT a.attisdropped AND (t.oid=2205 OR e.oid=2205 OR t.typtype='c' OR e.typtype='c') LIMIT 1"))?.is_empty();
    }
    let mut after_rows=Vec::new();
    for (builds_index,ddl) in constraints.into_iter().chain(indexes.into_iter().map(|ddl|(true,ddl))) {
        if indexes_first && builds_index {text.push_str(&ddl);} else {after_rows.push(ddl);}
    }
    // Rows may name, in a reg* value, a relation that no schema dependency mentions.
    let omitted=if args.data_only || args.schema_only {Vec::new()} else {omitted_relations(s,&relations)?};
    if !args.schema_only {let mut data=Vec::new();let total=tables.len();for (done,table) in tables.iter().enumerate() {ctx.progress(|| format!("dumping data: table {} of {total}", done + 1));rows+=super::dump_data::dump_table_data(s,table,args.copy,&omitted,&mut blockers,&mut data)?;}
        if !blockers.is_empty() {
            let mut seen=std::collections::HashSet::new();
            blockers.retain(|b|seen.insert(b.clone()));
            return Err(refuse(&blockers));
        }
        text.push_str(&String::from_utf8(data).map_err(|_|CliError::internal("dump text is not UTF8"))?);
    }
    // Foreign keys go last so forward, self and mutual references find their target unique index. Statistics
    // follow the views, since one may be on a materialized view that must exist first. So do the index settings:
    // a materialized view's indexes are created with it.
    if !args.data_only {for ddl in after_rows.into_iter().chain(foreign_keys).chain(index_defaults).chain([views.definitions, view_defaults, moves]).chain(index_settings).chain(statistics).chain(triggers) {text.push_str(&ddl);}}
    // Positions are restored after everything else, so that nothing moves a restored sequence.
    // By name, so that a restored database, which numbers its objects anew, dumps the same text.
    if !args.schema_only {
        let mut by_name:Vec<&SequenceDef>=sequences.iter().collect();
        by_name.sort_by(|a,b|a.qualified.cmp(&b.qualified));
        for q in by_name {text.push_str(&sequence_position(s,q)?);}
    }
    // Large objects are created by the schema, whatever the mode, and their contents are data. The
    // definitions below name these objects, so a schema-only dump creates them too.
    text.push_str(&large_creates);
    if !args.schema_only {text.push_str(&large_contents);}
    if !args.data_only {for c in super::dump_extras::row_security(s)?.into_iter().chain(relation_privileges).chain(large_definitions).chain(rules).chain(comments) {text.push_str(&c);}}
    // A refresh runs the view's query as its owner, who may read only once the privileges are back.
    // A data-only dump does not refresh, as pg_dump does: the views keep the rows they have.
    if !args.schema_only && !args.data_only {text.push_str(&views.refreshes);}
    // Event triggers come last: one that fires on DDL would refuse the REFRESH statements above.
    if !args.data_only {text.push_str(&super::dump_extras::event_triggers(s)?.concat());}
    Ok((text,tables.len(),rows))
}
