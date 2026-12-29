//! Sequence, table, routine, and trigger schema DDL helpers for `pgarbor dump`.
use super::{
    create_table_statement, qualified_name, quote_ident, quote_literal, relkind_name,
    required, text_rows, CliError, CliResult,
};

/// One sequence of the dump, with its `OWNED BY` column when it has one.
pub(super) struct SequenceDef {
    pub(super) oid: String,
    pub(super) qualified: String,
    /// `AS type` of `CREATE SEQUENCE`; identity sequences take their type from the column.
    pub(super) data_type: String,
    /// Option clauses in pg_dump order, shared by `CREATE SEQUENCE` and `ADD ... AS IDENTITY`.
    pub(super) options: String,
    pub(super) owner: Option<SequenceOwner>,
}
pub(super) struct SequenceOwner {
    pub(super) table_oid: String,
    pub(super) column: String,
    /// Internal dependency: the sequence backs an identity column.
    pub(super) identity: bool,
}

/// The sequences among `relations`, the dump's relation inventory.
pub(super) fn read_sequences(s: &mut pgarbor::Session, relations: &[Vec<Option<String>>]) -> CliResult<Vec<SequenceDef>> {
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
pub(super) fn omitted_relations(s: &mut pgarbor::Session, relations: &[Vec<Option<String>>]) -> CliResult<Vec<super::super::dump_data::Omitted>> {
    let mut omitted=Vec::new();
    for r in text_rows(s,"SELECT c.oid, n.nspname, c.relname, c.relkind, c.reltype, t.typarray FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace LEFT JOIN pg_type t ON t.oid=c.reltype WHERE c.oid>=16384")? {
        let oid=required(&r,0)?;
        if relations.iter().any(|listed|listed.first().and_then(|v|v.as_deref())==Some(oid) && !matches!(listed.get(3).and_then(|v|v.as_deref()),Some("v"|"m"))) {continue;}
        let number=|slot:usize|->CliResult<u32> {r.get(slot).and_then(|v|v.as_deref()).map_or(Ok(0),|v|v.parse().map_err(|_|CliError::internal("invalid catalog oid")))};
        omitted.push(super::super::dump_data::Omitted {
            oid:number(0)?,
            types:[number(4)?,number(5)?],
            what:format!("{} {}",relkind_name(required(&r,3)?),qualified_name(required(&r,1)?,required(&r,2)?)?),
        });
    }
    Ok(omitted)
}

/// `setval` call restoring the position of `sequence`, including `is_called = false` states.
pub(super) fn sequence_position(s: &mut pgarbor::Session, sequence: &SequenceDef) -> CliResult<String> {
    let oid=sequence.oid.parse::<u32>().map_err(|_|CliError::internal("invalid sequence oid"))?;
    let state=text_rows(s,&format!("SELECT last_value, is_called FROM pg_get_sequence_data({oid}::oid::regclass)"))?;
    let row=state.first().ok_or_else(||CliError::internal("missing sequence state"))?;
    let is_called=if required(row,1)?=="t" {"true"} else {"false"};
    Ok(format!("SELECT pg_catalog.setval({}, {}, {is_called});\n",quote_literal(&sequence.qualified)?,required(row,0)?))
}

/// The names that `sql` calls as functions: every word or quoted identifier before a `(`, outside
/// string literals and comments. Keywords and type names are among them.
pub(super) fn called_names(sql: &str) -> Vec<String> {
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
pub(super) struct ColumnDdl {
    pub(super) def: String,
    pub(super) attnum: i32,
    /// Relations that table creation has yet to make: the tables whose row types the column has,
    /// and those the generation expression names.
    pub(super) needs: Vec<String>,
    /// Other tables whose row types the generation expression uses, which needs all their fields.
    pub(super) needs_complete: Vec<String>,
    /// The table whose row type, or array of it, is the column's type.
    pub(super) row_type: Option<String>,
    /// Columns of the same table the generation expression reads.
    pub(super) reads: Vec<i32>,
    /// Oid of the column's identity sequence and the statement that creates it.
    pub(super) identity: Option<(String, String)>,
}
pub(super) struct TableDdl {
    pub(super) oid: String,
    pub(super) qualified: String,
    pub(super) columns: Vec<ColumnDdl>,
    /// What follows the column list: `PARTITION BY`, then the ` WITH (...)` storage parameters.
    pub(super) clauses: String,
    /// Tables that must exist before this one is created.
    pub(super) needs: Vec<String>,
    /// For a partition: `PARTITION OF parent FOR VALUES ...`, which takes the place of the columns.
    pub(super) partition_of: Option<String>,
}

/// Emit table DDL so that everything a column uses exists before it. A table is created
/// whole when possible, since only `CREATE TABLE` accepts a generated column that reads a later
/// one. A table waiting on something that depends on its own existence is created up to such a
/// column and completed with `ADD COLUMN`, which keeps the column order. A row type is complete
/// once its table has every column and the row types of those columns are complete too. Tables for
/// which neither works are returned. Routines are placed among the tables, each as soon as the
/// routines and tables it depends on exist, and those that never can be are returned too.
pub(super) fn schedule_tables(tables: &[TableDdl], routines: &[RoutineDdl], text: &mut String) -> Vec<String> {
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
pub(super) struct RoutineDdl {
    pub(super) oid: String,
    pub(super) qualified: String,
    /// `pg_get_functiondef`, without the terminating semicolon.
    pub(super) def: String,
    /// Routines and identity sequences the definition uses.
    pub(super) needs: Vec<String>,
    /// Tables the definition uses, which needs all their columns.
    pub(super) needs_complete: Vec<String>,
}

/// The user's functions and procedures. Those the dump cannot reproduce are added to `blockers`.
pub(super) fn read_routines(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<RoutineDdl>> {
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
pub(super) fn deferred_routines(s: &mut pgarbor::Session, routines: &[RoutineDdl], data_only: bool, blockers: &mut Vec<String>) -> CliResult<std::collections::HashSet<String>> {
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
pub(super) fn write_late_routines(mut pending: Vec<RoutineDdl>, text: &mut String) -> Vec<String> {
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
pub(super) fn read_triggers(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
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
