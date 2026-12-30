use super::{nsname, nsname_or_temp, qi, qual};
use crate::describe;
use crate::env::CatalogEnv;
use crate::model::{ObjClass, ObjectAddress, RelKind};
use crate::snapshot::CatalogSnapshot;
use pgarbor_common::{Oid, Result};
use pgarbor_types::catalog_data;
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::TypeEnv;

/// The `pg_identify_object` columns of an existing object plus its `getObjectTypeDescription` word,
/// as event-trigger listings (`pg_event_trigger_dropped_objects`, `pg_event_trigger_ddl_commands`) use them.
pub struct ObjectIdentity {
    pub type_word: &'static str,
    pub schema: Option<String>,
    pub name: Option<String>,
    pub identity: String,
    pub names: Vec<String>,
    pub args: Vec<String>,
}

/// Identity of `addr` as seen in `env`; `Ok(None)` if the object does not exist there.
pub fn object_identity(env: &CatalogEnv, addr: &ObjectAddress) -> Result<Option<ObjectIdentity>> {
    let Some(ty) = describe::type_description(env, addr)? else { return Ok(None) };
    Ok(identify(env, addr)?.map(|i| ObjectIdentity {
        type_word: ty,
        schema: i.schema,
        name: i.name,
        identity: i.identity,
        names: i.names,
        args: i.args,
    }))
}

/// Identity columns of an existing object.
pub(super) struct Ident {
    pub(super) schema: Option<String>,
    pub(super) name: Option<String>,
    pub(super) identity: String,
    pub(super) names: Vec<String>,
    pub(super) args: Vec<String>,
}

/// The identity of a rule or policy: `name on schema.table`.
fn relation_member(env: &CatalogEnv, namespace: Oid, table: &str, name: &str) -> Result<Ident> {
    let schema = nsname_or_temp(env, namespace);
    Ok(Ident {
        schema: None,
        name: None,
        identity: format!("{} on {}", qi(name)?, qual(&schema, table)?),
        names: vec![schema, table.to_string(), name.to_string()],
        args: Vec::new(),
    })
}

/// `getObjectTypeDescription` for an object that does not exist.
pub(super) fn missing_type_word(class: ObjClass) -> &'static str {
    match class {
        ObjClass::Relation => "relation",
        ObjClass::Proc => "routine",
        ObjClass::Rewrite => "rule",
        ObjClass::ForeignServer => "server",
        other => crate::ownership::class_word(other),
    }
}

/// `format_type_be_qualified`: catalog types print their SQL name, others `schema.name`.
fn type_identity(env: &CatalogEnv, oid: Oid) -> Result<String> {
    let Some(info) = env.type_info(oid) else { return Ok(oid.to_string()) };
    if info.is_array() {
        return Ok(format!("{}[]", type_identity(env, info.elem)?));
    }
    if info.namespace == crate::builtin::PG_CATALOG_NAMESPACE {
        // `format_type_be_qualified`: only the SQL-standard spellings stay unqualified.
        const SPELLED: [&str; 16] = [
            "bit", "bool", "bpchar", "float4", "float8", "int2", "int4", "int8", "numeric", "interval", "time",
            "timestamp", "timestamptz", "timetz", "varbit", "varchar",
        ];
        if SPELLED.contains(&&*info.name) {
            return pgarbor_types::names::format_type(env, oid, -1);
        }
        return qual("pg_catalog", &info.name);
    }
    qual(&nsname_or_temp(env, info.namespace), &info.name)
}

/// A cast's type in its identity: built-in types are always schema-qualified (`pg_catalog.date`), keyword
/// types keep their keyword (`integer`).
fn cast_type_identity(env: &CatalogEnv, oid: Oid) -> Result<String> {
    let Some(info) = env.type_info(oid) else { return Ok(oid.to_string()) };
    if info.namespace == crate::builtin::PG_CATALOG_NAMESPACE {
        return pgarbor_types::names::format_type_be_qualified(env, oid);
    }
    if info.is_array() {
        return Ok(format!("{}[]", cast_type_identity(env, info.elem)?));
    }
    qual(&nsname_or_temp(env, info.namespace), &info.name)
}

fn simple_ident(schema: Option<String>, name: &str) -> Result<Ident> {
    Ok(Ident {
        schema,
        name: Some(name.to_string()),
        identity: qi(name)?,
        names: vec![name.to_string()],
        args: Vec::new(),
    })
}

