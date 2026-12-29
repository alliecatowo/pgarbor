//! Parts of the dump that stand apart from the table inventory: text search dictionaries and
//! configurations, extended statistics, and per-column storage and statistics settings.
//! What the dump cannot write is added to `blockers`, never left out silently.
use super::dump::{qualified_name, quote_ident, quote_literal, required, text_rows};
use crate::ctx::{CliError, CliResult};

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
/// their defaults: statistics target, storage, compression method and options. The version of an attribute
/// (`pg_attver`) is no setting: the restored table gives its own.
pub(super) fn column_settings(s: &mut pgarbor::Session, oid: u32, table: &str, _blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    let mut statements = Vec::new();
    for r in text_rows(s, &format!("SELECT a.attname, a.attstattarget, CASE WHEN a.attstorage <> t.typstorage THEN a.attstorage END, a.attcompression, EXISTS (SELECT FROM pg_options_to_table(a.attoptions) o WHERE o.option_name <> 'pg_attver'), a.attnum FROM pg_attribute a JOIN pg_type t ON t.oid=a.atttypid WHERE a.attrelid={oid} AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum"))? {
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
            for o in text_rows(s, &format!("SELECT o.option_name, o.option_value FROM pg_attribute a, pg_options_to_table(a.attoptions) o WHERE a.attrelid={oid} AND a.attnum={} AND o.option_name <> 'pg_attver'", required(&r, 5)?))? {
                options.push(format!("{}={}", quote_ident(required(&o, 0)?)?, quote_literal(required(&o, 1)?)?));
            }
            statements.push(format!("ALTER TABLE ONLY {table} ALTER COLUMN {column} SET ({});\n", options.join(", ")));
        }
    }
    Ok(statements)
}

/// `COMMENT ON` for the user relations, their columns and schemas that carry a comment. Other
/// commented objects are added to `blockers`. Comments follow every object they name.
pub(super) fn comments(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT n.nspname, c.relname, c.relkind, d.objsubid, a.attname, d.description FROM pg_description d JOIN pg_class c ON c.oid=d.objoid JOIN pg_namespace n ON n.oid=c.relnamespace LEFT JOIN pg_attribute a ON a.attrelid=c.oid AND a.attnum=d.objsubid AND d.objsubid>0 WHERE d.classoid=1259 AND d.objoid>=16384 ORDER BY d.objoid, d.objsubid")? {
        let object = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        let text = quote_literal(required(&r, 5)?)?;
        let keyword = match required(&r, 2)? {
            "r" | "p" => "TABLE",
            "v" => "VIEW",
            "m" => "MATERIALIZED VIEW",
            "S" => "SEQUENCE",
            "i" | "I" => "INDEX",
            _ => {
                blockers.push(format!("{object} (comment)"));
                continue;
            }
        };
        if required(&r, 3)? == "0" {
            statements.push(format!("COMMENT ON {keyword} {object} IS {text};\n"));
        } else if let Some(column) = r.get(4).and_then(|v| v.as_deref()) {
            statements.push(format!("COMMENT ON COLUMN {object}.{} IS {text};\n", quote_ident(column)?));
        } else {
            blockers.push(format!("{object} (comment on a column that is not there)"));
        }
    }
    // Every database has `public` with its comment, so only another one, or none, is stated.
    let public = text_rows(s, "SELECT d.description FROM pg_namespace n LEFT JOIN pg_description d ON d.classoid=2615 AND d.objoid=n.oid WHERE n.oid=2200")?;
    if let Some(row) = public.first() {
        match row.first().and_then(|v| v.as_deref()) {
            Some("standard public schema") => {}
            Some(text) => statements.push(format!("COMMENT ON SCHEMA public IS {};\n", quote_literal(text)?)),
            None => statements.push("COMMENT ON SCHEMA public IS NULL;\n".to_owned()),
        }
    }
    for r in text_rows(s, "SELECT n.nspname, d.description FROM pg_description d JOIN pg_namespace n ON n.oid=d.objoid WHERE d.classoid=2615 AND d.objoid>=16384 ORDER BY d.objoid")? {
        statements.push(format!("COMMENT ON SCHEMA {} IS {};\n", quote_ident(required(&r, 0)?)?, quote_literal(required(&r, 1)?)?));
    }
    // Every other commented object is named by the identity its kind has in pg_identify_object.
    for r in text_rows(s, "SELECT d.classoid, d.objoid, d.objsubid, (pg_identify_object(d.classoid, d.objoid, d.objsubid)).type, (pg_identify_object(d.classoid, d.objoid, d.objsubid)).identity, d.description FROM pg_description d WHERE d.objoid >= 16384 AND d.classoid NOT IN (1259, 2615, 2613) ORDER BY d.objoid, d.classoid")? {
        let (kind, identity) = (required(&r, 3)?, required(&r, 4)?);
        match comment_target(s, required(&r, 0)?, required(&r, 1)?, required(&r, 2)?, kind, identity)? {
            Some(target) => statements.push(format!("COMMENT ON {target} IS {};\n", quote_literal(required(&r, 5)?)?)),
            None => blockers.push(format!("{identity} ({kind}): comment")),
        }
    }
    Ok(statements)
}

/// The `COMMENT ON` object part (`FUNCTION f(integer)`, `CONSTRAINT c ON t`, ...) of a commented object
/// outside the relations and schemas, or `None` when the dump does not write objects of that kind.
fn comment_target(s: &mut pgarbor::Session, classoid: &str, objoid: &str, objsubid: &str, kind: &str, identity: &str) -> CliResult<Option<String>> {
    if objsubid != "0" {
        return Ok(None);
    }
    let target = match (classoid, kind) {
        ("1247", "type") => {
            let domain = text_rows(s, &format!("SELECT typtype FROM pg_type WHERE oid={objoid}"))?;
            let keyword = if domain.first().and_then(|r| r.first()).and_then(|v| v.as_deref()) == Some("d") { "DOMAIN" } else { "TYPE" };
            format!("{keyword} {identity}")
        }
        ("1255", "function") => format!("FUNCTION {identity}"),
        ("1255", "procedure") => format!("PROCEDURE {identity}"),
        ("1255", "aggregate") => format!("AGGREGATE {identity}"),
        ("3456", "collation") => format!("COLLATION {identity}"),
        ("2617", "operator") => format!("OPERATOR {identity}"),
        ("2605", "cast") => format!("CAST {identity}"),
        ("2607", "conversion") => format!("CONVERSION {identity}"),
        ("2328", "foreign-data wrapper") => {
            let row = one_row(s, &format!("SELECT fdwname FROM pg_foreign_data_wrapper WHERE oid={objoid}"))?;
            format!("FOREIGN DATA WRAPPER {}", quote_ident(required(&row, 0)?)?)
        }
        ("1417", "server") => {
            let row = one_row(s, &format!("SELECT srvname FROM pg_foreign_server WHERE oid={objoid}"))?;
            format!("SERVER {}", quote_ident(required(&row, 0)?)?)
        }
        ("3466", "event trigger") => {
            let row = one_row(s, &format!("SELECT evtname FROM pg_event_trigger WHERE oid={objoid}"))?;
            format!("EVENT TRIGGER {}", quote_ident(required(&row, 0)?)?)
        }
        ("2606", "table constraint") => {
            let row = one_row(s, &format!("SELECT conname, conrelid FROM pg_constraint WHERE oid={objoid}"))?;
            let table = relation_name(s, required(&row, 1)?)?;
            format!("CONSTRAINT {} ON {table}", quote_ident(required(&row, 0)?)?)
        }
        ("2606", "domain constraint") => {
            let row = one_row(s, &format!("SELECT conname, contypid FROM pg_constraint WHERE oid={objoid}"))?;
            let domain = qualified_type(s, required(&row, 1)?)?;
            format!("CONSTRAINT {} ON DOMAIN {domain}", quote_ident(required(&row, 0)?)?)
        }
        ("2620", "trigger") => {
            let row = one_row(s, &format!("SELECT tgname, tgrelid FROM pg_trigger WHERE oid={objoid}"))?;
            format!("TRIGGER {} ON {}", quote_ident(required(&row, 0)?)?, relation_name(s, required(&row, 1)?)?)
        }
        ("2618", "rule") => {
            let row = one_row(s, &format!("SELECT rulename, ev_class FROM pg_rewrite WHERE oid={objoid}"))?;
            format!("RULE {} ON {}", quote_ident(required(&row, 0)?)?, relation_name(s, required(&row, 1)?)?)
        }
        ("3256", "policy") => {
            let row = one_row(s, &format!("SELECT polname, polrelid FROM pg_policy WHERE oid={objoid}"))?;
            format!("POLICY {} ON {}", quote_ident(required(&row, 0)?)?, relation_name(s, required(&row, 1)?)?)
        }
        _ => return Ok(None),
    };
    Ok(Some(target))
}

