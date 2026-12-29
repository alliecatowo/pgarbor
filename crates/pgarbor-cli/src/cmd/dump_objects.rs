//! User types, views and materialized views in `pgarbor dump` (lease CLI-26).
//!
//! Types (enum, domain, composite, range) are created after the schemas, each after the types it is
//! made of. Views follow the rows and constraints, each after the views it reads; their definitions
//! are read with an empty search_path, so that every name in them is qualified. Whatever cannot be
//! put in such an order adds a blocker.
use std::collections::{HashMap, HashSet};

use super::dump::{quote_ident, quote_literal, qualified_name, required, text_rows};
use crate::ctx::{CliError, CliResult};

type Row = Vec<Option<String>>;

struct Item {
    oid: String,
    name: String,
    needs: Vec<String>,
    ddl: String,
}

/// Items in an order in which everything an item needs precedes it. `ids` maps an OID to the item
/// that creates it; an item whose needs are never met is reported as a blocker.
fn ordered(items: &[Item], ids: &HashMap<String, String>, what: &str, blockers: &mut Vec<String>) -> Vec<usize> {
    let mut done = HashSet::new();
    let mut order = Vec::new();
    loop {
        let before = order.len();
        for (index, item) in items.iter().enumerate() {
            let ready = |need: &String| ids.get(need).is_some_and(|owner| *owner == item.oid || done.contains(owner));
            if !done.contains(&item.oid) && item.needs.iter().all(ready) {
                done.insert(item.oid.clone());
                order.push(index);
            }
        }
        if order.len() == before {
            break;
        }
    }
    for item in items.iter().filter(|item| !done.contains(&item.oid)) {
        blockers.push(format!("{} ({what}): depends on an object the dump cannot create before it", item.name));
    }
    order
}

/// A built-in object needs no statement.
fn user_oid(oid: &str) -> bool {
    oid.parse::<u32>().is_ok_and(|oid| oid >= 16384)
}