/// An object whose name is unique in its schema.
fn schema_ident(env: &CatalogEnv, namespace: Oid, name: &str) -> Result<Ident> {
    let schema = nsname_or_temp(env, namespace);
    Ok(Ident {
        schema: Some(nsname(env, namespace)),
        name: Some(name.to_string()),
        identity: qual(&schema, name)?,
        names: vec![schema, name.to_string()],
        args: Vec::new(),
    })
}

/// PG `getOpFamilyIdentity`. The access method is printed without quotes here, as PostgreSQL does.
fn opfamily_ident(env: &CatalogEnv, oid: Oid) -> Result<Option<Ident>> {
    let Some(family) = env.opfamily_info(oid) else { return Ok(None) };
    let Some(method) = env.access_method_display_name(family.method) else { return Ok(None) };
    let mut ident = schema_ident(env, family.namespace, &family.name)?;
    ident.identity = format!("{} USING {method}", ident.identity);
    ident.names.insert(0, method);
    Ok(Some(ident))
}

/// Member `number` (an operator or a support function, as `word` says) of an operator family.
fn family_member_ident(env: &CatalogEnv, family: Oid, word: &str, number: i16, types: [Oid; 2]) -> Result<Option<Ident>> {
    let Some(family) = opfamily_ident(env, family)? else { return Ok(None) };
    let args = vec![type_identity(env, types[0])?, type_identity(env, types[1])?];
    let mut names = family.names;
    names.push(number.to_string());
    Ok(Some(Ident {
        schema: None,
        name: None,
        identity: format!("{word} {number} ({}) of {}", args.join(", "), family.identity),
        names,
        args,
    }))
}

fn identify_relation(env: &CatalogEnv, snap: &CatalogSnapshot, addr: &ObjectAddress) -> Result<Option<Ident>> {
    let Some((ns, name, _)) = snap.class_identity(addr.oid) else { return Ok(None) };
    let schema = nsname_or_temp(env, ns);
    let name = name.to_string();
    let rel = qual(&schema, &name)?;
    if addr.sub_id == 0 {
        return Ok(Some(Ident {
            schema: Some(nsname(env, ns)),
            name: Some(name.clone()),
            identity: rel,
            names: vec![schema, name],
            args: Vec::new(),
        }));
    }
    let col = i16::try_from(addr.sub_id)
        .ok()
        .and_then(|n| snap.relation(addr.oid).and_then(|r| r.column(n)))
        .filter(|c| !c.dropped);
    let Some(col) = col else { return Ok(None) };
    Ok(Some(Ident {
        schema: Some(nsname(env, ns)),
        name: Some(name.clone()),
        identity: format!("{rel}.{}", qi(&col.name)?),
        names: vec![schema, name, col.name.clone()],
        args: Vec::new(),
    }))
}

fn identify_publication_member(snap: &CatalogSnapshot, addr: &ObjectAddress) -> Result<Option<Ident>> {
    let row = if addr.class == ObjClass::PublicationRel {
        let found = snap.publication_rels().into_iter().find(|p| p.oid == addr.oid);
        found.and_then(|row| {
            let relation = snap.relation(row.relid)?;
            let schema = snap.namespace(relation.namespace)?.name.clone();
            Some((row.publication, vec![schema, relation.name.clone()]))
        })
    } else {
        let found = snap.publication_schemas().into_iter().find(|p| p.oid == addr.oid);
        found.and_then(|row| Some((row.publication, vec![snap.namespace(row.schema)?.name.clone()])))
    };
    let Some((publication, names)) = row else { return Ok(None) };
    let Some(pubname) = snap.publications().into_iter().find(|p| p.oid == publication).map(|p| p.name.clone()) else {
        return Ok(None);
    };
    let quoted = names.iter().map(|n| quote_identifier(n)).collect::<Result<Vec<_>>>()?.join(".");
    Ok(Some(Ident {
        schema: None,
        name: None,
        identity: format!("{quoted} in publication {pubname}"),
        names,
        args: vec![pubname],
    }))
}