/// The single row of a query on one catalog object.
fn one_row(s: &mut pgarbor::Session, sql: &str) -> CliResult<Vec<Option<String>>> {
    text_rows(s, sql)?.into_iter().next().ok_or_else(|| CliError::internal("a commented object is missing from its catalog"))
}

/// The schema-qualified name of the type with `oid`.
fn qualified_type(s: &mut pgarbor::Session, oid: &str) -> CliResult<String> {
    let row = one_row(s, &format!("SELECT n.nspname, t.typname FROM pg_type t JOIN pg_namespace n ON n.oid=t.typnamespace WHERE t.oid={oid}"))?;
    qualified_name(required(&row, 0)?, required(&row, 1)?)
}

/// The schema-qualified name of the relation with `oid`.
fn relation_name(s: &mut pgarbor::Session, oid: &str) -> CliResult<String> {
    let row = one_row(s, &format!("SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE c.oid={oid}"))?;
    qualified_name(required(&row, 0)?, required(&row, 1)?)
}


/// `ALTER TABLE ... ENABLE | FORCE ROW LEVEL SECURITY` and `CREATE POLICY` for the user tables.
/// Both follow the rows, so loading them is not filtered by a policy.
pub(super) fn row_security(s: &mut pgarbor::Session) -> CliResult<Vec<String>> {
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT n.nspname, c.relname, c.relrowsecurity, c.relforcerowsecurity FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE c.oid>=16384 AND (c.relrowsecurity OR c.relforcerowsecurity) ORDER BY c.oid")? {
        let table = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        if required(&r, 2)? == "t" {
            statements.push(format!("ALTER TABLE {table} ENABLE ROW LEVEL SECURITY;\n"));
        }
        if required(&r, 3)? == "t" {
            statements.push(format!("ALTER TABLE {table} FORCE ROW LEVEL SECURITY;\n"));
        }
    }
    let mut roles = std::collections::HashMap::new();
    for r in text_rows(s, "SELECT oid, rolname FROM pg_roles")? {
        roles.insert(required(&r, 0)?.to_owned(), required(&r, 1)?.to_owned());
    }
    for r in text_rows(s, "SELECT n.nspname, c.relname, p.polname, p.polcmd, p.polpermissive, p.polroles, pg_get_expr(p.polqual, p.polrelid), pg_get_expr(p.polwithcheck, p.polrelid) FROM pg_policy p JOIN pg_class c ON c.oid=p.polrelid JOIN pg_namespace n ON n.oid=c.relnamespace ORDER BY p.oid")? {
        let mut sql = format!("CREATE POLICY {} ON {}", quote_ident(required(&r, 2)?)?, qualified_name(required(&r, 0)?, required(&r, 1)?)?);
        if required(&r, 4)? == "f" {
            sql.push_str(" AS RESTRICTIVE");
        }
        match required(&r, 3)? {
            "*" => {}
            "r" => sql.push_str(" FOR SELECT"),
            "a" => sql.push_str(" FOR INSERT"),
            "w" => sql.push_str(" FOR UPDATE"),
            "d" => sql.push_str(" FOR DELETE"),
            _ => return Err(crate::ctx::CliError::internal("unknown policy command")),
        }
        // An array of role oids; the oid 0 stands for PUBLIC, which the clause leaves out.
        let oids = required(&r, 5)?.trim_matches(|c| c == '{' || c == '}');
        let names: Vec<&str> = oids.split(',').filter(|o| !o.is_empty() && *o != "0").collect();
        if !names.is_empty() && names.len() == oids.split(',').count() {
            let mut listed = Vec::new();
            for oid in names {
                let name = roles.get(oid).ok_or_else(|| crate::ctx::CliError::internal("policy names a missing role"))?;
                listed.push(quote_ident(name)?);
            }
            sql.push_str(&format!(" TO {}", listed.join(", ")));
        }
        if let Some(qual) = r.get(6).and_then(|v| v.as_deref()) {
            sql.push_str(&format!(" USING ({qual})"));
        }
        if let Some(check) = r.get(7).and_then(|v| v.as_deref()) {
            sql.push_str(&format!(" WITH CHECK ({check})"));
        }
        statements.push(format!("{sql};\n"));
    }
    Ok(statements)
}

/// `CREATE EVENT TRIGGER` for every event trigger, with its tag filter and its enabled state. They
/// come last, so that no trigger fires while the rest of the dump is loaded.
pub(super) fn event_triggers(s: &mut pgarbor::Session) -> CliResult<Vec<String>> {
    let roles = role_names(s)?;
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT e.evtname, e.evtevent, array_to_string(e.evttags, ','), e.evtenabled, pn.nspname, p.proname, e.evtowner FROM pg_event_trigger e JOIN pg_proc p ON p.oid=e.evtfoid JOIN pg_namespace pn ON pn.oid=p.pronamespace ORDER BY e.oid")? {
        let name = quote_ident(required(&r, 0)?)?;
        let mut sql = format!("CREATE EVENT TRIGGER {name} ON {}", required(&r, 1)?);
        if let Some(tags) = r.get(2).and_then(|v| v.as_deref()).filter(|t| !t.is_empty()) {
            let mut quoted = Vec::new();
            for tag in tags.split(',') {
                quoted.push(quote_literal(tag)?);
            }
            sql.push_str(&format!(" WHEN TAG IN ({})", quoted.join(", ")));
        }
        sql.push_str(&format!(" EXECUTE FUNCTION {}()", qualified_name(required(&r, 4)?, required(&r, 5)?)?));
        statements.push(format!("{sql};\n"));
        let state = match required(&r, 3)? {
            "O" => None,
            "D" => Some("DISABLE"),
            "R" => Some("ENABLE REPLICA"),
            "A" => Some("ENABLE ALWAYS"),
            _ => return Err(CliError::internal("unknown event trigger state")),
        };
        if let Some(state) = state {
            statements.push(format!("ALTER EVENT TRIGGER {name} {state};\n"));
        }
        // The owner comes after the state, as pg_dump writes it. The bootstrap superuser is the default owner.
        let owner = required(&r, 6)?;
        if owner != OWNER {
            let role = roles.get(owner).ok_or_else(|| CliError::internal("event trigger names a missing owner"))?;
            statements.push(format!("ALTER EVENT TRIGGER {name} OWNER TO {};\n", quote_ident(role)?));
        }
    }
    Ok(statements)
}