/// `CREATE TYPE` and `CREATE DOMAIN` statements for every user type.
pub(super) fn types(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<String> {
    const USER: &str = "n.nspname NOT IN ('pg_catalog','information_schema') AND n.nspname NOT LIKE 'pg_toast%'";
    for t in text_rows(s, &format!("SELECT n.nspname, t.typname FROM pg_type t JOIN pg_namespace n ON n.oid=t.typnamespace WHERE {USER} AND (t.typtype='p' OR (t.typtype='b' AND t.typelem=0))"))? {
        blockers.push(format!("{} (base or shell type)", qualified_name(required(&t, 0)?, required(&t, 1)?)?));
    }
    // What a domain's default or constraints name besides types.
    let mut domain_uses: HashMap<String, Vec<String>> = HashMap::new();
    let mut domain_blocked = HashSet::new();
    for row in text_rows(s, "SELECT COALESCE(k.contypid, d.objid), d.refclassid, d.refobjid, c.reltype FROM pg_depend d LEFT JOIN pg_constraint k ON d.classid=2606 AND k.oid=d.objid LEFT JOIN pg_class c ON d.refclassid=1259 AND c.oid=d.refobjid AND c.relkind='c' WHERE d.classid=1247 OR (d.classid=2606 AND k.contypid<>0)")? {
        let (owner, class, referenced) = (required(&row, 0)?, required(&row, 1)?, required(&row, 2)?);
        if !user_oid(referenced) || referenced == owner {
            continue;
        }
        // A field of a composite type is named through the type's relation.
        if let Some(composite) = row.get(3).and_then(Option::as_deref) {
            domain_uses.entry(owner.to_owned()).or_default().push(composite.to_owned());
            continue;
        }
        match class {
            "1247" => domain_uses.entry(owner.to_owned()).or_default().push(referenced.to_owned()),
            "1255" | "1259" => {
                domain_blocked.insert(owner.to_owned());
            }
            _ => {}
        }
    }
    let rows = text_rows(s, &format!("SELECT t.oid, n.nspname, t.typname, t.typtype, format_type(t.typbasetype, t.typtypmod), t.typbasetype, t.typdefault, t.typowner, t.typacl, t.typcollation, b.typcollation, t.typarray, t.typrelid FROM pg_type t JOIN pg_namespace n ON n.oid=t.typnamespace LEFT JOIN pg_type b ON b.oid=t.typbasetype LEFT JOIN pg_class c ON c.oid=t.typrelid WHERE {USER} AND (t.typtype IN ('e','d','r') OR (t.typtype='c' AND c.relkind='c')) ORDER BY t.oid"))?;
    let roles = super::dump_extras::role_names(s)?;
    let mut items = Vec::new();
    let mut ids = HashMap::new();
    for row in &rows {
        let oid = required(row, 0)?.to_owned();
        let name = qualified_name(required(row, 1)?, required(row, 2)?)?;
        let kind = required(row, 3)?;
        ids.insert(oid.clone(), oid.clone());
        ids.insert(required(row, 11)?.to_owned(), oid.clone());
        let mut needs = Vec::new();
        let ddl = match kind {
            "e" => {
                let labels = text_rows(s, &format!("SELECT enumlabel FROM pg_enum WHERE enumtypid={oid} ORDER BY enumsortorder"))?;
                let labels = labels.iter().map(|l| quote_literal(required(l, 0)?)).collect::<CliResult<Vec<_>>>()?;
                format!("CREATE TYPE {name} AS ENUM ({});\n", labels.join(", "))
            }
            "d" => domain(s, row, &name, &mut needs, blockers)?,
            "c" => composite(s, required(row, 12)?, &name, &mut needs, blockers)?,
            _ => range(s, &oid, &name, &mut needs, &mut ids, blockers)?,
        };
        let is_domain = kind == "d";
        // Owner and privileges follow the creation, as pg_dump writes them.
        let grant_kind = if is_domain { "DOMAIN" } else { "TYPE" };
        let owner = required(row, 7)?;
        let mut ddl = ddl;
        if owner != "10" {
            let role = roles.get(owner).ok_or_else(|| CliError::internal("type names a missing owner"))?;
            ddl.push_str(&format!("ALTER {grant_kind} {name} OWNER TO {};\n", quote_ident(role)?));
        }
        if row.get(8).is_some_and(Option::is_some) {
            let source = format!("pg_type t, aclexplode(t.typacl) a WHERE t.oid={oid}");
            let target = super::dump_extras::AclTarget { source: &source, object: &name, owner, grant_kind, what: "type" };
            for statement in super::dump_extras::acl_statements(s, &roles, &target, blockers)? {
                ddl.push_str(&statement);
            }
        }
        if is_domain && domain_blocked.contains(&oid) {
            blockers.push(format!("{name} (domain): its default or constraints use a function or relation"));
        }
        if is_domain {
            needs.extend(domain_uses.remove(&oid).unwrap_or_default());
        }
        needs.retain(|need| user_oid(need));
        items.push(Item { oid, name, needs, ddl });
    }
    let order = ordered(&items, &ids, "type", blockers);
    Ok(order.into_iter().map(|index| items[index].ddl.as_str()).collect())
}

fn domain(s: &mut pgarbor::Session, row: &Row, name: &str, needs: &mut Vec<String>, blockers: &mut Vec<String>) -> CliResult<String> {
    let oid = required(row, 0)?;
    needs.push(required(row, 5)?.to_owned());
    if row.get(9) != row.get(10) {
        blockers.push(format!("{name} (domain): non-default collation"));
    }
    let mut ddl = format!("CREATE DOMAIN {name} AS {}", required(row, 4)?);
    if let Some(default) = row.get(6).and_then(Option::as_deref) {
        ddl.push_str(" DEFAULT ");
        ddl.push_str(default);
    }
    ddl.push_str(";\n");
    for c in text_rows(s, &format!("SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE contypid={oid} ORDER BY oid"))? {
        ddl.push_str(&format!("ALTER DOMAIN {name} ADD CONSTRAINT {} {};\n", quote_ident(required(&c, 0)?)?, required(&c, 1)?));
    }
    Ok(ddl)
}

fn composite(s: &mut pgarbor::Session, relation: &str, name: &str, needs: &mut Vec<String>, blockers: &mut Vec<String>) -> CliResult<String> {
    let mut attributes = Vec::new();
    for a in text_rows(s, &format!("SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.atttypid, a.attcollation, t.typcollation FROM pg_attribute a JOIN pg_type t ON t.oid=a.atttypid WHERE a.attrelid={relation} AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum"))? {
        if a.get(3) != a.get(4) {
            blockers.push(format!("{name} (composite type): non-default collation"));
        }
        needs.push(required(&a, 2)?.to_owned());
        attributes.push(format!("{} {}", quote_ident(required(&a, 0)?)?, required(&a, 1)?));
    }
    Ok(format!("CREATE TYPE {name} AS ({});\n", attributes.join(", ")))
}

fn range(s: &mut pgarbor::Session, oid: &str, name: &str, needs: &mut Vec<String>, ids: &mut HashMap<String, String>, blockers: &mut Vec<String>) -> CliResult<String> {
    let rows = text_rows(s, &format!("SELECT r.rngsubtype, format_type(r.rngsubtype, NULL), r.rngcollation, t.typcollation, o.opcdefault, r.rngcanonical::oid, r.rngsubdiff::oid, m.oid, m.typarray, n.nspname, m.typname FROM pg_range r JOIN pg_type t ON t.oid=r.rngsubtype JOIN pg_opclass o ON o.oid=r.rngsubopc JOIN pg_type m ON m.oid=r.rngmultitypid JOIN pg_namespace n ON n.oid=m.typnamespace WHERE r.rngtypid={oid}"))?;
    let row = rows.first().ok_or_else(|| crate::ctx::CliError::internal("range type without a pg_range row"))?;
    needs.push(required(row, 0)?.to_owned());
    ids.insert(required(row, 7)?.to_owned(), oid.to_owned());
    ids.insert(required(row, 8)?.to_owned(), oid.to_owned());
    if row.get(2) != row.get(3) || required(row, 4)? != "t" || required(row, 5)? != "0" || required(row, 6)? != "0" {
        blockers.push(format!("{name} (range type): custom collation, operator class or support function"));
    }
    Ok(format!("CREATE TYPE {name} AS RANGE (subtype = {}, multirange_type_name = {});\n",
        required(row, 1)?, qualified_name(required(row, 9)?, required(row, 10)?)?))
}

/// The statements for views and materialized views: definitions, then `REFRESH` statements.
pub(super) struct Views {
    pub definitions: String,
    pub refreshes: String,
}

/// Whether a populated materialized view can be refreshed right after the dump creates it with no
/// data: PostgreSQL's refresh runs the view's query, which fails at an unpopulated materialized view
/// that the query reads, directly or through plain views (`has not been populated`). A view that
/// cannot be refreshed stays unpopulated in the dump, as PostgreSQL's `pg_dump` makes it. `reads`
/// holds the relations a query reads, not those it only names through a row type.
fn refreshable(
    oid: &str,
    reads: &HashMap<String, Vec<String>>,
    kinds: &HashMap<String, String>,
    populated: &HashSet<String>,
    memo: &mut HashMap<String, bool>,
) -> bool {
    if let Some(known) = memo.get(oid) {
        return *known;
    }
    let ok = populated.contains(oid) && reads_refreshable(oid, reads, kinds, populated, memo);
    memo.insert(oid.to_owned(), ok);
    ok
}

/// Whether every materialized view that the query of `oid` reads can be refreshed.
fn reads_refreshable(
    oid: &str,
    reads: &HashMap<String, Vec<String>>,
    kinds: &HashMap<String, String>,
    populated: &HashSet<String>,
    memo: &mut HashMap<String, bool>,
) -> bool {
    reads.get(oid).into_iter().flatten().all(|need| match kinds.get(need).map(String::as_str) {
        Some("m") => refreshable(need, reads, kinds, populated, memo),
        Some("v") => reads_refreshable(need, reads, kinds, populated, memo),
        _ => true,
    })
}

pub(super) fn views(s: &mut pgarbor::Session, relations: &[Row], owners: &HashMap<String, String>, blockers: &mut Vec<String>) -> CliResult<Views> {
    let mut kinds = HashMap::new();
    for r in relations {
        kinds.insert(required(r, 0)?.to_owned(), required(r, 3)?.to_owned());
    }
    let is_view = |oid: &str| matches!(kinds.get(oid).map(String::as_str), Some("v" | "m"));
    // A view's OID and the OID of its row type both stand for the view.
    let mut ids = HashMap::new();
    for row in text_rows(s, "SELECT c.oid, c.reltype, t.typarray FROM pg_class c JOIN pg_type t ON t.oid=c.reltype WHERE c.relkind IN ('v','m')")? {
        let view = required(&row, 0)?;
        for slot in 0..3 {
            ids.insert(required(&row, slot)?.to_owned(), view.to_owned());
        }
    }
    // (The internal dependency of a view's `_RETURN` rule on its view is left out below.)
    // The relation that each column default belongs to. A view's default depends on that view itself.
    let default_owner: HashMap<String, String> = text_rows(s, "SELECT oid, adrelid FROM pg_attrdef")?
        .into_iter().map(|r| Ok((required(&r, 0)?.to_owned(), required(&r, 1)?.to_owned()))).collect::<CliResult<_>>()?;
    // `needs` orders the definitions: a row type counts too. `reads` holds the relations a definition
    // reads, which alone decide whether a materialized view can be refreshed.
    let mut needs: HashMap<String, Vec<String>> = HashMap::new();
    let mut reads: HashMap<String, Vec<String>> = HashMap::new();
    for row in text_rows(s, "SELECT classid, objid, refobjid, refclassid FROM pg_depend WHERE refclassid IN (1259, 1247) AND deptype <> 'i'")? {
        let (class, object, referenced, referenced_class) = (required(&row, 0)?, required(&row, 1)?, required(&row, 2)?, required(&row, 3)?);
        let Some(view) = ids.get(referenced) else { continue };
        if matches!(class, "1259" | "2618") && is_view(object) {
            if view != object {
                needs.entry(object.to_owned()).or_default().push(view.clone());
                if referenced_class == "1259" {
                    reads.entry(object.to_owned()).or_default().push(view.clone());
                }
            } else {
                // The view's definition reads the view itself. A plain CREATE VIEW cannot recreate it.
                blockers.push(format!("view oid {object} (view): its definition reads the view itself"));
            }
        } else if matches!(class, "1255" | "2606") || (class == "2604" && default_owner.get(object).is_none_or(|owner| owner != referenced))
            || (class == "1259" && kinds.get(object).is_some_and(|k| k == "r")) {
            blockers.push(format!("object oid {object}: uses a view, which the dump creates later"));
        }
    }
    // A view's column defaults are set once the view exists (see dump::view_column_defaults).
    for d in text_rows(s, "SELECT adrelid FROM pg_attrdef")? {
        if kinds.get(required(&d, 0)?).is_some_and(|k| k == "m") {
            blockers.push(format!("view oid {} (materialized view): column default", required(&d, 0)?));
        }
    }
    let populated: HashSet<String> = text_rows(s, "SELECT oid FROM pg_class WHERE relkind='m' AND relispopulated")?
        .into_iter().filter_map(|r| r.into_iter().next().flatten()).collect();
    let mut items = Vec::new();
    s.simple_query("SET search_path = ''")?;
    for r in relations {
        let (oid, kind) = (required(r, 0)?, required(r, 3)?);
        if !is_view(oid) {
            continue;
        }
        let name = qualified_name(required(r, 1)?, required(r, 2)?)?;
        let rows = text_rows(s, &format!("SELECT pg_catalog.pg_get_viewdef({oid}::pg_catalog.oid)"))?;
        let definition = rows.first().map(|row| required(row, 0)).transpose()?
            .ok_or_else(|| crate::ctx::CliError::internal("view without a definition"))?;
        let definition = definition.strip_suffix(';').unwrap_or(definition);
        let oid_num = oid.parse::<u32>().map_err(|_| CliError::internal("invalid view oid"))?;
        let opts = super::dump::reloptions_clause(s, oid_num)?;
        let ddl = if kind == "m" {
            format!("CREATE MATERIALIZED VIEW {name}{opts} AS\n{definition}\n  WITH NO DATA;\n")
        } else {
            format!("CREATE VIEW {name}{opts} AS\n{definition};\n")
        };
        items.push(Item { oid: oid.to_owned(), name, needs: needs.remove(oid).unwrap_or_default(), ddl });
    }
    s.simple_query("RESET search_path")?;
    let ids: HashMap<String, String> = items.iter().map(|i| (i.oid.clone(), i.oid.clone())).collect();
    let mut memo = HashMap::new();
    let mut out = Views { definitions: String::new(), refreshes: String::new() };
    for index in ordered(&items, &ids, "view", blockers) {
        let item = &items[index];
        out.definitions.push_str(&item.ddl);
        let oid = &item.oid;
        // Before the indexes, whose expressions run as the owner.
        if let Some(owner) = owners.get(oid) {
            out.definitions.push_str(owner);
        }
        for i in text_rows(s, &format!("SELECT pg_get_indexdef(indexrelid) FROM pg_index WHERE indrelid={oid} ORDER BY indexrelid"))? {
            out.definitions.push_str(&format!("{};\n", required(&i, 0)?));
        }
        if refreshable(oid, &reads, &kinds, &populated, &mut memo) {
            out.refreshes.push_str(&format!("REFRESH MATERIALIZED VIEW {};\n", item.name));
        }
    }
    Ok(out)
}
