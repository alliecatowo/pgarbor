//! Relation validation, dependency analysis, and table/index DDL emission helpers for `pgarbor dump`.
use std::collections::{HashMap, HashSet};

use super::schema::{called_names, ColumnDdl, RoutineDdl, SequenceDef, TableDdl};
use super::{
    qualified_name, quote_ident, relkind_name, reloptions_clause, required, text_rows,
    DATA_READING_BLOCKERS,
};
use crate::cli::DumpArgs;
use crate::ctx::{CliError, CliResult};

pub(super) struct TableDeps {
    pub(super) column_reads: HashMap<String, Vec<i32>>,
    pub(super) relation_needs: HashMap<String, Vec<String>>,
    pub(super) index_needs: HashSet<String>,
    pub(super) row_types: HashMap<String, String>,
    pub(super) type_needs: HashMap<String, Vec<String>>,
    pub(super) routine_needs: HashMap<String, Vec<String>>,
    pub(super) inherits: HashMap<String, Vec<(String, String)>>,
    pub(super) partition_of: HashMap<String, (String, String)>,
    pub(super) defaulted: HashSet<(String, String)>,
    pub(super) default_exprs: HashMap<(String, String), String>,
}

pub(super) struct TableArtifacts {
    pub(super) delayed_defaults: Vec<String>,
    pub(super) index_defaults: Vec<String>,
    pub(super) table_ddl: Vec<TableDdl>,
    pub(super) owned: Vec<String>,
    pub(super) tables: Vec<super::super::dump_data::TableRef>,
    pub(super) constraints: Vec<(bool, String)>,
    pub(super) foreign_keys: Vec<String>,
    pub(super) indexes: Vec<String>,
}

pub(super) struct TableBuildCtx<'a> {
    pub(super) args: &'a DumpArgs,
    pub(super) relations: &'a [Vec<Option<String>>],
    pub(super) tablespace_names: &'a HashMap<String, String>,
    pub(super) sequences: &'a [SequenceDef],
    pub(super) deps: &'a TableDeps,
    pub(super) volatile: &'a HashSet<String>,
}

pub(super) fn check_relations(relations: &[Vec<Option<String>>], blockers: &mut Vec<String>) -> CliResult<()> {
    for r in relations {
        let kind=required(r,3)?;let object=qualified_name(required(r,1)?,required(r,2)?)?;let what=relkind_name(kind);
        // A composite type's relation is dumped as its type.
        if kind=="c" {continue;}
        if !matches!(kind,"r"|"i"|"S"|"v"|"m"|"p"|"I") {blockers.push(format!("{object} ({what})"));continue;}
        // Indexes print reloptions inside pg_get_indexdef(); views and matviews emit WITH (...) via reloptions_clause().
        if required(r,8)?!="p" || (!matches!(kind,"r"|"p"|"i"|"I"|"v"|"m") && r.get(9).is_some_and(Option::is_some)) || required(r,10)?!=if matches!(kind,"r"|"m"|"p") {"d"} else {"n"} {blockers.push(format!("{object} ({what}): custom ownership, persistence, options or replica identity"));}
    }
    Ok(())
}

pub(super) fn read_tablespaces(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<(HashMap<String, String>, String)> {
    // Tablespaces are in-place (a PGArbor database is one file), so each is recreated with LOCATION ''.
    let tablespace_names:HashMap<String,String>=text_rows(s,"SELECT oid, spcname FROM pg_tablespace")?
        .iter().map(|r|Ok((required(r,0)?.to_owned(),quote_ident(required(r,1)?)?))).collect::<CliResult<_>>()?;
    let mut tablespaces=String::new();
    for r in text_rows(s,"SELECT spcname, spcowner, spcacl IS NOT NULL, spcoptions IS NOT NULL FROM pg_tablespace WHERE oid >= 16384 ORDER BY oid")? {
        if required(&r,1)?!="10" || required(&r,2)?=="t" || required(&r,3)?=="t" {blockers.push(format!("{} (tablespace): custom owner, privileges or options",quote_ident(required(&r,0)?)?));continue;}
        tablespaces.push_str(&format!("CREATE TABLESPACE {} LOCATION '';\n",quote_ident(required(&r,0)?)?));
    }
    Ok((tablespace_names, tablespaces))
}

pub(super) fn check_excluded_sequences(s: &mut pgarbor::Session, relations: &[Vec<Option<String>>], blockers: &mut Vec<String>) -> CliResult<()> {
    // A sequence outside the inventory is not created, so nothing that names it can be reloaded.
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
    Ok(())
}

pub(super) fn check_unsupported_objects(s: &mut pgarbor::Session, data_only: bool, blockers: &mut Vec<String>) -> CliResult<()> {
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
        if data_only && !DATA_READING_BLOCKERS.contains(&what) {continue;}
        if !text_rows(s,sql)?.is_empty() {blockers.push(what.to_owned());}
    }
    Ok(())
}