/// `CREATE RULE` for the user rules on tables, after the rows are loaded so that a rule cannot
/// change what the dump writes. A rule on a view is added to `blockers`: the text that
/// `pg_get_ruledef` prints for its action drops the action's WHERE clause, so it cannot be
/// written faithfully.
pub(super) fn rules(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    let mut statements = Vec::new();
    // A view's own SELECT rule goes with the view. Any other rule is written, or else refused.
    for r in text_rows(s, "SELECT n.nspname, c.relname, c.relkind, pg_get_ruledef(r.oid), r.ev_enabled, r.rulename FROM pg_rewrite r JOIN pg_class c ON c.oid=r.ev_class JOIN pg_namespace n ON n.oid=c.relnamespace WHERE r.ev_class >= 16384 AND NOT (r.rulename = '_RETURN' AND r.ev_type = '1') ORDER BY r.oid")? {
        // A file written before the name was reserved: no statement can make this rule again.
        if required(&r, 5)? == "_RETURN" {
            blockers.push(format!("{} (rule): a rule that is not a view's SELECT rule is named \"_RETURN\"", qualified_name(required(&r, 0)?, required(&r, 1)?)?));
            continue;
        }
        // Rules live on tables and views only; the printed text is what PostgreSQL prints.
        if !matches!(required(&r, 2)?, "r" | "v") {
            blockers.push(format!("{} (rule on a {}): not written by the dump", qualified_name(required(&r, 0)?, required(&r, 1)?)?, required(&r, 2)?));
            continue;
        }
        statements.push(format!("{}\n", required(&r, 3)?));
        let state = match required(&r, 4)? { "D" => "DISABLE", "R" => "ENABLE REPLICA", "A" => "ENABLE ALWAYS", _ => continue };
        let table = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        statements.push(format!("ALTER TABLE {table} {state} RULE {};\n", quote_ident(required(&r, 5)?)?));
    }
    Ok(statements)
}

/// `CREATE CONVERSION` for the user conversions, with their owners. The conversion function is named
/// with its schema. They come after the functions, which they name.
pub(super) fn conversions(s: &mut pgarbor::Session) -> CliResult<Vec<String>> {
    let roles = role_names(s)?;
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT n.nspname, c.conname, c.conowner, pg_encoding_to_char(c.conforencoding), pg_encoding_to_char(c.contoencoding), (SELECT quote_ident(fn.nspname)||'.'||quote_ident(fp.proname) FROM pg_proc fp JOIN pg_namespace fn ON fn.oid=fp.pronamespace WHERE fp.oid=c.conproc), c.condefault FROM pg_conversion c JOIN pg_namespace n ON n.oid=c.connamespace WHERE c.oid >= 16384 ORDER BY c.oid")? {
        let name = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        let default = if required(&r, 6)? == "t" { "DEFAULT " } else { "" };
        statements.push(format!("CREATE {default}CONVERSION {name} FOR {} TO {} FROM {};\n", quote_literal(required(&r, 3)?)?, quote_literal(required(&r, 4)?)?, required(&r, 5)?));
        if required(&r, 2)? != OWNER {
            statements.push(format!("ALTER CONVERSION {name} OWNER TO {};\n", quote_ident(role_of(&roles, required(&r, 2)?)?)?));
        }
    }
    Ok(statements)
}

/// `CREATE COLLATION` for the user collations, with the options pg_dump writes: the provider, `deterministic
/// = false` when it is not deterministic, the locale (or the two `lc_` settings of libc), and the ICU rules
/// that tailor the sort order. A collation without its rules sorts differently after a reload. The version
/// is not written: pg_dump leaves it out, and the reload records the version of its own library. They come
/// after the schemas and before the types and tables that may name them.
pub(super) fn collations(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<String> {
    let mut text = String::new();
    let roles = role_names(s)?;
    for r in text_rows(s, "SELECT n.nspname, c.collname, c.collowner, c.collprovider, c.collisdeterministic, c.collcollate, c.collctype, c.colllocale, c.collicurules FROM pg_collation c JOIN pg_namespace n ON n.oid=c.collnamespace WHERE c.oid >= 16384 ORDER BY c.oid")? {
        let name = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        let (provider, locale) = match required(&r, 3)? {
            "c" => {
                let (collate, ctype) = (required(&r, 5)?, required(&r, 6)?);
                let locale = if collate == ctype {
                    format!("locale = {}", quote_literal(collate)?)
                } else {
                    format!("lc_collate = {}, lc_ctype = {}", quote_literal(collate)?, quote_literal(ctype)?)
                };
                ("libc", locale)
            }
            "i" => ("icu", format!("locale = {}", quote_literal(required(&r, 7)?)?)),
            "b" => ("builtin", format!("locale = {}", quote_literal(required(&r, 7)?)?)),
            _ => {
                blockers.push(format!("{name} (collation): the default provider"));
                continue;
            }
        };
        let mut options = vec![format!("provider = {provider}")];
        if required(&r, 4)? == "f" {
            options.push("deterministic = false".to_owned());
        }
        options.push(locale);
        if let Some(rules) = r.get(8).and_then(|v| v.as_deref()) {
            options.push(format!("rules = {}", quote_literal(rules)?));
        }
        text.push_str(&format!("CREATE COLLATION {name} ({});\n", options.join(", ")));
        if required(&r, 2)? != OWNER {
            text.push_str(&format!("ALTER COLLATION {name} OWNER TO {};\n", quote_ident(role_of(&roles, required(&r, 2)?)?)?));
        }
    }
    Ok(text)
}

/// The columns of table `oid` whose collation is not their type's default, as the qualified name
/// of the collation that `COLLATE` in `CREATE TABLE` must name.
pub(super) fn column_collations(s: &mut pgarbor::Session, oid: u32) -> CliResult<std::collections::HashMap<String, String>> {
    let mut collations = std::collections::HashMap::new();
    for r in text_rows(s, &format!("SELECT a.attname, n.nspname, c.collname FROM pg_attribute a JOIN pg_type t ON t.oid=a.atttypid JOIN pg_collation c ON c.oid=a.attcollation JOIN pg_namespace n ON n.oid=c.collnamespace WHERE a.attrelid={oid} AND a.attnum>0 AND NOT a.attisdropped AND a.attcollation<>t.typcollation"))? {
        collations.insert(required(&r, 0)?.to_owned(), qualified_name(required(&r, 1)?, required(&r, 2)?)?);
    }
    Ok(collations)
}

/// `CREATE CAST` for the user casts, with their function, their binary or in-out method and their
/// context. They come after the tables and routines they may name.
pub(super) fn casts(s: &mut pgarbor::Session) -> CliResult<String> {
    let mut text = String::new();
    for r in text_rows(s, "SELECT format_type(c.castsource,NULL), format_type(c.casttarget,NULL), c.castcontext, c.castmethod, n.nspname, p.proname, pg_get_function_identity_arguments(p.oid) FROM pg_cast c LEFT JOIN pg_proc p ON p.oid=c.castfunc LEFT JOIN pg_namespace n ON n.oid=p.pronamespace WHERE c.oid >= 16384 ORDER BY c.oid")? {
        let method = match required(&r, 3)? {
            "f" => format!("WITH FUNCTION {}({})", qualified_name(required(&r, 4)?, required(&r, 5)?)?, required(&r, 6)?),
            "b" => "WITHOUT FUNCTION".to_owned(),
            "i" => "WITH INOUT".to_owned(),
            _ => return Err(CliError::internal("unknown cast method")),
        };
        let context = match required(&r, 2)? {
            "e" => "",
            "a" => " AS ASSIGNMENT",
            "i" => " AS IMPLICIT",
            _ => return Err(CliError::internal("unknown cast context")),
        };
        text.push_str(&format!("CREATE CAST ({} AS {}) {method}{context};\n", required(&r, 0)?, required(&r, 1)?));
    }
    Ok(text)
}

/// The CREATE AGGREGATE keyword for a `[m]finalfunc_modify` catalog code (`r`, `s`, `w`).
fn modify_keyword(code: &str) -> Option<&'static str> {
    match code {
        "r" => Some("READ_ONLY"),
        "s" => Some("SHAREABLE"),
        "w" => Some("READ_WRITE"),
        _ => None,
    }
}

