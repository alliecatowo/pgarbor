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
    for r in text_rows(s, "SELECT objoid FROM pg_description WHERE objoid >= 16384 AND classoid NOT IN (1259, 2615, 2613) ORDER BY objoid")? {
        blockers.push(format!("object oid {} (comment)", required(&r, 0)?));
    }
    Ok(statements)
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
        if required(&r, 2)? != "r" {
            blockers.push(format!("{} (rule on a {}): the printed rule drops its WHERE clause", qualified_name(required(&r, 0)?, required(&r, 1)?)?, if required(&r, 2)? == "v" { "view" } else { "relation" }));
            continue;
        }
        statements.push(format!("{}\n", required(&r, 3)?));
        let state = match required(&r, 4)? { "D" => "DISABLE", "R" => "ENABLE REPLICA", "A" => "ENABLE ALWAYS", _ => continue };
        let table = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        statements.push(format!("ALTER TABLE {table} {state} RULE {};\n", quote_ident(required(&r, 5)?)?));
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
    for r in text_rows(s, "SELECT n.nspname, c.collname, c.collowner, c.collprovider, c.collisdeterministic, c.collcollate, c.collctype, c.colllocale, c.collicurules FROM pg_collation c JOIN pg_namespace n ON n.oid=c.collnamespace WHERE c.oid >= 16384 ORDER BY c.oid")? {
        let name = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        if required(&r, 2)? != OWNER {
            blockers.push(format!("{name} (collation): custom ownership"));
            continue;
        }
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

/// `CREATE AGGREGATE` for the user aggregates. Ordered-set and hypothetical aggregates, moving-
/// aggregate, combine and serial functions, and sort operators are added to `blockers`.
pub(super) fn aggregates(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<String> {
    let mut text = String::new();
    for r in text_rows(s, "SELECT pn.nspname, p.proname, p.proowner, pg_get_function_identity_arguments(p.oid), a.aggkind, a.aggcombinefn, a.aggserialfn, a.aggdeserialfn, a.aggmtransfn, a.aggminvtransfn, a.aggmfinalfn, a.aggsortop, format_type(a.aggtranstype,NULL), tn.nspname, tf.proname, fnn.nspname, ff.proname, a.aggfinalextra, a.aggfinalmodify, a.agginitval, p.proparallel FROM pg_aggregate a JOIN pg_proc p ON p.oid=a.aggfnoid JOIN pg_namespace pn ON pn.oid=p.pronamespace JOIN pg_proc tf ON tf.oid=a.aggtransfn JOIN pg_namespace tn ON tn.oid=tf.pronamespace LEFT JOIN pg_proc ff ON ff.oid=a.aggfinalfn LEFT JOIN pg_namespace fnn ON fnn.oid=ff.pronamespace WHERE p.oid >= 16384 ORDER BY p.oid")? {
        let name = qualified_name(required(&r, 0)?, required(&r, 1)?)?;
        if required(&r, 2)? != OWNER {
            blockers.push(format!("{name} (aggregate): custom ownership"));
            continue;
        }
        if required(&r, 4)? != "n" {
            blockers.push(format!("{name} (aggregate): ordered-set or hypothetical"));
            continue;
        }
        if (5..=10).any(|i| r.get(i).and_then(|v| v.as_deref()).is_some_and(|v| !matches!(v, "0" | "-"))) || r.get(11).and_then(|v| v.as_deref()).is_some_and(|v| !matches!(v, "0" | "-")) {
            blockers.push(format!("{name} (aggregate): moving-aggregate, combine, serial or sort operator"));
            continue;
        }
        let args = required(&r, 3)?;
        let arguments = if args.is_empty() { "*" } else { args };
        let mut options = vec![format!("SFUNC = {}", qualified_name(required(&r, 13)?, required(&r, 14)?)?), format!("STYPE = {}", required(&r, 12)?)];
        if let (Some(schema), Some(function)) = (r.get(15).and_then(|v| v.as_deref()), r.get(16).and_then(|v| v.as_deref())) {
            options.push(format!("FINALFUNC = {}", qualified_name(schema, function)?));
        }
        if required(&r, 17)? == "t" {
            options.push("FINALFUNC_EXTRA".to_owned());
        }
        match required(&r, 18)? {
            "s" => options.push("FINALFUNC_MODIFY = SHAREABLE".to_owned()),
            "w" => options.push("FINALFUNC_MODIFY = READ_WRITE".to_owned()),
            _ => {}
        }
        if let Some(initial) = r.get(19).and_then(|v| v.as_deref()) {
            options.push(format!("INITCOND = {}", quote_literal(initial)?));
        }
        match required(&r, 20)? {
            "s" => options.push("PARALLEL = SAFE".to_owned()),
            "r" => options.push("PARALLEL = RESTRICTED".to_owned()),
            _ => {}
        }
        text.push_str(&format!("CREATE AGGREGATE {name}({arguments}) ({});\n", options.join(", ")));
    }
    Ok(text)
}

/// `CREATE OPERATOR` for the user operators. A commutator or negator that does not exist yet is
/// named as PostgreSQL creates a shell for it, and the shell is filled by its own definition.
pub(super) fn operators(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<String> {
    let mut text = String::new();
    for r in text_rows(s, "SELECT o.oid, n.nspname, o.oprname, o.oprowner, o.oprleft::oid, o.oprright::oid, o.oprcode::oid, o.oprcom::oid, o.oprnegate::oid, o.oprrest::oid, o.oprjoin::oid, o.oprcanhash, o.oprcanmerge FROM pg_operator o JOIN pg_namespace n ON n.oid=o.oprnamespace WHERE o.oid >= 16384 ORDER BY o.oid")? {
        let symbol = format!("{}.{}", quote_ident(required(&r, 1)?)?, required(&r, 2)?);
        if required(&r, 3)? != OWNER {
            blockers.push(format!("{symbol} (operator): custom ownership"));
            continue;
        }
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
fn role_names(s: &mut pgarbor::Session) -> CliResult<std::collections::HashMap<String, String>> {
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
fn acl_statements(s: &mut pgarbor::Session, roles: &std::collections::HashMap<String, String>, source: &str, object: &str, owner: &str, grant_kind: &str, what: &str, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
    let owner_name = match roles.get(owner) {
        Some(name) => quote_ident(name)?,
        None => return Err(CliError::internal("object names a missing owner")),
    };
    let mut statements = vec![format!("REVOKE ALL ON {grant_kind} {object} FROM PUBLIC, {owner_name};\n")];
    // Each grantee's privileges, split by whether they carry the grant option, in the order of the
    // ACL, so that loading builds the entries in the same order.
    let mut grants: Vec<((String, bool), Vec<String>)> = Vec::new();
    for g in text_rows(s, &format!("SELECT a.grantee, a.grantor, a.privilege_type, a.is_grantable FROM {source}"))? {
        if required(&g, 1)? != owner {
            blockers.push(format!("{object} ({what}): privilege granted by a role other than its owner"));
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
    for ((grantee, grantable), mut privileges) in grants {
        privileges.sort_unstable();
        let option = if grantable { " WITH GRANT OPTION" } else { "" };
        statements.push(format!("GRANT {} ON {grant_kind} {object} TO {grantee}{option};\n", privileges.join(", ")));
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
            access.privileges.extend(acl_statements(s, &roles, &source, &object, owner, grant_kind, kind, blockers)?);
        }
    }
    Ok(access)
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
            statements.extend(acl_statements(s, &roles, &source, &object, owner, "SCHEMA", "schema", blockers)?);
        }
    }
    Ok(statements)
}

/// `ALTER ... OWNER TO` of the functions, procedures and aggregates whose owner is not the bootstrap
/// superuser. PostgreSQL states it with the routine, so a statement that calls the routine later (a CHECK
/// constraint, say) sees the owner that the source had.
pub(super) fn routine_owners(s: &mut pgarbor::Session) -> CliResult<Vec<String>> {
    let roles = role_names(s)?;
    let mut statements = Vec::new();
    for r in text_rows(s, "SELECT p.oid, n.nspname, p.proname, p.prokind, p.proowner, pg_get_function_identity_arguments(p.oid) FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE p.oid >= 16384 AND n.nspname NOT IN ('pg_catalog','information_schema') AND p.prokind IN ('f','p','a') AND p.proowner <> 10 ORDER BY p.oid")? {
        let object = format!("{}({})", qualified_name(required(&r, 1)?, required(&r, 2)?)?, required(&r, 5)?);
        let kind = if required(&r, 3)? == "p" { "PROCEDURE" } else { "FUNCTION" };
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
            statements.extend(acl_statements(s, &roles, &source, &object, owner, kind, "routine", blockers)?);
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
            definitions.extend(acl_statements(s, &roles, &source, &object, owner, "LARGE OBJECT", "large object", blockers)?);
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
        statements.extend(acl_statements(s, &roles, &source, &name, required(&r, 2)?, "LANGUAGE", "language", blockers)?);
    }
    Ok(statements)
}
