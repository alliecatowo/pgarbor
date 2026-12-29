//! Ownership, ACL/privilege, default privilege, foreign-data, large object and index setting
//! statements for the dump.
use super::super::dump::{qualified_name, quote_ident, quote_literal, required, text_rows};
use super::{one_row, OWNER};
use crate::ctx::{CliError, CliResult};

/// The roles by oid, for the names that owners, grantees and policies are written with.
pub(in crate::cmd) fn role_names(s: &mut pgarbor::Session) -> CliResult<std::collections::HashMap<String, String>> {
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
pub(in crate::cmd) struct AclTarget<'a> {
    pub(in crate::cmd) source: &'a str,
    pub(in crate::cmd) object: &'a str,
    pub(in crate::cmd) owner: &'a str,
    pub(in crate::cmd) grant_kind: &'a str,
    pub(in crate::cmd) what: &'a str,
}

pub(in crate::cmd) fn acl_statements(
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
pub(in crate::cmd) fn column_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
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
pub(in crate::cmd) struct RelationAccess {
    /// Of tables and sequences.
    pub owners: Vec<String>,
    /// Of views and materialized views, by OID, to go with their definitions.
    pub view_owners: std::collections::HashMap<String, String>,
    pub privileges: Vec<String>,
}

/// `ALTER ... OWNER TO` and the privileges of the user relations whose owner is not the bootstrap
/// superuser or whose ACL is set. Indexes follow their table, so they have no statements of their own.
pub(in crate::cmd) fn relation_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<RelationAccess> {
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
pub(in crate::cmd) fn foreign_servers(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<(String, Vec<String>)> {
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
pub(in crate::cmd) fn role_of<'a>(roles: &'a std::collections::HashMap<String, String>, oid: &str) -> CliResult<&'a str> {
    roles.get(oid).map(String::as_str).ok_or_else(|| CliError::internal("object names a missing role"))
}

/// `ALTER DEFAULT PRIVILEGES` for every `pg_default_acl` row. Objects a reload creates before these
/// statements get the built-in defaults, which the dump reproduces object by object, so each row is
/// written as a REVOKE of everything from PUBLIC and its role, then one GRANT per grantee.
pub(in crate::cmd) fn default_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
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
pub(in crate::cmd) fn schema_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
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
pub(in crate::cmd) fn routine_owners(s: &mut pgarbor::Session, deferred: &std::collections::HashSet<String>, after_aggregates: bool) -> CliResult<Vec<String>> {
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
pub(in crate::cmd) fn routine_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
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
pub(in crate::cmd) fn large_objects(s: &mut pgarbor::Session, blockers: &mut Vec<String>, data_only: bool) -> CliResult<(String, String, Vec<String>)> {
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
pub(in crate::cmd) fn index_settings(s: &mut pgarbor::Session) -> CliResult<Vec<String>> {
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
pub(in crate::cmd) fn language_privileges(s: &mut pgarbor::Session, blockers: &mut Vec<String>) -> CliResult<Vec<String>> {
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