/// `CREATE AGGREGATE` for the user aggregates. Ordered-set and hypothetical aggregates, moving-
/// aggregate, combine and serial functions, and sort operators are added to `blockers`.
pub(super) fn aggregates(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<String> {
    let roles = role_names(s)?;
    let mut text = String::new();
    // Column numbers are the positions in the select list below.
    // A function is named with its schema, as pg_dump names it, whatever the search path is.
    let function = |column: &str| format!("(SELECT quote_ident(fn.nspname)||'.'||quote_ident(fp.proname) FROM pg_proc fp JOIN pg_namespace fn ON fn.oid=fp.pronamespace WHERE fp.oid={column})");
    let sql = format!("SELECT pn.nspname, p.proname, p.proowner, pg_get_function_identity_arguments(p.oid), a.aggkind, {}, {}, {}, {}, {}, {}, (SELECT n.nspname FROM pg_operator o JOIN pg_namespace n ON n.oid=o.oprnamespace WHERE o.oid=a.aggsortop), (SELECT o.oprname FROM pg_operator o WHERE o.oid=a.aggsortop), format_type(a.aggtranstype,NULL), {}, {}, a.aggfinalextra, a.aggfinalmodify, a.agginitval, p.proparallel, a.aggnumdirectargs, (SELECT string_agg(format_type(u.t, NULL), ', ' ORDER BY u.n) FROM unnest(p.proargtypes::oid[]) WITH ORDINALITY AS u(t, n) WHERE u.n <= a.aggnumdirectargs), a.aggtransspace, format_type(a.aggmtranstype,NULL), a.aggmtransspace, a.aggmfinalextra, a.aggmfinalmodify, a.aggminitval, (SELECT string_agg(format_type(u.t, NULL), ', ' ORDER BY u.n) FROM unnest(p.proargtypes::oid[]) WITH ORDINALITY AS u(t, n) WHERE u.n > a.aggnumdirectargs) FROM pg_aggregate a JOIN pg_proc p ON p.oid=a.aggfnoid JOIN pg_namespace pn ON pn.oid=p.pronamespace WHERE p.oid >= 16384 ORDER BY p.oid",
        function("a.aggcombinefn"), function("a.aggserialfn"), function("a.aggdeserialfn"), function("a.aggmtransfn"), function("a.aggminvtransfn"), function("a.aggmfinalfn"),
        function("a.aggtransfn"), function("a.aggfinalfn"));
    for r in text_rows(s, &sql)? {
        let name = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        let owner = required(&r, 2)?;
        let kind = required(&r, 4)?;
        if kind == "h" {
            blockers.push(format!("{name} (aggregate): hypothetical-set"));
            continue;
        }
        let optional = |slot: usize| r.get(slot).and_then(|v| v.as_deref()).filter(|v| *v != "-" && *v != "0");
        // Ordered-set aggregates name their direct arguments before ORDER BY; the others name all.
        let signature = if kind == "o" {
            let direct = r.get(21).and_then(|v| v.as_deref()).unwrap_or("");
            let aggregated = required(&r, 28)?;
            if direct.is_empty() { format!("ORDER BY {aggregated}") } else { format!("{direct} ORDER BY {aggregated}") }
        } else if required(&r, 3)?.is_empty() {
            "*".to_owned()
        } else {
            required(&r, 3)?.to_owned()
        };
        let mut options = vec![format!("SFUNC = {}", required(&r, 14)?), format!("STYPE = {}", required(&r, 13)?)];
        if let Some(size) = optional(22) {
            options.push(format!("SSPACE = {size}"));
        }
        if let Some(function) = optional(15) {
            options.push(format!("FINALFUNC = {function}"));
        }
        if required(&r, 16)? == "t" {
            options.push("FINALFUNC_EXTRA".to_owned());
        }
        // A normal aggregate defaults to read-only final functions, an ordered-set one to read-write.
        let default_modify = if kind == "n" { "r" } else { "w" };
        let modify = required(&r, 17)?;
        if modify != default_modify
            && let Some(keyword) = modify_keyword(modify) {
                options.push(format!("FINALFUNC_MODIFY = {keyword}"));
            }
        for (slot, keyword) in [(5, "COMBINEFUNC"), (6, "SERIALFUNC"), (7, "DESERIALFUNC")] {
            if let Some(function) = optional(slot) {
                options.push(format!("{keyword} = {function}"));
            }
        }
        if let Some(initial) = r.get(18).and_then(|v| v.as_deref()) {
            options.push(format!("INITCOND = {}", quote_literal(initial)?));
        }
        // The moving-aggregate form is written when the aggregate has a moving transition function.
        if let Some(function) = optional(8) {
            options.push(format!("MSFUNC = {function}"));
            options.push(format!("MINVFUNC = {}", required(&r, 9)?));
            options.push(format!("MSTYPE = {}", required(&r, 23)?));
            if let Some(size) = optional(24) {
                options.push(format!("MSSPACE = {size}"));
            }
            if let Some(function) = optional(10) {
                options.push(format!("MFINALFUNC = {function}"));
            }
            if required(&r, 25)? == "t" {
                options.push("MFINALFUNC_EXTRA".to_owned());
            }
            let mmodify = required(&r, 26)?;
            if mmodify != default_modify
                && let Some(keyword) = modify_keyword(mmodify) {
                    options.push(format!("MFINALFUNC_MODIFY = {keyword}"));
                }
            if let Some(initial) = r.get(27).and_then(|v| v.as_deref()) {
                options.push(format!("MINITCOND = {}", quote_literal(initial)?));
            }
        }
        // The sort operator is named with its schema; only a single-argument aggregate has one.
        if let (Some(schema), Some(operator)) = (r.get(11).and_then(|v| v.as_deref()), r.get(12).and_then(|v| v.as_deref())) {
            options.push(format!("SORTOP = OPERATOR({}.{operator})", quote_ident(schema)?));
        }
        match required(&r, 19)? {
            "s" => options.push("PARALLEL = SAFE".to_owned()),
            "r" => options.push("PARALLEL = RESTRICTED".to_owned()),
            _ => {}
        }
        text.push_str(&format!("CREATE AGGREGATE {name}({signature}) ({});\n", options.join(", ")));
        if owner != OWNER {
            text.push_str(&format!("ALTER AGGREGATE {name}({signature}) OWNER TO {};\n", quote_ident(role_of(&roles, owner)?)?));
        }
    }
    Ok(text)
}

/// `CREATE OPERATOR` for the user operators. A commutator or negator that does not exist yet is
/// named as PostgreSQL creates a shell for it, and the shell is filled by its own definition. A shell
/// (no function) is not written itself, as pg_dump does: the definition that names it creates it.
pub(super) fn operators(s: &mut pgarbor::Session, _blockers: &mut Vec<String>) -> CliResult<String> {
    let mut text = String::new();
    let roles = role_names(s)?;
    for r in text_rows(s, "SELECT o.oid, n.nspname, o.oprname, o.oprowner, o.oprleft::oid, o.oprright::oid, o.oprcode::oid, o.oprcom::oid, o.oprnegate::oid, o.oprrest::oid, o.oprjoin::oid, o.oprcanhash, o.oprcanmerge FROM pg_operator o JOIN pg_namespace n ON n.oid=o.oprnamespace WHERE o.oid >= 16384 AND o.oprcode <> 0 ORDER BY o.oid")? {
        let symbol = format!("{}.{}", quote_ident(required(&r, 1)?)?, required(&r, 2)?);
        let mut options = vec![format!("PROCEDURE = {}", proc_name(s, required(&r, 6)?)?)];
        if required(&r, 4)? != "0" {
            options.push(format!("LEFTARG = {}", type_name(s, required(&r, 4)?)?));
        }
        if required(&r, 5)? != "0" {
            options.push(format!("RIGHTARG = {}", type_name(s, required(&r, 5)?)?));
        }
        if required(&r, 7)? != "0" {
            options.push(format!("COMMUTATOR = {}", operator_ref(s, required(&r, 7)?)?));
        }
        if required(&r, 8)? != "0" {
            options.push(format!("NEGATOR = {}", operator_ref(s, required(&r, 8)?)?));
        }
        if required(&r, 9)? != "0" {
            options.push(format!("RESTRICT = {}", proc_name(s, required(&r, 9)?)?));
        }
        if required(&r, 10)? != "0" {
            options.push(format!("JOIN = {}", proc_name(s, required(&r, 10)?)?));
        }
        if required(&r, 11)? == "t" {
            options.push("HASHES".to_owned());
        }
        if required(&r, 12)? == "t" {
            options.push("MERGES".to_owned());
        }
        text.push_str(&format!("CREATE OPERATOR {symbol} ({});\n", options.join(", ")));
        if required(&r, 3)? != OWNER {
            let mut operand = |slot: usize| -> CliResult<String> {
                Ok(if required(&r, slot)? == "0" { "NONE".to_owned() } else { type_name(s, required(&r, slot)?)? })
            };
            let signature = format!("({}, {})", operand(4)?, operand(5)?);
            text.push_str(&format!("ALTER OPERATOR {symbol} {signature} OWNER TO {};\n", quote_ident(role_of(&roles, required(&r, 3)?)?)?));
        }
    }
    Ok(text)
}

/// The qualified name of the function with oid `oid`.
fn proc_name(s: &mut pgarbor::Session, oid: &str) -> CliResult<String> {
    let rows = text_rows(s, &format!("SELECT n.nspname, p.proname FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE p.oid={oid}"))?;
    let row = rows.first().ok_or_else(|| CliError::internal("operator names a missing function"))?;
    qualified_name(required(row, 0)?, required(row, 1)?)
}

/// The type `oid`, as `CREATE OPERATOR` spells it.
fn type_name(s: &mut pgarbor::Session, oid: &str) -> CliResult<String> {
    let rows = text_rows(s, &format!("SELECT format_type({oid}, NULL)"))?;
    let row = rows.first().ok_or_else(|| CliError::internal("operator names a missing type"))?;
    Ok(required(row, 0)?.to_owned())
}

/// `OPERATOR(schema.symbol)` for the operator with oid `oid`.
fn operator_ref(s: &mut pgarbor::Session, oid: &str) -> CliResult<String> {
    let rows = text_rows(s, &format!("SELECT n.nspname, o.oprname FROM pg_operator o JOIN pg_namespace n ON n.oid=o.oprnamespace WHERE o.oid={oid}"))?;
    let row = rows.first().ok_or_else(|| CliError::internal("operator names a missing operator"))?;
    Ok(format!("OPERATOR({}.{})", quote_ident(required(row, 0)?)?, required(row, 1)?))
}

/// The roles by oid, for the names that owners, grantees and policies are written with.
pub(super) fn role_names(s: &mut pgarbor::Session) -> CliResult<std::collections::HashMap<String, String>> {
    let mut roles = std::collections::HashMap::new();
    for r in text_rows(s, "SELECT oid, rolname FROM pg_roles")? {
        roles.insert(required(&r, 0)?.to_owned(), required(&r, 1)?.to_owned());
    }
    Ok(roles)
}

/// The ownership and ACL statements of one object. `source` is the FROM and WHERE text that
/// `aclexplode` reads the ACL of the object from. The ACL is written as a REVOKE of everything from
/// PUBLIC and the owner, then one GRANT per grantee and grant option. A grant made by someone other
/// than the owner is added to `blockers`, since a reload cannot recreate its grantor.
pub(super) struct AclTarget<'a> {
    pub(super) source: &'a str,
    pub(super) object: &'a str,
    pub(super) owner: &'a str,
    pub(super) grant_kind: &'a str,
    pub(super) what: &'a str,
}