fn identify_constraint(env: &CatalogEnv, snap: &CatalogSnapshot, oid: Oid) -> Result<Option<Ident>> {
    let Some(c) = snap.constraint(oid) else { return Ok(None) };
    let schema = nsname(env, c.namespace);
    let (owner_schema, owner_name) = if c.table != 0 {
        match snap.class_identity(c.table) {
            Some((ns, n, _)) => (nsname_or_temp(env, ns), n.to_string()),
            None => return Ok(None),
        }
    } else {
        match env.type_info(c.domain) {
            Some(t) => (nsname_or_temp(env, t.namespace), t.name.to_string()),
            None => return Ok(None),
        }
    };
    Ok(Some(Ident {
        schema: Some(schema),
        // Constraint names are not unique in a schema, so PG reports no object name.
        name: None,
        identity: format!("{} on {}", qi(&c.name)?, qual(&owner_schema, &owner_name)?),
        // A domain constraint is addressed by the domain's type name and its own name.
        names: match c.table {
            0 => vec![qual(&owner_schema, &owner_name)?],
            _ => vec![owner_schema, owner_name, c.name.clone()],
        },
        args: match c.table {
            0 => vec![c.name.clone()],
            _ => Vec::new(),
        },
    }))
}

fn identify_attr_default(env: &CatalogEnv, snap: &CatalogSnapshot, oid: Oid) -> Result<Option<Ident>> {
    for r in snap.user_relations() {
        for c in &r.columns {
            if c.dropped || c.default.as_ref().map(|d| d.oid) != Some(oid) {
                continue;
            }
            let schema = nsname_or_temp(env, r.namespace);
            return Ok(Some(Ident {
                schema: None,
                name: None,
                identity: format!("for {}.{}", qual(&schema, &r.name)?, qi(&c.name)?),
                names: vec![schema, r.name.clone(), c.name.clone()],
                args: Vec::new(),
            }));
        }
    }
    Ok(None)
}

fn identify_proc(env: &CatalogEnv, snap: &CatalogSnapshot, oid: Oid) -> Result<Option<Ident>> {
    let (ns, name, arg_types) = if let Some(f) = snap.function(oid) {
        (f.namespace, f.name.clone(), f.in_arg_types())
    } else if let Some(p) = catalog_data::builtin_proc(oid) {
        (p.namespace, p.name.to_string(), p.arg_types.to_vec())
    } else {
        return Ok(None);
    };
    let schema = nsname(env, ns);
    let mut args = Vec::with_capacity(arg_types.len());
    for t in arg_types {
        args.push(type_identity(env, t)?);
    }
    Ok(Some(Ident {
        schema: Some(schema.clone()),
        name: None,
        identity: format!("{}({})", qual(&schema, &name)?, args.join(",")),
        names: vec![nsname_or_temp(env, ns), name],
        args,
    }))
}

fn identify_rewrite(env: &CatalogEnv, snap: &CatalogSnapshot, oid: Oid) -> Result<Option<Ident>> {
    if let Some((rel, rule)) = describe::user_rule(snap, oid) {
        return Ok(Some(relation_member(env, rel.namespace, &rel.name, &rule.name)?));
    }
    let Some(r) = snap.relation(oid) else { return Ok(None) };
    if !matches!(r.kind, RelKind::View | RelKind::MatView) {
        return Ok(None);
    }
    let schema = nsname_or_temp(env, r.namespace);
    Ok(Some(Ident {
        schema: None,
        name: None,
        identity: format!("\"_RETURN\" on {}", qual(&schema, &r.name)?),
        names: vec![schema, r.name.clone(), "_RETURN".to_string()],
        args: Vec::new(),
    }))
}

fn identify_default_acl(snap: &CatalogSnapshot, oid: Oid) -> Result<Option<Ident>> {
    let Some(d) = snap.default_acls().find(|d| d.oid == oid) else { return Ok(None) };
    let Some(role) = snap.role_name(d.role) else { return Ok(None) };
    // The identity calls tables `tables`; only the description says `relations`.
    let kind = match d.objtype {
        b'r' => "tables",
        other => describe::default_acl_objects(other),
    };
    let mut identity = format!("for role {}", qi(role)?);
    let mut names = vec![role.to_string()];
    if let Some(ns) = snap.namespace(d.namespace) {
        identity.push_str(&format!(" in schema {}", qi(&ns.name)?));
        names.push(ns.name.clone());
    }
    identity.push_str(&format!(" on {kind}"));
    Ok(Some(Ident { schema: None, name: None, identity, names, args: vec![char::from(d.objtype).to_string()] }))
}

fn identify_operator(env: &CatalogEnv, oid: Oid) -> Result<Option<Ident>> {
    let Some(op) = env.operator_info(oid) else { return Ok(None) };
    let mut args = Vec::with_capacity(2);
    for operand in [op.left, op.right].into_iter().filter(|t| *t != 0) {
        args.push(type_identity(env, operand)?);
    }
    let signature = if op.left == 0 { format!("NONE,{}", args.join(",")) } else { args.join(",") };
    Ok(Some(Ident {
        schema: Some(nsname(env, op.namespace)),
        name: None,
        identity: format!("{}.{}({signature})", qi(&nsname_or_temp(env, op.namespace))?, op.name),
        names: vec![nsname_or_temp(env, op.namespace), op.name],
        args,
    }))
}