pub(super) fn read_table_deps(
    s: &mut pgarbor::Session,
    relations: &[Vec<Option<String>>],
    sequences: &[SequenceDef],
    routines: &mut [RoutineDdl],
) -> CliResult<TableDeps> {
    // Defaults that name a table, an index or an identity sequence must follow whatever creates
    // it. So must generated columns, which cannot be moved to the end without changing column order.
    let dependencies=text_rows(s,"SELECT d.objid, d.refobjid, d.refobjsubid, a.adrelid, a.adnum FROM pg_depend d JOIN pg_attrdef a ON a.oid=d.objid WHERE d.classid=2604 AND d.refclassid=1259")?;
    // Per column default: the other columns of its table that it reads.
    let mut column_reads=HashMap::<String,Vec<i32>>::new();
    let mut relation_needs=HashMap::<String,Vec<String>>::new();
    // Defaults that name an index, which only exists after the data is loaded.
    let mut index_needs=HashSet::<String>::new();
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
        .iter().map(|r|Ok((required(r,0)?.to_owned(),required(r,1)?.to_owned()))).collect::<CliResult<HashMap<_,_>>>()?;
    // Per column default: the tables whose row types its expression uses.
    let mut type_needs=HashMap::<String,Vec<String>>::new();
    for row in text_rows(s,"SELECT objid, refobjid FROM pg_depend WHERE classid=2604 AND refclassid=1247")? {
        if let Some(table)=row_types.get(required(&row,1)?) {
            type_needs.entry(required(&row,0)?.to_owned()).or_default().push(table.clone());
        }
    }
    // Per column default: the routines it calls, which are defined after some tables.
    let mut routine_needs=HashMap::<String,Vec<String>>::new();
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
    let mut inherits=HashMap::<String,Vec<(String,String)>>::new();
    for row in text_rows(s,"SELECT i.inhrelid, i.inhparent FROM pg_inherits i JOIN pg_class c ON c.oid=i.inhrelid WHERE NOT c.relispartition AND c.relkind='r' ORDER BY i.inhrelid, i.inhseqno")? {
        let parent=required(&row,1)?;
        let Some(parent_row)=relations.iter().find(|r|r.first().and_then(|v|v.as_deref())==Some(parent)) else {return Err(CliError::internal("parent table is not listed"));};
        let parent_name=qualified_name(required(parent_row,1)?,required(parent_row,2)?)?;
        inherits.entry(required(&row,0)?.to_owned()).or_default().push((parent.to_owned(),parent_name));
    }
    // Each partition's parent, and the bound that its `PARTITION OF` clause states.
    let mut partition_of=HashMap::<String,(String,String)>::new();
    for row in text_rows(s,"SELECT i.inhrelid, i.inhparent, pg_get_expr(c.relpartbound, c.oid) FROM pg_inherits i JOIN pg_class c ON c.oid=i.inhrelid WHERE c.relispartition AND c.relkind IN ('r','p')")? {
        let parent=required(&row,1)?;
        let Some(parent_row)=relations.iter().find(|r|r.first().and_then(|v|v.as_deref())==Some(parent)) else {return Err(CliError::internal("partition parent is not listed"));};
        let parent_name=qualified_name(required(parent_row,1)?,required(parent_row,2)?)?;
        partition_of.insert(required(&row,0)?.to_owned(),(parent.to_owned(),format!("PARTITION OF {parent_name} {}",required(&row,2)?)));
    }
    // The columns that have a default, by table OID and column name.
    let defaulted:HashSet<(String,String)>=text_rows(s,"SELECT d.adrelid, a.attname FROM pg_attrdef d JOIN pg_attribute a ON a.attrelid=d.adrelid AND a.attnum=d.adnum")?
        .iter().map(|r|Ok((required(r,0)?.to_owned(),required(r,1)?.to_owned()))).collect::<CliResult<_>>()?;
    // The default that each column of a table has, by table OID and column name.
    let default_exprs:HashMap<(String,String),String>=text_rows(s,"SELECT d.adrelid, a.attname, pg_get_expr(d.adbin, d.adrelid) FROM pg_attrdef d JOIN pg_attribute a ON a.attrelid=d.adrelid AND a.attnum=d.adnum")?
        .iter().map(|r|Ok(((required(r,0)?.to_owned(),required(r,1)?.to_owned()),required(r,2)?.to_owned()))).collect::<CliResult<_>>()?;
    Ok(TableDeps {
        column_reads,
        relation_needs,
        index_needs,
        row_types,
        type_needs,
        routine_needs,
        inherits,
        partition_of,
        defaulted,
        default_exprs,
    })
}

