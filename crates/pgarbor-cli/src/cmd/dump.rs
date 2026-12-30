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

#[path = "dump_emit.rs"]
mod emit;
#[path = "dump_schema.rs"]
mod schema;
use schema::{
    deferred_routines, omitted_relations, read_routines, read_sequences, read_triggers,
    schedule_tables, sequence_position, write_late_routines, RoutineDdl, SequenceDef,
};

fn build_dump(s: &mut pgarbor::Session, args: &DumpArgs, ctx: &mut Ctx) -> CliResult<(String,usize,u64)> {
    let relations=text_rows(s,"SELECT c.oid, n.nspname, c.relname, c.relkind, c.relrowsecurity, c.relforcerowsecurity, c.relacl, c.relowner, c.relpersistence, c.reloptions, c.relreplident, c.reltablespace, c.reloftype FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname NOT IN ('pg_catalog','information_schema') AND n.nspname NOT LIKE 'pg_toast%' ORDER BY c.oid")?;
    let mut blockers:Vec<String>=Vec::new();
    emit::check_relations(&relations,&mut blockers)?;
    let collations=super::dump_extras::collations(s,&mut blockers)?;
    let (tablespace_names,tablespaces)=emit::read_tablespaces(s,&mut blockers)?;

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
    if !args.data_only {emit::check_excluded_sequences(s,&relations,&mut blockers)?;}
    let volatile: std::collections::HashSet<String> = text_rows(s,"SELECT proname FROM pg_proc WHERE provolatile = 'v'")?
        .into_iter().filter_map(|r|r.into_iter().next().flatten()).collect();
    emit::check_unsupported_objects(s,args.data_only,&mut blockers)?;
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
    let deps=emit::read_table_deps(s,&relations,&sequences,&mut routines)?;
    let build_ctx=emit::TableBuildCtx {args,relations:&relations,tablespace_names:&tablespace_names,sequences:&sequences,deps:&deps,volatile:&volatile};
    let emit::TableArtifacts {delayed_defaults,index_defaults,table_ddl,owned,tables,constraints,foreign_keys,mut indexes}=emit::build_table_ddl(s,&build_ctx,&mut blockers)?;
    emit::attach_partition_indexes(s,&relations,&mut indexes)?;
    let statistics=if args.data_only {Vec::new()} else {super::dump_extras::extended_statistics(s,&mut blockers)?};
    let index_settings=super::dump_extras::index_settings(s)?;
    if args.data_only {routines.clear();}
    let views=super::dump_objects::views(s,&relations,&access.view_owners,&mut blockers)?;
    let moves=if args.data_only {String::new()} else {emit::tablespace_moves(&relations,&tablespace_names,&mut blockers)?};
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

#[cfg(test)]
mod tests {
    use super::schema::called_names;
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