pub(super) fn acl_statements(
    s: &mut pgarbor::Session,
    roles: &std::collections::HashMap<String, String>,
    target: &AclTarget<'_>,
    blockers: &mut Vec<String>,
) -> CliResult<Vec<String>> {
    let AclTarget { source, object, owner, grant_kind, what } = *target;
    let owner_name = match roles.get(owner) {
        Some(name) => quote_ident(name)?,
        None => return Err(CliError::internal("object names a missing owner")),
    };
    let mut statements = vec![format!("REVOKE ALL ON {grant_kind} {object} FROM PUBLIC, {owner_name};\n")];
    for ((grantee, grantable), mut privileges) in grants(s, roles, source, owner, what, blockers)? {
        privileges.sort_unstable();
        let option = if grantable { " WITH GRANT OPTION" } else { "" };
        statements.push(format!("GRANT {} ON {grant_kind} {object} TO {grantee}{option};\n", privileges.join(", ")));
    }
    Ok(statements)
}

/// The grants of an ACL, one entry per grantee and grant option, in the order of the ACL. `source`
/// is the FROM and WHERE text that `aclexplode` reads the ACL from. A grant made by someone other
/// than `owner` is added to `blockers`, since a reload cannot recreate its grantor.
type Grants = Vec<((String, bool), Vec<String>)>;
fn grants(s: &mut pgarbor::Session, roles: &std::collections::HashMap<String, String>, source: &str, owner: &str, what: &str, blockers: &mut Vec<String>) -> CliResult<Grants> {
    // Each grantee's privileges, split by whether they carry the grant option, in the order of the
    // ACL, so that loading builds the entries in the same order.
    let mut grants: Grants = Vec::new();
    for g in text_rows(s, &format!("SELECT a.grantee, a.grantor, a.privilege_type, a.is_grantable FROM {source}"))? {
        if required(&g, 1)? != owner {
            blockers.push(format!("{source} ({what}): privilege granted by a role other than its owner"));
            continue;
        }
        let grantee = match required(&g, 0)? {
            "0" => "PUBLIC".to_owned(),
            oid => match roles.get(oid) {
                Some(name) => quote_ident(name)?,
                None => return Err(CliError::internal("privilege names a missing role")),
            },
        };
        let key = (grantee, required(&g, 3)? == "t");
        let privilege = required(&g, 2)?.to_owned();
        match grants.iter_mut().find(|(k, _)| *k == key) {
            Some((_, privileges)) => privileges.push(privilege),
            None => grants.push((key, vec![privilege])),
        }
    }
    Ok(grants)
}