pub(super) fn identify(env: &CatalogEnv, addr: &ObjectAddress) -> Result<Option<Ident>> {
    let snap = env.snapshot();
    match addr.class {
        ObjClass::Relation => identify_relation(env, snap, addr),
        ObjClass::Type => {
            let Some(info) = env.type_info(addr.oid) else { return Ok(None) };
            let ident = type_identity(env, addr.oid)?;
            Ok(Some(Ident {
                schema: Some(nsname(env, info.namespace)),
                name: Some(info.name.to_string()),
                identity: ident.clone(),
                names: vec![ident],
                args: Vec::new(),
            }))
        }
        ObjClass::EventTrigger => {
            let Some(name) = snap.event_triggers().find(|t| t.oid == addr.oid).map(|t| t.name.clone()) else {
                return Ok(None);
            };
            Ok(Some(Ident {
                schema: None,
                name: Some(name.clone()),
                identity: quote_identifier(&name)?,
                names: vec![name],
                args: Vec::new(),
            }))
        }
        ObjClass::Publication => {
            let Some(name) = snap.publications().into_iter().find(|p| p.oid == addr.oid).map(|p| p.name.clone()) else {
                return Ok(None);
            };
            Ok(Some(Ident {
                schema: None,
                name: Some(name.clone()),
                identity: quote_identifier(&name)?,
                names: vec![name],
                args: Vec::new(),
            }))
        }
        ObjClass::Subscription => {
            let Some(name) = snap.subscriptions().into_iter().find(|s| s.oid == addr.oid).map(|s| s.name.clone()) else {
                return Ok(None);
            };
            Ok(Some(Ident {
                schema: None,
                name: Some(name.clone()),
                identity: quote_identifier(&name)?,
                names: vec![name],
                args: Vec::new(),
            }))
        }
        ObjClass::PublicationRel | ObjClass::PublicationNamespace => identify_publication_member(snap, addr),
        ObjClass::Transform => {
            let Some(t) = snap.transform(addr.oid) else { return Ok(None) };
            let type_name = type_identity(env, t.type_oid)?;
            let lang = snap.language(t.language).map(|l| l.name).unwrap_or_default();
            Ok(Some(Ident {
                schema: None,
                name: None,
                identity: format!("for {type_name} language {lang}"),
                names: vec![type_name],
                args: vec![lang],
            }))
        }
        ObjClass::Namespace => match snap.namespace(addr.oid) {
            Some(n) => {
                let ident = simple_ident(None, &nsname_or_temp(env, addr.oid))?;
                Ok(Some(Ident { name: Some(n.name.clone()), ..ident }))
            }
            None => Ok(None),
        },
        ObjClass::Role => match snap.role_name(addr.oid) {
            Some(n) => Ok(Some(simple_ident(None, n)?)),
            None => Ok(None),
        },
        ObjClass::Database => match snap.database(addr.oid) {
            Some(d) => Ok(Some(simple_ident(None, &d.name)?)),
            None => Ok(None),
        },
        ObjClass::Constraint => identify_constraint(env, snap, addr.oid),
        ObjClass::AttrDefault => identify_attr_default(env, snap, addr.oid),
        ObjClass::Proc => identify_proc(env, snap, addr.oid),
        ObjClass::Policy => {
            let Some((rel, policy)) = describe::user_policy(snap, addr.oid) else { return Ok(None) };
            Ok(Some(relation_member(env, rel.namespace, &rel.name, &policy.name)?))
        }
        ObjClass::Rewrite => identify_rewrite(env, snap, addr.oid),
        ObjClass::TsConfig => env.ts_config_by_oid(addr.oid).map(|c| schema_ident(env, c.namespace, &c.name)).transpose(),
        ObjClass::Trigger => {
            let Some(t) = snap.trigger(addr.oid) else { return Ok(None) };
            let Some((ns, table, _)) = snap.class_identity(t.relation) else { return Ok(None) };
            let schema = nsname_or_temp(env, ns);
            Ok(Some(Ident {
                schema: None,
                name: None,
                identity: format!("{} on {}", qi(&t.name)?, qual(&schema, table)?),
                names: vec![schema, table.to_string(), t.name.clone()],
                args: Vec::new(),
            }))
        }
        ObjClass::Statistic => env.snapshot().statistic_ext(addr.oid).map(|s| schema_ident(env, s.namespace, &s.name)).transpose(),
        ObjClass::TsParser => env.ts_parser_by_oid(addr.oid).map(|p| schema_ident(env, p.namespace, &p.name)).transpose(),
        ObjClass::TsTemplate => env.ts_template_by_oid(addr.oid).map(|t| schema_ident(env, t.namespace, &t.name)).transpose(),
        ObjClass::TsDictionary => env.ts_dict_by_oid(addr.oid).map(|d| schema_ident(env, d.namespace, &d.name)).transpose(),
        ObjClass::ForeignDataWrapper => match snap.foreign_wrapper(addr.oid) {
            Some(w) => Ok(Some(simple_ident(None, &w.name)?)),
            None => Ok(None),
        },
        ObjClass::ForeignServer => match snap.foreign_server(addr.oid) {
            Some(s) => Ok(Some(simple_ident(None, &s.name)?)),
            None => Ok(None),
        },
        ObjClass::UserMapping => Ok(crate::ext::user_mapping_identity(env, addr.oid).map(|(user, server)| Ident {
            schema: None,
            name: None,
            // PostgreSQL quotes neither name here.
            identity: format!("{user} on server {server}"),
            names: vec![user],
            args: vec![server],
        })),
        ObjClass::ParameterAcl => Ok(env.snapshot().data().parameter_acls.get(&addr.oid).map(|p| Ident {
            schema: None,
            identity: p.name.clone(),
            name: None,
            names: vec![p.name.clone()],
            args: Vec::new(),
        })),
        ObjClass::DefaultAcl => identify_default_acl(snap, addr.oid),
        ObjClass::Collation => env.collation_info(addr.oid).map(|c| schema_ident(env, c.namespace, &c.name)).transpose(),
        ObjClass::Conversion => env.conversion_info(addr.oid).map(|c| schema_ident(env, c.namespace, &c.name)).transpose(),
        ObjClass::Operator => identify_operator(env, addr.oid),
        ObjClass::Cast => {
            let Some(cast) = env.cast_info(addr.oid) else { return Ok(None) };
            // PG `getObjectIdentity` for a cast formats both types with format_type_be_qualified.
            let (source, target) = (cast_type_identity(env, cast.source)?, cast_type_identity(env, cast.target)?);
            Ok(Some(Ident {
                schema: None,
                name: None,
                identity: format!("({source} AS {target})"),
                names: vec![source],
                args: vec![target],
            }))
        }
        ObjClass::Language => snap.language(addr.oid).map(|l| simple_ident(None, &l.name)).transpose(),
        ObjClass::AccessMethod => {
            env.access_method_display_name(addr.oid).map(|name| simple_ident(None, &name)).transpose()
        }
        ObjClass::Extension => {
            let builtin = || snap.builtin_extensions().find(|e| e.oid == addr.oid).map(|e| e.name.to_string());
            let name = snap.user_extension(addr.oid).map(|e| e.name.clone()).or_else(builtin);
            name.map(|name| simple_ident(None, &name)).transpose()
        }
        ObjClass::Tablespace => snap.tablespace(addr.oid).map(|t| simple_ident(None, &t.name)).transpose(),
        ObjClass::LargeObject => Ok(Some({ let oid = addr.oid.to_string(); Ident { schema: None, name: None, identity: oid.clone(), names: vec![oid], args: Vec::new() } })),
        ObjClass::OpFamily => opfamily_ident(env, addr.oid),
        ObjClass::OpClass => {
            let Some(class) = env.opclass_info(addr.oid) else { return Ok(None) };
            let Some(method) = env.access_method_display_name(class.method) else { return Ok(None) };
            let mut ident = schema_ident(env, class.namespace, &class.name)?;
            ident.identity = format!("{} USING {}", ident.identity, qi(&method)?);
            ident.names.insert(0, method);
            Ok(Some(ident))
        }
        ObjClass::AmOp => match env.amop_row(addr.oid) {
            Some((family, row)) => family_member_ident(env, family, "operator", row.strategy, [row.lefttype, row.righttype]),
            None => Ok(None),
        },
        ObjClass::AmProc => match env.amproc_row(addr.oid) {
            Some((family, row)) => family_member_ident(env, family, "function", row.procnum, [row.lefttype, row.righttype]),
            None => Ok(None),
        },
    }
}