struct TableColState {
    oid: u32,
    qualified: String,
    typed: bool,
    reordered: bool,
}

struct TableColOut {
    ddl_columns: Vec<ColumnDdl>,
    names: Vec<String>,
    identity_always: Vec<String>,
    declared_not_null: HashSet<String>,
}

fn build_table_columns(
    ctx: &TableBuildCtx<'_>,
    state: &TableColState,
    columns: Vec<Vec<Option<String>>>,
    collated: &HashMap<String, String>,
    constraint_rows: &[Vec<Option<String>>],
    delayed_defaults: &mut Vec<String>,
    index_defaults: &mut Vec<String>,
) -> CliResult<TableColOut> {
    let deps = ctx.deps;
    let oid = state.oid;
    let qualified = &state.qualified;
    let mut ddl_columns = Vec::new();
    let mut names = Vec::new();
    let mut identity_always = Vec::new();
    // The NOT NULL constraints that CREATE TABLE states with its columns.
    let mut declared_not_null = HashSet::<String>::new();
    let mut column_types = HashMap::<i32, String>::new();
    for col in &columns {
        if let Some(table) = deps.row_types.get(required(col, 8)?) {
            column_types.insert(required(col, 7)?.parse().map_err(|_| CliError::internal("invalid column number"))?, table.clone());
        }
    }
    for col in columns {
        let name = required(&col, 0)?.to_owned();
        // An inherited column is declared by its parent; only the local ones are in CREATE TABLE.
        let attislocal = required(&col, 9)? == "t";
        // Parents with different defaults for a column make CREATE TABLE refuse to inherit it, so a
        // column that the child does not declare is declared with a default of its own.
        let conflicting = !state.typed && !state.reordered && {
            let defaults: HashSet<&String> = deps.inherits.get(&oid.to_string()).into_iter().flatten()
                .filter_map(|(parent, _)| deps.default_exprs.get(&(parent.clone(), name.clone()))).collect();
            defaults.len() > 1
        };
        let local = (attislocal || state.reordered || conflicting) && !state.typed;
        let identity = match required(&col, 4)? { _ if !attislocal => None, "a" => Some("ALWAYS"), "d" => Some("BY DEFAULT"), _ => None };
        let generated = match required(&col, 5)? { "s" => Some("STORED"), "v" => Some("VIRTUAL"), _ => None };
        let mut def = format!("{} {}", quote_ident(&name)?, required(&col, 1)?);
        if let Some(collation) = collated.get(&name) { def.push_str(&format!(" COLLATE {collation}")); }
        let expression = col.get(3).and_then(|v| v.as_deref());
        let default_oid = col.get(6).and_then(|v| v.as_deref());
        let needs = default_oid.and_then(|oid| deps.relation_needs.get(oid));
        if let Some(kind) = generated {
            let expression = expression.ok_or_else(|| CliError::internal("generated column without an expression"))?;
            def.push_str(&format!(" GENERATED ALWAYS AS ({expression}) {kind}"));
        } else if let Some(default) = expression {
            if needs.is_some() || default_oid.is_some_and(|oid| deps.type_needs.contains_key(oid) || deps.routine_needs.contains_key(oid)) {
                let delayed = if default_oid.is_some_and(|oid| deps.index_needs.contains(oid)) { &mut *index_defaults } else { &mut *delayed_defaults };
                delayed.push(format!("ALTER TABLE {qualified} ALTER COLUMN {} SET DEFAULT {default};\n", quote_ident(&name)?));
            } else { def.push_str(" DEFAULT "); def.push_str(default); }
        } else if conflicting {
            def.push_str(" DEFAULT NULL");
        }
        // An inherited column takes its default from its parents when the child is created, which
        // misses a parent default set later and a child default that differs. So each one is stated.
        // A local column that declares no default still takes its parents' default when the child is created.
        if generated.is_none() {
            let parents = deps.inherits.get(&oid.to_string()).into_iter().flatten().map(|(parent, _)| parent.as_str())
                .chain(deps.partition_of.get(&oid.to_string()).map(|(parent, _)| parent.as_str()));
            let parent_has_default = parents.into_iter().any(|parent| deps.defaulted.contains(&(parent.to_owned(), name.clone())));
            match expression {
                Some(default) if !local => delayed_defaults.push(format!("ALTER TABLE {qualified} ALTER COLUMN {} SET DEFAULT {default};\n", quote_ident(&name)?)),
                None if parent_has_default => delayed_defaults.push(format!("ALTER TABLE {qualified} ALTER COLUMN {} DROP DEFAULT;\n", quote_ident(&name)?)),
                _ => {}
            }
        }
        let mut identity_ddl = None;
        // A partition inherits its identity from the parent and has no DDL for it, but its rows still
        // need OVERRIDING SYSTEM VALUE to be loaded with the saved values.
        if required(&col, 4)? == "a" { identity_always.push(name.clone()); }
        if let Some(kind) = identity {
            let sequence = ctx.sequences.iter().find(|q| q.owner.as_ref().is_some_and(|o| o.identity && o.table_oid == oid.to_string() && o.column == name))
                .ok_or_else(|| CliError::internal("identity column without a sequence"))?;
            identity_ddl = Some((sequence.oid.clone(), format!("ALTER TABLE {qualified} ALTER COLUMN {} ADD GENERATED {kind} AS IDENTITY (SEQUENCE NAME {} {});\n", quote_ident(&name)?, sequence.qualified, sequence.options)));
        }
        if local && required(&col, 2)? == "t" { declared_not_null.insert(format!("NOT NULL {}", quote_ident(&name)?)); }
        if required(&col, 2)? == "t" {
            let expected = format!("NOT NULL {}", quote_ident(&name)?);
            let mut named = None;
            for c in constraint_rows { if required(c, 5)? == "n" && required(c, 1)? == expected { named = Some(required(c, 0)?); break; } }
            if let Some(constraint) = named { def.push_str(&format!(" CONSTRAINT {} NOT NULL", quote_ident(constraint)?)); }
            else { def.push_str(" NOT NULL"); }
        }
        if generated.is_none() { names.push(name); }
        let attnum = required(&col, 7)?.parse().map_err(|_| CliError::internal("invalid column number"))?;
        let (mut needs, reads) = match default_oid.filter(|_| generated.is_some()) {
            Some(oid) => (needs.cloned().unwrap_or_default(), deps.column_reads.get(oid).cloned().unwrap_or_default()),
            None => Default::default(),
        };
        if generated.is_some() { needs.extend(default_oid.and_then(|oid| deps.routine_needs.get(oid)).into_iter().flatten().cloned()); }
        let row_type = column_types.get(&attnum).cloned();
        needs.extend(row_type.clone());
        // A generation expression may build, or take apart, the values of its own column and
        // of those it reads. A table's own row type cannot be complete before the column is.
        let mut needs_complete = Vec::new();
        if let Some(default) = default_oid.filter(|_| generated.is_some()) {
            let own = oid.to_string();
            let used = deps.type_needs.get(default).into_iter().flatten()
                .chain(std::iter::once(&attnum).chain(&reads).filter_map(|n| column_types.get(n)));
            for table in used {
                if *table == own { needs.push(table.clone()); } else { needs_complete.push(table.clone()); }
            }
        }
        if local { ddl_columns.push(ColumnDdl { def, attnum, needs, needs_complete, row_type, reads, identity: identity_ddl.filter(|_| !ctx.args.data_only) }); }
    }
    Ok(TableColOut { ddl_columns, names, identity_always, declared_not_null })
}