/// The `GRANT` statements of the column privileges of the tables and views, which a reload sets
/// per column. A column without privileges has no ACL, so nothing needs revoking first.
pub(super) fn column_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    let roles = role_names(s)?;
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT c.oid, n.nspname, c.relname, c.relowner, a.attnum, a.attname FROM pg_attribute a JOIN pg_class c ON c.oid=a.attrelid JOIN pg_namespace n ON n.oid=c.relnamespace WHERE c.oid >= 16384 AND c.relkind IN ('r','p','v') AND a.attnum > 0 AND a.attacl IS NOT NULL ORDER BY c.oid, a.attnum")? {
        let object = qualified_name(required(&r, 1)?, required(&r, 2)?)?;
        let column = quote_ident(required(&r, 5)?)?;
        let owner = required(&r, 3)?;
        let source = format!("pg_attribute c, aclexplode(c.attacl) a WHERE c.attrelid={} AND c.attnum={}", required(&r, 0)?, required(&r, 4)?);
        for ((grantee, grantable), mut privileges) in grants(s, &roles, &source, owner, "column privileges", blockers)? {
            privileges.sort_unstable();
            let list = privileges.iter().map(|p| format!("{p}({column})")).collect::<Vec<_>>().join(", ");
            let option = if grantable { " WITH GRANT OPTION" } else { "" };
            statements.push(format!("GRANT {list} ON TABLE {object} TO {grantee}{option};\n"));
        }
    }
    Ok(statements)
}

/// The statements for who owns and may use the relations. They are apart because a reload needs the
/// owners early and the privileges late.
#[derive(Default)]
pub(super) struct RelationAccess {
    /// Of tables and sequences.
    pub owners: Vec<String>,
    /// Of views and materialized views, by OID, to go with their definitions.
    pub view_owners: std::collections::HashMap<String, String>,
    pub privileges: Vec<String>,
}

/// `ALTER ... OWNER TO` and the privileges of the user relations whose owner is not the bootstrap
/// superuser or whose ACL is set. Indexes follow their table, so they have no statements of their own.
pub(super) fn relation_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<RelationAccess> {
    let roles = role_names(s)?;
    let mut access = RelationAccess::default();
    for r in text_rows(s, "SELECT c.oid, n.nspname, c.relname, c.relkind, c.relowner, c.relacl IS NOT NULL, EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid='pg_class'::regclass AND d.objid=c.oid AND d.refclassid='pg_class'::regclass AND d.deptype IN ('a','i')) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE c.oid >= 16384 AND c.relkind IN ('r','p','v','m','S') AND (c.relowner <> 10 OR c.relacl IS NOT NULL) ORDER BY c.oid")? {
        let object = qualified_name(required(&r, 1)?, required(&r, 2)?)?;
        let (kind, grant_kind) = match required(&r, 3)? {
            "r" | "p" => ("TABLE", "TABLE"),
            "v" => ("VIEW", "TABLE"),
            "m" => ("MATERIALIZED VIEW", "TABLE"),
            _ => ("SEQUENCE", "SEQUENCE"),
        };
        let owner = required(&r, 4)?;
        // A sequence that a column owns (a serial or identity one) takes the owner of its table, and PostgreSQL
        // refuses to change it alone. The table's own ALTER ... OWNER TO carries it.
        let owned_sequence = kind == "SEQUENCE" && required(&r, 6)? == "t";
        if owner != OWNER && !owned_sequence {
            let name = roles.get(owner).ok_or_else(|| CliError::internal("relation names a missing owner"))?;
            let statement = format!("ALTER {kind} {object} OWNER TO {};\n", quote_ident(name)?);
            if matches!(kind, "VIEW" | "MATERIALIZED VIEW") {
                access.view_owners.insert(required(&r, 0)?.to_owned(), statement);
            } else {
                access.owners.push(statement);
            }
        }
        if required(&r, 5)? == "t" {
            let source = format!("pg_class c, aclexplode(c.relacl) a WHERE c.oid={}", required(&r, 0)?);
            let target = AclTarget { source: &source, object: &object, owner, grant_kind, what: kind };
            access.privileges.extend(acl_statements(s, &roles, &target, blockers)?);
        }
    }
    Ok(access)
}

/// The `OPTIONS (...)` clause of a foreign-data object, or nothing when it has none. `options` is the
/// SQL of the object's option array.
fn option_clause(s: &mut pgarbor::Session, options: &str) -> CliResult<String> {
    let mut pairs = Vec::new();
    for o in text_rows(s, &format!("SELECT o.option_name, o.option_value FROM pg_options_to_table({options}) o"))? {
        pairs.push(format!("{} {}", quote_ident(required(&o, 0)?)?, quote_literal(required(&o, 1)?)?));
    }
    Ok(if pairs.is_empty() { String::new() } else { format!(" OPTIONS ({})", pairs.join(", ")) })
}

