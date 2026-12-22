//! Parts of the dump that stand apart from the table inventory: text search dictionaries and
//! configurations, extended statistics, and per-column storage and statistics settings.
//! What the dump cannot write is added to `blockers`, never left out silently.
use super::dump::{qualified_name, quote_ident, quote_literal, required, text_rows};
use crate::ctx::CliResult;

/// The bootstrap superuser, the owner of everything a reload creates.
const OWNER: &str = "10";

/// `CREATE TEXT SEARCH DICTIONARY` and `CONFIGURATION` with its mappings. They depend on schemas
/// only, and column defaults, routines, constraints and indexes may use them.
pub(super) fn text_search(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<String> {
    let mut text = String::new();
    for (catalog, prefix, what) in [("pg_ts_parser", "prs", "text search parser"), ("pg_ts_template", "tmpl", "text search template")] {
        for r in text_rows(s, &format!("SELECT n.nspname, x.{prefix}name FROM {catalog} x JOIN pg_namespace n ON n.oid=x.{prefix}namespace WHERE x.oid >= 16384 ORDER BY x.oid"))? {
            blockers.push(format!("{} ({what})", qualified_name(required(&r, 0)?, required(&r, 1)?)?));
        }
    }
    for r in text_rows(s, "SELECT n.nspname, d.dictname, d.dictowner, tn.nspname, t.tmplname, d.dictinitoption FROM pg_ts_dict d JOIN pg_namespace n ON n.oid=d.dictnamespace JOIN pg_ts_template t ON t.oid=d.dicttemplate JOIN pg_namespace tn ON tn.oid=t.tmplnamespace WHERE d.oid >= 16384 ORDER BY d.oid")? {
        let name = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        if required(&r, 2)? != OWNER { blockers.push(format!("{name} (text search dictionary): custom ownership")); continue; }
        text.push_str(&format!("CREATE TEXT SEARCH DICTIONARY {name} (TEMPLATE = {}", qualified_name(required(&r, 3)?, required(&r, 4)?)?));
        // The catalog holds the options as the SQL text of their definition list.
        if let Some(options) = r.get(5).and_then(|v| v.as_deref()).filter(|o| !o.is_empty()) { text.push_str(&format!(", {options}")); }
        text.push_str(");\n");
    }
    for r in text_rows(s, "SELECT c.oid, n.nspname, c.cfgname, c.cfgowner, pn.nspname, p.prsname FROM pg_ts_config c JOIN pg_namespace n ON n.oid=c.cfgnamespace JOIN pg_ts_parser p ON p.oid=c.cfgparser JOIN pg_namespace pn ON pn.oid=p.prsnamespace WHERE c.oid >= 16384 ORDER BY c.oid")? {
        let name = qualified_name(required(&r, 1)?, required(&r, 2)?)?;
        if required(&r, 3)? != OWNER { blockers.push(format!("{name} (text search configuration): custom ownership")); continue; }
        text.push_str(&format!("CREATE TEXT SEARCH CONFIGURATION {name} (PARSER = {});\n", qualified_name(required(&r, 4)?, required(&r, 5)?)?));
        let maps = text_rows(s, &format!("SELECT (SELECT t.alias FROM ts_token_type(c.cfgparser) t WHERE t.tokid=m.maptokentype), n.nspname, d.dictname FROM pg_ts_config_map m JOIN pg_ts_config c ON c.oid=m.mapcfg JOIN pg_ts_dict d ON d.oid=m.mapdict JOIN pg_namespace n ON n.oid=d.dictnamespace WHERE m.mapcfg={}::oid ORDER BY m.maptokentype, m.mapseqno", required(&r, 0)?))?;
        for token in maps.chunk_by(|a, b| a.first() == b.first()) {
            let dictionaries = token.iter().map(|m| qualified_name(required(m, 1)?, required(m, 2)?)).collect::<CliResult<Vec<_>>>()?;
            let Some(first) = token.first() else { continue };
            text.push_str(&format!("ALTER TEXT SEARCH CONFIGURATION {name} ADD MAPPING FOR {} WITH {};\n", quote_ident(required(first, 0)?)?, dictionaries.join(", ")));
        }
    }
    Ok(text)
}

/// `CREATE STATISTICS` for every extended statistics object, with its target when it has one.
pub(super) fn extended_statistics(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT n.nspname, x.stxname, x.stxowner, x.stxstattarget, pg_get_statisticsobjdef(x.oid) FROM pg_statistic_ext x JOIN pg_namespace n ON n.oid=x.stxnamespace ORDER BY x.oid")? {
        let name = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        if required(&r, 2)? != OWNER { blockers.push(format!("{name} (statistics object): custom ownership")); continue; }
        statements.push(format!("{};\n", required(&r, 4)?));
        if let Some(target) = r.get(3).and_then(|v| v.as_deref()) {
            statements.push(format!("ALTER STATISTICS {name} SET STATISTICS {target};\n"));
        }
    }
    Ok(statements)
}

/// `ALTER TABLE ... ALTER COLUMN` for the settings of table `oid` that `CREATE TABLE` leaves at
/// their defaults: statistics target, storage, compression method and options.
pub(super) fn column_settings(s: &mut pgarbor::Session, oid: u32, table: &str, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    let mut statements = Vec::new();
    for r in text_rows(s, &format!("SELECT a.attname, a.attstattarget, CASE WHEN a.attstorage <> t.typstorage THEN a.attstorage END, a.attcompression, a.attoptions IS NOT NULL, a.attacl IS NOT NULL, a.attnum FROM pg_attribute a JOIN pg_type t ON t.oid=a.atttypid WHERE a.attrelid={oid} AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum"))? {
        let column = quote_ident(required(&r, 0)?)?;
        let mut alter = |action: String| statements.push(format!("ALTER TABLE ONLY {table} ALTER COLUMN {column} {action};\n"));
        if let Some(target) = r.get(1).and_then(|v| v.as_deref()).filter(|t| !t.starts_with('-')) { alter(format!("SET STATISTICS {target}")); }
        match r.get(2).and_then(|v| v.as_deref()) {
            Some("p") => alter("SET STORAGE PLAIN".to_owned()),
            Some("e") => alter("SET STORAGE EXTERNAL".to_owned()),
            Some("m") => alter("SET STORAGE MAIN".to_owned()),
            Some("x") => alter("SET STORAGE EXTENDED".to_owned()),
            _ => {}
        }
        match r.get(3).and_then(|v| v.as_deref()) {
            Some("p") => alter("SET COMPRESSION pglz".to_owned()),
            Some("l") => alter("SET COMPRESSION lz4".to_owned()),
            _ => {}
        }
        if required(&r, 4)? == "t" {
            let mut options = Vec::new();
            for o in text_rows(s, &format!("SELECT o.option_name, o.option_value FROM pg_attribute a, pg_options_to_table(a.attoptions) o WHERE a.attrelid={oid} AND a.attnum={}", required(&r, 6)?))? {
                options.push(format!("{}={}", quote_ident(required(&o, 0)?)?, quote_literal(required(&o, 1)?)?));
            }
            statements.push(format!("ALTER TABLE ONLY {table} ALTER COLUMN {column} SET ({});\n", options.join(", ")));
        }
        if required(&r, 5)? == "t" { blockers.push(format!("{table} (table): custom privileges on column {column}")); }
    }
    Ok(statements)
}