pub(super) fn build_table_ddl(
    s: &mut pgarbor::Session,
    ctx: &TableBuildCtx<'_>,
    blockers: &mut Vec<String>,
) -> CliResult<TableArtifacts> {
    let mut delayed_defaults = Vec::new();
    let mut index_defaults = Vec::new();
    let mut table_ddl = Vec::new();
    let mut owned = Vec::new();
    let mut tables = Vec::new();
    let mut constraints = Vec::new();
    let mut foreign_keys = Vec::new();
    let mut indexes = Vec::new();
    for r in ctx.relations {
        let kind = required(r, 3)?;
        if !matches!(kind, "r" | "p") { continue; }
        let oid = required(r, 0)?.parse::<u32>().map_err(|_| CliError::internal("invalid relation oid"))?;
        let schema = required(r, 1)?.to_owned();
        let name = required(r, 2)?.to_owned();
        let qualified = format!("{}.{}", quote_ident(&schema)?, quote_ident(&name)?);
        let constraint_rows = text_rows(s, &format!("SELECT conname, pg_get_constraintdef(oid), condeferrable, condeferred, convalidated, contype, conenforced, conislocal, coninhcount FROM pg_constraint WHERE conrelid={oid} ORDER BY oid"))?;
        let columns = text_rows(s, &format!("SELECT a.attname, format_type(a.atttypid,a.atttypmod), a.attnotnull, pg_get_expr(d.adbin,d.adrelid), a.attidentity, a.attgenerated, d.oid, a.attnum, a.atttypid, a.attislocal FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum WHERE a.attrelid={oid} AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum"))?;
        let collated = super::super::dump_extras::column_collations(s, oid)?;
        let typed = match required(r, 12)? {
            "0" => None,
            of => Some(text_rows(s, &format!("SELECT format_type({of}::pg_catalog.oid, NULL)"))?.into_iter().next().and_then(|r| r.into_iter().next().flatten())
                .ok_or_else(|| CliError::internal("typed table without a type"))?),
        };
        // PARTITION OF gives a partition its parent's column order and generation expressions. One that has
        // other ones is created on its own and attached.
        let reordered = match ctx.deps.partition_of.get(&oid.to_string()) {
            Some((parent, _)) => {
                let above = text_rows(s, &format!("SELECT a.attname, a.attgenerated, pg_get_expr(d.adbin, d.adrelid) FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum WHERE a.attrelid={parent} AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum"))?;
                // The kind and the expression of a generated column; a plain one has neither.
                let generation = |row: &[Option<String>], kind: usize, expression: usize| {
                    let kind = row.get(kind).cloned().flatten().unwrap_or_default();
                    let expression = if kind.is_empty() { None } else { row.get(expression).cloned().flatten() };
                    (kind, expression)
                };
                above.iter().map(|r| r.first()).ne(columns.iter().map(|c| c.first()))
                    || above.iter().zip(&columns).any(|(p, c)| generation(p, 1, 2) != generation(c, 5, 3))
            }
            None => false,
        };
        let col_state = TableColState { oid, qualified: qualified.clone(), typed: typed.is_some(), reordered };
        let col_out = build_table_columns(ctx, &col_state, columns, &collated, &constraint_rows, &mut delayed_defaults, &mut index_defaults)?;
        let mut declared_not_null = col_out.declared_not_null;
        // Column statistics, storage and privileges are written only by a full dump.
        if !ctx.args.data_only { delayed_defaults.extend(super::super::dump_extras::column_settings(s, oid, &qualified, blockers)?); }
        let zero_columns = col_out.ddl_columns.is_empty();
        let parents = ctx.deps.inherits.get(&oid.to_string()).cloned().unwrap_or_default();
        let mut clauses = String::new();
        if !parents.is_empty() {
            clauses.push_str(&format!(" INHERITS ({})", parents.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>().join(", ")));
        }
        if kind == "p" {
            let key = text_rows(s, &format!("SELECT pg_get_partkeydef({oid}::pg_catalog.oid)"))?.into_iter().next().and_then(|r| r.into_iter().next().flatten())
                .ok_or_else(|| CliError::internal("partitioned table without a partition key"))?;
            clauses.push_str(&format!(" PARTITION BY {key}"));
        }
        clauses.push_str(&reloptions_clause(s, oid)?);
        let tablespace = required(r, 11)?;
        if tablespace != "0" { clauses.push_str(&format!(" TABLESPACE {}", ctx.tablespace_names.get(tablespace).ok_or_else(|| CliError::internal("table in an unlisted tablespace"))?)); }
        // A partition has no columns of its own: CREATE TABLE ... PARTITION OF gives it its parent's.
        let (ddl_columns, needs, partition_of) = match ctx.deps.partition_of.get(&oid.to_string()) {
            Some((parent, clause)) if reordered => {
                let above = ctx.relations.iter().find(|r| r.first().and_then(|v| v.as_deref()) == Some(parent.as_str())).ok_or_else(|| CliError::internal("partition parent is not listed"))?;
                let parent_name = qualified_name(required(above, 1)?, required(above, 2)?)?;
                let bound = clause.strip_prefix(&format!("PARTITION OF {parent_name} ")).ok_or_else(|| CliError::internal("partition clause without its parent"))?;
                delayed_defaults.push(format!("ALTER TABLE ONLY {parent_name} ATTACH PARTITION {qualified} {bound};\n"));
                (col_out.ddl_columns, vec![parent.clone()], None)
            }
            Some((parent, clause)) => { declared_not_null.clear(); (Vec::new(), vec![parent.clone()], Some(clause.clone())) }
            None if typed.is_some() => (Vec::new(), Vec::new(), typed.map(|of| format!("OF {of}"))),
            None => (col_out.ddl_columns, parents.iter().map(|(parent, _)| parent.clone()).collect(), None),
        };
        if !ctx.args.data_only {
            table_ddl.push(TableDdl { oid: oid.to_string(), qualified: qualified.clone(), columns: ddl_columns, clauses, needs, partition_of });
            for q in ctx.sequences {
                if let Some(owner) = q.owner.as_ref().filter(|o| !o.identity && o.table_oid == oid.to_string()) {
                    owned.push(format!("ALTER SEQUENCE {} OWNED BY {qualified}.{};\n", q.qualified, quote_ident(&owner.column)?));
                }
            }
        }
        // Deferrable and NOT VALID constraints: pg_get_constraintdef spells out the timing and the
        // validation state, and NOT ENFORCED, so the ADD CONSTRAINT below restores all three.
        for c in constraint_rows {
            // An inherited copy (on a partition, say) comes with the constraint of its parent.
            if required(&c, 7)? == "f" { continue; }
            let contype = required(&c, 5)?;
            if contype == "n" {
                // A constraint of the table's own on a column that another statement declares.
                let def = required(&c, 1)?;
                let stated = declared_not_null.contains(def.strip_suffix(" NO INHERIT").unwrap_or(def));
                if !stated && required(&c, 8)? == "0" && !ctx.args.data_only {
                    delayed_defaults.push(format!("ALTER TABLE {qualified} ADD CONSTRAINT {} {def};\n", quote_ident(required(&c, 0)?)?));
                }
                continue;
            }
            // A reload checks the rows again, before sequences have their positions back, and a
            // volatile function need not answer as it did when the row was accepted.
            if contype == "c" && !ctx.args.schema_only
                && let Some(function) = called_names(required(&c, 1)?).into_iter().find(|n| ctx.volatile.contains(n))
                    && text_rows(s, &format!("SELECT 1 FROM ONLY {qualified} LIMIT 1"))?.len() == 1 {
                        blockers.push(format!("{qualified} (table): constraint {} calls volatile function {function}, so its rows may not reload", quote_ident(required(&c, 0)?)?));
                        continue;
                    }
            let ddl = format!("ALTER TABLE {qualified} ADD CONSTRAINT {} {};\n", quote_ident(required(&c, 0)?)?, required(&c, 1)?);
            match contype {
                "f" => foreign_keys.push(ddl),
                "c" => constraints.push((false, ddl)),
                "p" | "u" => constraints.push((true, ddl)),
                _ => blockers.push(format!("{qualified} (table): constraint {} has an unsupported type", quote_ident(required(&c, 0)?)?)),
            }
        }
        for i in text_rows(s, &format!("SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i LEFT JOIN pg_constraint c ON c.conindid=i.indexrelid AND c.contype IN ('p','u','x') WHERE i.indrelid={oid} AND c.oid IS NULL ORDER BY i.indexrelid"))? {
            indexes.push(format!("{};\n", required(&i, 0)?));
        }
        // A table with no columns at all is loaded as DEFAULT VALUES rows; one whose columns are all
        // generated has no way to receive its rows yet.
        if col_out.names.is_empty() && !zero_columns {
            blockers.push(format!("{qualified} (table): table with only generated columns"));
            continue;
        }
        // A partitioned table holds no rows of its own; its partitions are dumped instead.
        if kind == "r" { tables.push(super::super::dump_data::TableRef { schema, name, columns: col_out.names, identity_always: col_out.identity_always }); }
    }
    Ok(TableArtifacts { delayed_defaults, index_defaults, table_ddl, owned, tables, constraints, foreign_keys, indexes })
}