/// The foreign-data wrappers, foreign servers and user mappings, with their owners and privileges.
/// The wrappers and servers are created before the tables; owners, privileges and user mappings come
/// after everything, as pg_dump writes them. A wrapper whose handler or validator is a function is
/// refused, since that function is not written by the dump.
pub(super) fn foreign_servers(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<(String, Vec<String>)> {
    let roles = role_names(s)?;
    let mut create = String::new();
    let mut after = Vec::new();
    for r in text_rows(s, "SELECT f.oid, f.fdwname, f.fdwowner, f.fdwhandler, f.fdwvalidator, f.fdwacl IS NOT NULL FROM pg_foreign_data_wrapper f ORDER BY f.oid")? {
        let oid = required(&r, 0)?;
        let name = quote_ident(required(&r, 1)?)?;
        if required(&r, 3)? != "0" || required(&r, 4)? != "0" {
            blockers.push(format!("{name} (foreign-data wrapper): its handler or validator is a function"));
            continue;
        }
        let options = option_clause(s, &format!("(SELECT fdwoptions FROM pg_foreign_data_wrapper WHERE oid={oid})"))?;
        create.push_str(&format!("CREATE FOREIGN DATA WRAPPER {name}{options};\n"));
        let owner = required(&r, 2)?;
        if owner != OWNER {
            after.push(format!("ALTER FOREIGN DATA WRAPPER {name} OWNER TO {};\n", quote_ident(role_of(&roles, owner)?)?));
        }
        if required(&r, 5)? == "t" {
            let source = format!("pg_foreign_data_wrapper f, aclexplode(f.fdwacl) a WHERE f.oid={oid}");
            let target = AclTarget { source: &source, object: &name, owner, grant_kind: "FOREIGN DATA WRAPPER", what: "foreign-data wrapper" };
            after.extend(acl_statements(s, &roles, &target, blockers)?);
        }
    }
    for r in text_rows(s, "SELECT s.oid, s.srvname, s.srvowner, s.srvtype, s.srvversion, w.fdwname, s.srvacl IS NOT NULL FROM pg_foreign_server s JOIN pg_foreign_data_wrapper w ON w.oid=s.srvfdw ORDER BY s.oid")? {
        let oid = required(&r, 0)?;
        let name = quote_ident(required(&r, 1)?)?;
        let mut clauses = String::new();
        if let Some(kind) = r.get(3).and_then(|v| v.as_deref()) {
            clauses.push_str(&format!(" TYPE {}", quote_literal(kind)?));
        }
        if let Some(version) = r.get(4).and_then(|v| v.as_deref()) {
            clauses.push_str(&format!(" VERSION {}", quote_literal(version)?));
        }
        clauses.push_str(&format!(" FOREIGN DATA WRAPPER {}", quote_ident(required(&r, 5)?)?));
        clauses.push_str(&option_clause(s, &format!("(SELECT srvoptions FROM pg_foreign_server WHERE oid={oid})"))?);
        create.push_str(&format!("CREATE SERVER {name}{clauses};\n"));
        let owner = required(&r, 2)?;
        if owner != OWNER {
            after.push(format!("ALTER SERVER {name} OWNER TO {};\n", quote_ident(role_of(&roles, owner)?)?));
        }
        if required(&r, 6)? == "t" {
            let source = format!("pg_foreign_server f, aclexplode(f.srvacl) a WHERE f.oid={oid}");
            let target = AclTarget { source: &source, object: &name, owner, grant_kind: "FOREIGN SERVER", what: "foreign server" };
            after.extend(acl_statements(s, &roles, &target, blockers)?);
        }
    }
    for r in text_rows(s, "SELECT m.oid, m.umuser, s.srvname FROM pg_user_mapping m JOIN pg_foreign_server s ON s.oid=m.umserver ORDER BY m.oid")? {
        let user = match required(&r, 1)? {
            "0" => "PUBLIC".to_owned(),
            oid => quote_ident(role_of(&roles, oid)?)?,
        };
        let options = option_clause(s, &format!("(SELECT umoptions FROM pg_user_mapping WHERE oid={})", required(&r, 0)?))?;
        create.push_str(&format!("CREATE USER MAPPING FOR {user} SERVER {}{options};\n", quote_ident(required(&r, 2)?)?));
    }
    Ok((create, after))
}

/// The name of a role by its oid, which a catalog row names.
fn role_of<'a>(roles: &'a std::collections::HashMap<String, String>, oid: &str) -> CliResult<&'a str> {
    roles.get(oid).map(String::as_str).ok_or_else(|| CliError::internal("object names a missing role"))
}

/// `ALTER DEFAULT PRIVILEGES` for every `pg_default_acl` row. Objects a reload creates before these
/// statements get the built-in defaults, which the dump reproduces object by object, so each row is
/// written as a REVOKE of everything from PUBLIC and its role, then one GRANT per grantee.
pub(super) fn default_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    let roles = role_names(s)?;
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT d.oid, d.defaclrole, d.defaclnamespace, d.defaclobjtype FROM pg_default_acl d ORDER BY d.oid")? {
        let role = roles.get(required(&r, 1)?).ok_or_else(|| CliError::internal("default privilege names a missing role"))?;
        let role = quote_ident(role)?;
        let scope = match required(&r, 2)? {
            "0" => String::new(),
            oid => {
                let schema = one_row(s, &format!("SELECT nspname FROM pg_namespace WHERE oid={oid}"))?;
                format!(" IN SCHEMA {}", quote_ident(required(&schema, 0)?)?)
            }
        };
        let objects = match required(&r, 3)? {
            "r" => "TABLES",
            "S" => "SEQUENCES",
            "f" => "FUNCTIONS",
            "T" => "TYPES",
            "n" => "SCHEMAS",
            _ => {
                blockers.push(format!("default privileges of role {role} (default ACL)"));
                continue;
            }
        };
        let head = format!("ALTER DEFAULT PRIVILEGES FOR ROLE {role}{scope}");
        statements.push(format!("{head} REVOKE ALL ON {objects} FROM PUBLIC, {role};\n"));
        let source = format!("pg_default_acl d, aclexplode(d.defaclacl) a WHERE d.oid={}", required(&r, 0)?);
        for ((grantee, grantable), mut privileges) in grants(s, &roles, &source, required(&r, 1)?, "default privileges", blockers)? {
            privileges.sort_unstable();
            let option = if grantable { " WITH GRANT OPTION" } else { "" };
            statements.push(format!("{head} GRANT {} ON {objects} TO {grantee}{option};\n", privileges.join(", ")));
        }
    }
    Ok(statements)
}

/// `ALTER SCHEMA ... OWNER TO` and the privileges of the schemas, `public` among them when they are
/// not the ones every new database has.
pub(super) fn schema_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    const PUBLIC_ACL: &str = "{pg_database_owner=UC/pg_database_owner,=U/pg_database_owner}";
    let roles = role_names(s)?;
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT oid, nspname, nspowner, nspacl IS NOT NULL, nspacl::text FROM pg_namespace WHERE nspname NOT IN ('pg_catalog','information_schema') AND nspname NOT LIKE 'pg_toast%' AND nspname NOT LIKE 'pg_temp%' ORDER BY nspname")? {
        let name = required(&r, 1)?;
        let owner = required(&r, 2)?;
        let has_acl = required(&r, 3)? == "t";
        // `public` belongs to pg_database_owner (6171) in a new database, the others to their maker.
        let initial = if name == "public" { "6171" } else { OWNER };
        let initial_acl = if name == "public" { has_acl && r.get(4).and_then(|v| v.as_deref()) == Some(PUBLIC_ACL) } else { !has_acl };
        if owner == initial && initial_acl { continue; }
        let object = quote_ident(name)?;
        if owner != initial {
            let owner_name = roles.get(owner).ok_or_else(|| CliError::internal("schema names a missing owner"))?;
            statements.push(format!("ALTER SCHEMA {object} OWNER TO {};\n", quote_ident(owner_name)?));
        }
        if has_acl && !initial_acl {
            let source = format!("pg_namespace n, aclexplode(n.nspacl) a WHERE n.oid={}", required(&r, 0)?);
            let target = AclTarget { source: &source, object: &object, owner, grant_kind: "SCHEMA", what: "schema" };
            statements.extend(acl_statements(s, &roles, &target, blockers)?);
        }
    }
    Ok(statements)
}

/// `ALTER ... OWNER TO` of the functions, procedures and aggregates whose owner is not the bootstrap
/// superuser. PostgreSQL states it with the routine, so a statement that calls the routine later (a CHECK
/// constraint, say) sees the owner that the source had.
/// `deferred` names the routines that are written after the aggregates and operators, and aggregates
/// are written with them: their owner is set after them, when `after_aggregates` is true. The others
/// have theirs set when it is false.
pub(super) fn routine_owners(s: &mut pgarbor::Session, deferred: &std::collections::HashSet<String>, after_aggregates: bool) -> CliResult<Vec<String>> {
    let roles = role_names(s)?;
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT p.oid, n.nspname, p.proname, p.prokind, p.proowner, pg_get_function_identity_arguments(p.oid) FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE p.oid >= 16384 AND n.nspname NOT IN ('pg_catalog','information_schema') AND p.prokind IN ('f','p','a') AND p.proowner <> 10 ORDER BY p.oid")? {
        // An aggregate is named with ALTER AGGREGATE, and written with the aggregates.
        let aggregate = required(&r, 3)? == "a";
        if (aggregate || deferred.contains(required(&r, 0)?)) != after_aggregates {
            continue;
        }
        let object = format!("{}({})", qualified_name(required(&r, 1)?, required(&r, 2)?)?, required(&r, 5)?);
        let kind = match required(&r, 3)? { "p" => "PROCEDURE", "a" => "AGGREGATE", _ => "FUNCTION" };
        let name = roles.get(required(&r, 4)?).ok_or_else(|| CliError::internal("routine names a missing owner"))?;
        statements.push(format!("ALTER {kind} {object} OWNER TO {};\n", quote_ident(name)?));
    }
    Ok(statements)
}

/// The privileges of the functions, procedures and aggregates whose ACL is set. An aggregate is granted on as
/// a function is. Their owner is set with the routine, by `routine_owners`.
pub(super) fn routine_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    let roles = role_names(s)?;
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT p.oid, n.nspname, p.proname, p.prokind, p.proowner, p.proacl IS NOT NULL, pg_get_function_identity_arguments(p.oid) FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE p.oid >= 16384 AND n.nspname NOT IN ('pg_catalog','information_schema') AND p.prokind IN ('f','p','a') AND (p.proowner <> 10 OR p.proacl IS NOT NULL) ORDER BY p.oid")? {
        let object = format!("{}({})", qualified_name(required(&r, 1)?, required(&r, 2)?)?, required(&r, 6)?);
        let kind = if required(&r, 3)? == "p" { "PROCEDURE" } else { "FUNCTION" };
        let owner = required(&r, 4)?;
        if required(&r, 5)? == "t" {
            let source = format!("pg_proc p, aclexplode(p.proacl) a WHERE p.oid={}", required(&r, 0)?);
            let target = AclTarget { source: &source, object: &object, owner, grant_kind: kind, what: "routine" };
            statements.extend(acl_statements(s, &roles, &target, blockers)?);
        }
    }
    Ok(statements)
}

/// The large objects: their `lo_create` (the schema, which the definitions name), their contents as `lo_put`
/// (the data), and their owner, comment and privileges (the definitions). A data-only dump creates an object
/// only if it does not exist, since a schema restored first has created it already.
pub(super) fn large_objects(s: &mut pgarbor::Session, blockers: &mut Vec<String>, data_only: bool) -> CliResult<(String, String, Vec<String>)> {
    let roles = role_names(s)?;
    let mut creates = String::new();
    let mut contents = String::new();
    let mut definitions = Vec::new();
    for r in text_rows(s, "SELECT m.oid, m.lomowner FROM pg_largeobject_metadata m ORDER BY m.oid")? {
        let oid = required(&r, 0)?;
        if data_only {
            creates.push_str(&format!("SELECT pg_catalog.lo_create({oid}) WHERE NOT EXISTS (SELECT 1 FROM pg_catalog.pg_largeobject_metadata WHERE oid = {oid});\n"));
        } else {
            creates.push_str(&format!("SELECT pg_catalog.lo_create({oid});\n"));
        }
        if let Some(hex) = text_rows(s, &format!("SELECT encode(lo_get({oid}), 'hex')"))?.first().and_then(|row| row.first()).and_then(|v| v.as_deref()).filter(|h| !h.is_empty()) {
            contents.push_str(&format!("SELECT pg_catalog.lo_put({oid}, 0, {});\n", quote_literal(&format!("\\x{hex}"))?));
        }
        let object = oid.to_owned();
        let owner = required(&r, 1)?;
        if owner != OWNER {
            let name = roles.get(owner).ok_or_else(|| CliError::internal("large object names a missing owner"))?;
            definitions.push(format!("ALTER LARGE OBJECT {oid} OWNER TO {};\n", quote_ident(name)?));
        }
        for c in text_rows(s, &format!("SELECT d.description FROM pg_description d WHERE d.classoid=2613 AND d.objoid={oid}"))? {
            definitions.push(format!("COMMENT ON LARGE OBJECT {oid} IS {};\n", quote_literal(required(&c, 0)?)?));
        }
        let source = format!("pg_largeobject_metadata m, aclexplode(m.lomacl) a WHERE m.oid={oid}");
        // An ACL without entries explodes to no rows, yet it takes the owner's rights away.
        if !text_rows(s, &format!("SELECT 1 FROM pg_largeobject_metadata WHERE oid={oid} AND lomacl IS NOT NULL"))?.is_empty() {
            let target = AclTarget { source: &source, object: &object, owner, grant_kind: "LARGE OBJECT", what: "large object" };
            definitions.extend(acl_statements(s, &roles, &target, blockers)?);
        }
    }
    Ok((creates, contents, definitions))
}

/// What an index is told after it is made: that its table is clustered on it, and the statistics targets of its
/// expression columns.
pub(super) fn index_settings(s: &mut pgarbor::Session) -> CliResult<Vec<String>> {
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT n.nspname, t.relname, c.relname FROM pg_index i JOIN pg_class c ON c.oid=i.indexrelid JOIN pg_class t ON t.oid=i.indrelid JOIN pg_namespace n ON n.oid=t.relnamespace WHERE i.indisclustered AND i.indrelid>=16384 ORDER BY i.indexrelid")? {
        let table = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        statements.push(format!("ALTER TABLE {table} CLUSTER ON {};\n", quote_ident(required(&r, 2)?)?));
    }
    for r in text_rows(s, "SELECT n.nspname, c.relname, a.attnum, a.attstattarget FROM pg_attribute a JOIN pg_class c ON c.oid=a.attrelid JOIN pg_namespace n ON n.oid=c.relnamespace WHERE c.oid>=16384 AND c.relkind IN ('i','I') AND a.attstattarget>=0 ORDER BY c.oid, a.attnum")? {
        let index = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        statements.push(format!("ALTER INDEX {index} ALTER COLUMN {} SET STATISTICS {};\n", required(&r, 2)?, required(&r, 3)?));
    }
    Ok(statements)
}

/// The privileges of the languages whose ACL is set, the built-in ones among them.
pub(super) fn language_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    let roles = role_names(s)?;
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT oid, lanname, lanowner FROM pg_language WHERE lanacl IS NOT NULL ORDER BY oid")? {
        let source = format!("pg_language l, aclexplode(l.lanacl) a WHERE l.oid={}", required(&r, 0)?);
        let name = quote_ident(required(&r, 1)?)?;
        let target = AclTarget { source: &source, object: &name, owner: required(&r, 2)?, grant_kind: "LANGUAGE", what: "language" };
        statements.extend(acl_statements(s, &roles, &target, blockers)?);
    }
    Ok(statements)
}