pub(super) fn attach_partition_indexes(
    s: &mut pgarbor::Session,
    relations: &[Vec<Option<String>>],
    indexes: &mut Vec<String>,
) -> CliResult<()> {
    // A partition's index joins its parent's index once both exist. A constraint that creates an index
    // attaches it itself. A foreign key only names one, so it does not count here or above.
    let constraint_indexes: HashSet<String> = text_rows(s, "SELECT conindid FROM pg_constraint WHERE contype IN ('p','u','x')")?.iter().map(|r| required(r, 0).map(str::to_owned)).collect::<CliResult<_>>()?;
    for row in text_rows(s, "SELECT i.inhparent, i.inhrelid FROM pg_inherits i JOIN pg_class c ON c.oid=i.inhrelid WHERE c.relkind IN ('i','I') ORDER BY i.inhrelid")? {
        if constraint_indexes.contains(required(&row, 0)?) { continue; }
        let name = |oid: &str| -> CliResult<String> {
            let Some(r) = relations.iter().find(|r| r.first().and_then(|v| v.as_deref()) == Some(oid)) else { return Err(CliError::internal("partition index is not listed")); };
            qualified_name(required(r, 1)?, required(r, 2)?)
        };
        indexes.push(format!("ALTER INDEX {} ATTACH PARTITION {};\n", name(required(&row, 0)?)?, name(required(&row, 1)?)?));
    }
    Ok(())
}

pub(super) fn tablespace_moves(
    relations: &[Vec<Option<String>>],
    tablespace_names: &HashMap<String, String>,
    blockers: &mut Vec<String>,
) -> CliResult<String> {
    // Indexes and materialized views take their tablespace after they are created.
    let mut moves = String::new();
    for r in relations {
        let kind = required(r, 3)?;
        let tablespace = required(r, 11)?;
        if !matches!(kind, "i" | "m" | "S") || tablespace == "0" { continue; }
        // The engine cannot move a sequence (ALTER SEQUENCE ... SET TABLESPACE), so such a dump is refused.
        if kind == "S" { blockers.push(format!("{} (sequence): tablespace", qualified_name(required(r, 1)?, required(r, 2)?)?)); continue; }
        let keyword = match kind { "m" => "MATERIALIZED VIEW", _ => "INDEX" };
        let target = tablespace_names.get(tablespace).ok_or_else(|| CliError::internal("relation in an unlisted tablespace"))?;
        moves.push_str(&format!("ALTER {keyword} {} SET TABLESPACE {target};\n", qualified_name(required(r, 1)?, required(r, 2)?)?));
    }
    Ok(moves)
}
