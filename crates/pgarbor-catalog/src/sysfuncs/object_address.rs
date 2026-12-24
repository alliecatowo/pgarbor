//! `pg_get_object_address(type, names, args)` (PG `objectaddress.c`): check the shape of the two
//! lists for the object type, then look the object up as the statements naming it do.

use crate::ddl::seclabel::SEQUENCE_COLUMNS;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::catalog_data::ProcKind;
use pgarbor_types::names::{display_name, parse_type_string};
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::Datum;

use super::info::{resolve_relation_text, OBJECT_TYPE_WORDS};
use crate::ddl::ext_spec::QName;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::{SYSTEM_COLUMNS, ObjClass, ObjectAddress, RelKind};

/// Words of `pg_get_object_address` that name something PostgreSQL has no address for.
const UNSUPPORTED_WORDS: &[&str] = &[
    "toast table", "composite type", "index column", "sequence column", "toast table column", "view column",
    "materialized view column", "composite type column", "role membership",
];

/// `pg_largeobject`; large objects live in the key-value store, so the executor looks them up.
pub const LARGE_OBJECT_WORD: &str = "large object";

fn invalid(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message.into())
}

fn undefined(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, message.into())
}

fn record(classid: Oid, oid: Oid, sub_id: i32) -> Datum {
    Datum::Record(vec![Datum::Oid(classid), Datum::Oid(oid), Datum::Int4(sub_id)])
}

fn address(class: ObjClass, oid: Oid) -> Datum {
    record(class.classid(), oid, 0)
}

fn texts(value: &Datum) -> Result<Vec<String>> {
    let Datum::Array(array) = value else { return Err(invalid("argument must be a text array")) };
    array
        .items
        .iter()
        .map(|item| match item {
            Datum::Text(s) => Ok(s.clone()),
            _ => Err(invalid("name or argument lists may not contain nulls")),
        })
        .collect()
}

/// `NameListToString`.
fn dotted(parts: &[String]) -> String {
    parts.join(".")
}

/// `DeconstructQualifiedName`.
fn qname(parts: &[String]) -> Result<QName> {
    match parts {
        [name] => Ok(QName::new(None, name.clone())),
        [schema, name] => Ok(QName::new(Some(schema.clone()), name.clone())),
        [_, _, _] => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("cross-database references are not implemented: {}", dotted(parts)),
        )),
        _ => Err(PgError::new(
            SqlState::SYNTAX_ERROR,
            format!("improper qualified name (too many dotted names): {}", dotted(parts)),
        )),
    }
}

fn relation(env: &CatalogEnv, parts: &[String]) -> Result<(Oid, RelKind)> {
    let quoted = parts.iter().map(|p| quote_identifier(p)).collect::<Result<Vec<_>>>()?;
    let (oid, name) = resolve_relation_text(env, &quoted.join("."))?;
    let kind = env.snapshot().class_identity(oid).map(|(_, _, kind)| kind);
    kind.map(|kind| (oid, kind)).ok_or_else(|| errors::relation_does_not_exist(None, &name))
}

/// The attribute number of the column the last name is, with the relation the others name.
fn column(env: &CatalogEnv, names: &[String]) -> Result<(Oid, i16)> {
    let [rest @ .., column] = names else { return Err(invalid("column name must be qualified")) };
    if rest.is_empty() {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "column name must be qualified"));
    }
    let (oid, _) = relation(env, rest)?;
    let number = env
        .snapshot()
        .relation(oid)
        .and_then(|r| r.columns.iter().position(|c| !c.dropped && c.name == *column))
        .and_then(|at| i16::try_from(at + 1).ok());
    // As in `pg_attribute`: a relation with storage has the system columns too, and a sequence has its own.
    let kind = env.snapshot().class_identity(oid).map(|(_, _, kind)| kind);
    let system = kind.filter(|k| k.has_system_columns() || k.has_storage());
    let number = number
        .or_else(|| system.and_then(|_| SYSTEM_COLUMNS.iter().find(|(_, name)| name == column).map(|(n, _)| *n)))
        .or_else(|| {
            let at = SEQUENCE_COLUMNS.iter().position(|name| kind == Some(RelKind::Sequence) && *name == column.as_str())?;
            i16::try_from(at + 1).ok()
        });
    number.map(|n| (oid, n)).ok_or_else(|| {
        PgError::new(
            SqlState::UNDEFINED_COLUMN,
            format!("column \"{column}\" of relation \"{}\" does not exist", dotted(rest)),
        )
    })
}

/// A rule, trigger, constraint or policy of the relation the leading names give.
fn relation_member(env: &CatalogEnv, word: &str, names: &[String]) -> Result<Datum> {
    let [rest @ .., name] = names else { return Err(invalid("must specify relation and object name")) };
    if rest.is_empty() {
        return Err(PgError::new(SqlState::SYNTAX_ERROR, "must specify relation and object name"));
    }
    let (oid, kind) = relation(env, rest)?;
    let snap = env.snapshot();
    let table = rest.last().cloned().unwrap_or_default();
    let rel = snap.relation(oid);
    let (class, found) = match word {
        "rule" => {
            let own = rel.and_then(|r| r.rules.iter().find(|x| x.name == *name)).map(|x| x.oid);
            let view = matches!(kind, RelKind::View | RelKind::MatView) && name == "_RETURN";
            (ObjClass::Rewrite, own.or(view.then_some(oid)))
        }
        "trigger" => (ObjClass::Trigger, snap.trigger_by_name(oid, name).map(|t| t.oid)),
        "policy" => {
            (ObjClass::Policy, rel.and_then(|r| r.policies.iter().find(|x| x.name == *name)).map(|x| x.oid))
        }
        _ => (ObjClass::Constraint, snap.constraints_of(oid).iter().find(|c| c.name == *name).map(|c| c.oid)),
    };
    let of = if word == "rule" { "relation" } else { "table" };
    let word = if word == "table constraint" { "constraint" } else { word };
    found
        .map(|oid| address(class, oid))
        .ok_or_else(|| undefined(format!("{word} \"{name}\" for {of} \"{table}\" does not exist")))
}

fn types_of(env: &CatalogEnv, args: &[String]) -> Result<Vec<Oid>> {
    args.iter().map(|a| Ok(parse_type_string(env, a)?.oid)).collect()
}

fn signature(env: &CatalogEnv, name: &[String], types: &[Oid]) -> String {
    let types: Vec<String> = types.iter().map(|t| display_name(env, *t)).collect();
    format!("{}({})", dotted(name), types.join(", "))
}

/// `LookupFuncWithArgs` with the argument types written out.
fn routine(env: &CatalogEnv, word: &str, names: &[String], args: &[String]) -> Result<Datum> {
    let types = types_of(env, args)?;
    let name = qname(names)?;
    let candidates = env.function_candidates(name.schema.as_deref(), &name.name)?;
    let Some(found) = candidates.iter().find(|c| c.arg_types == types) else {
        let shown = if word == "aggregate" && types.is_empty() {
            format!("{}(*)", dotted(names))
        } else {
            signature(env, names, &types)
        };
        return Err(PgError::new(SqlState::UNDEFINED_FUNCTION, format!("{word} {shown} does not exist")));
    };
    let wrong = match word {
        "function" if found.kind == ProcKind::Procedure => Some("a function"),
        "procedure" if found.kind != ProcKind::Procedure => Some("a procedure"),
        "aggregate" if found.kind != ProcKind::Aggregate => {
            let message = format!("function {} is not an aggregate", signature(env, names, &types));
            return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, message));
        }
        _ => None,
    };
    if let Some(what) = wrong {
        let message = format!("{} is not {what}", signature(env, names, &types));
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, message));
    }
    Ok(address(ObjClass::Proc, found.oid))
}

fn access_method(env: &CatalogEnv, name: &str) -> Result<Oid> {
    env.access_method_oid(name).ok_or_else(|| undefined(format!("access method \"{name}\" does not exist")))
}

/// An operator class or family: the access method, then the name.
fn class_or_family(env: &CatalogEnv, family: bool, names: &[String]) -> Result<(Oid, Oid)> {
    let [am, rest @ ..] = names else { return Err(invalid("name list length must be at least 2")) };
    let method = access_method(env, am)?;
    let name = qname(rest)?;
    let found = if family {
        env.lookup_opfamily(method, name.schema.as_deref(), &name.name)?
    } else {
        env.lookup_opclass(method, name.schema.as_deref(), &name.name)?
    };
    let word = if family { "family" } else { "class" };
    let oid = found.ok_or_else(|| {
        undefined(format!("operator {word} \"{}\" does not exist for access method \"{am}\"", dotted(rest)))
    })?;
    Ok((method, oid))
}

/// A `pg_amop` or `pg_amproc` row: access method, family name and number, with two argument types.
fn family_member(env: &CatalogEnv, operator: bool, names: &[String], args: &[String]) -> Result<Datum> {
    let [rest @ .., number] = names else { return Err(invalid("name list length must be at least 3")) };
    let (_, family) = class_or_family(env, true, rest)?;
    let types = types_of(env, args)?;
    let number: i16 = number.trim().parse().unwrap_or(0);
    let same = |left: Oid, right: Oid| types == [left, right];
    let found = if operator {
        env.family_operators(family)
            .into_iter()
            .find(|m| m.strategy == number && same(m.lefttype, m.righttype))
            .map(|m| address(ObjClass::AmOp, m.oid))
    } else {
        env.family_procs(family)
            .into_iter()
            .find(|m| m.procnum == number && same(m.lefttype, m.righttype))
            .map(|m| address(ObjClass::AmProc, m.oid))
    };
    found.ok_or_else(|| {
        let what = if operator { "operator" } else { "function" };
        let description = env.opfamily_description(family).unwrap_or_default();
        undefined(format!("{what} {number} ({}) of {description} does not exist", args.join(", ")))
    })
}

fn default_acl(env: &CatalogEnv, names: &[String], objtype: &str) -> Result<Datum> {
    let objtype = objtype.bytes().next().unwrap_or(0);
    let shown = match objtype {
        b'r' => "tables",
        b'S' => "sequences",
        b'f' => "functions",
        b'T' => "types",
        b'n' => "schemas",
        b'L' => "large objects",
        other => {
            return Err(invalid(format!("unrecognized default ACL object type \"{}\"", char::from(other)))
                .with_hint("Valid object types are \"r\", \"S\", \"f\", \"T\", \"n\", \"L\"."))
        }
    };
    let user = names.first().cloned().unwrap_or_default();
    let schema = names.get(1);
    let snap = env.snapshot();
    let role = snap.role_by_name(&user).map(|r| r.oid);
    let namespace = match schema {
        Some(s) => snap.namespace_by_name(s).map(|n| n.oid),
        None => Some(0),
    };
    let found = role.zip(namespace).and_then(|(role, namespace)| {
        snap.default_acls()
            .find(|d| d.role == role && d.namespace == namespace && d.objtype == objtype)
            .map(|d| d.oid)
    });
    found.map(|oid| address(ObjClass::DefaultAcl, oid)).ok_or_else(|| {
        let within = schema.map(|s| format!(" in schema \"{s}\"")).unwrap_or_default();
        undefined(format!("default ACL for user \"{user}\"{within} on {shown} does not exist"))
    })
}

/// The `record` of `pg_get_object_address`. `large_object` says whether a large object exists.
pub fn object_address(
    env: &CatalogEnv,
    args: &[Datum],
    large_object: &dyn Fn(Oid) -> Result<bool>,
) -> Result<Datum> {
    let (Some(Datum::Text(word)), Some(names), Some(arguments)) = (args.first(), args.get(1), args.get(2)) else {
        return Ok(Datum::Null);
    };
    let word = word.as_str();
    if UNSUPPORTED_WORDS.contains(&word) {
        return Err(invalid(format!("unsupported object type \"{word}\"")));
    }
    if !OBJECT_TYPE_WORDS.contains(&word) {
        return Err(invalid(format!("unrecognized object type \"{word}\"")));
    }
    let Datum::Array(list) = names else { return Ok(Datum::Null) };
    let typed = matches!(word, "type" | "cast" | "transform" | "domain constraint" | "domain");
    if (typed || word == LARGE_OBJECT_WORD) && list.items.len() != 1 {
        return Err(invalid("name list length must be exactly 1"));
    }
    if word == LARGE_OBJECT_WORD && list.items.iter().any(Datum::is_null) {
        return Err(invalid("large object OID may not be null"));
    }
    let names = texts(names)?;
    if names.is_empty() {
        return Err(invalid("name list length must be at least 1"));
    }
    let args = texts(arguments)?;
    if matches!(word, "publication namespace" | "user mapping") && names.len() != 1 {
        return Err(invalid("name list length must be exactly 1"));
    }
    if matches!(word, "publication namespace" | "user mapping" | "domain constraint" | "cast"
        | "publication relation" | "default acl" | "transform")
        && args.len() != 1
    {
        return Err(invalid("argument list length must be exactly 1"));
    }
    if matches!(word, "operator family" | "operator class") && names.len() < 2 {
        return Err(invalid("name list length must be at least 2"));
    }
    let member = matches!(word, "operator of access method" | "function of access method");
    if member && names.len() < 3 {
        return Err(invalid("name list length must be at least 3"));
    }
    if (member || word == "operator") && args.len() != 2 {
        return Err(invalid("argument list length must be exactly 2"));
    }
    if matches!(word, "access method" | "database" | "event trigger" | "extension" | "foreign-data wrapper"
        | "server" | "language" | "parameter ACL" | "publication" | "role" | "schema" | "subscription"
        | "tablespace")
        && names.len() != 1
    {
        return Err(invalid("name list length must be exactly 1"));
    }

    let typename = if typed { Some(parse_type_string(env, &names[0])?.oid) } else { None };
    let snap = env.snapshot();
    let name = names[0].as_str();
    let absent = |what: &str| undefined(format!("{what} \"{name}\" does not exist"));
    let named = |class: ObjClass, oid: Option<Oid>, what: &str| -> Result<Datum> {
        oid.map(|oid| address(class, oid)).ok_or_else(|| absent(what))
    };
    let qualified = |class: ObjClass, oid: Option<Oid>, what: &str| -> Result<Datum> {
        oid.map(|oid| address(class, oid))
            .ok_or_else(|| undefined(format!("{what} \"{}\" does not exist", dotted(&names))))
    };
    match word {
        "table" | "index" | "sequence" | "view" | "materialized view" | "foreign table" => {
            let (oid, kind) = relation(env, &names)?;
            let (ok, what) = match word {
                "table" => (matches!(kind, RelKind::Table | RelKind::PartitionedTable), "a table"),
                "index" => (matches!(kind, RelKind::Index | RelKind::PartitionedIndex), "an index"),
                "sequence" => (kind == RelKind::Sequence, "a sequence"),
                "view" => (kind == RelKind::View, "a view"),
                "materialized view" => (kind == RelKind::MatView, "a materialized view"),
                _ => (kind == RelKind::ForeignTable, "a foreign table"),
            };
            if !ok {
                let message = format!("\"{}\" is not {what}", names.last().map(String::as_str).unwrap_or_default());
                return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, message));
            }
            Ok(address(ObjClass::Relation, oid))
        }
        "table column" | "foreign table column" => {
            let (oid, number) = column(env, &names)?;
            Ok(record(ObjClass::Relation.classid(), oid, i32::from(number)))
        }
        "default value" => {
            let (oid, number) = column(env, &names)?;
            let found = snap.relation(oid).and_then(|r| r.column(number)).and_then(|c| c.default.as_ref());
            found.map(|d| address(ObjClass::AttrDefault, d.oid)).ok_or_else(|| {
                let (column, rest) = names.split_last().map(|(c, r)| (c.as_str(), dotted(r))).unwrap_or_default();
                undefined(format!("default value for column \"{column}\" of relation \"{rest}\" does not exist"))
            })
        }
        "rule" | "trigger" | "policy" | "table constraint" => relation_member(env, word, &names),
        "type" | "domain" => {
            let oid = typename.unwrap_or_default();
            Ok(record(ObjClass::Type.classid(), oid, 0))
        }
        "domain constraint" => {
            let domain = typename.unwrap_or_default();
            let found = snap.domain_constraints(domain).iter().find(|c| c.name == args[0]).map(|c| c.oid);
            found.map(|oid| address(ObjClass::Constraint, oid)).ok_or_else(|| {
                undefined(format!("constraint \"{}\" for domain {} does not exist", args[0], display_name(env, domain)))
            })
        }
        "cast" => {
            let source = typename.unwrap_or_default();
            let target = parse_type_string(env, &args[0])?.oid;
            env.find_cast(source, target).map(|c| address(ObjClass::Cast, c.oid)).ok_or_else(|| {
                let (source, target) = (display_name(env, source), display_name(env, target));
                undefined(format!("cast from type {source} to type {target} does not exist"))
            })
        }
        "transform" => {
            let ty = typename.unwrap_or_default();
            let language = args[0].as_str();
            let found = snap
                .language_by_name(language)
                .ok_or_else(|| undefined(format!("language \"{language}\" does not exist")))?;
            snap.transform_for(ty, found.oid)
                .map(|t| address(ObjClass::Transform, t.oid))
                .ok_or_else(|| crate::ddl::ext_language::transform_does_not_exist(env, ty, language))
        }
        "function" | "procedure" | "aggregate" => routine(env, word, &names, &args),
        "operator" => {
            let types = types_of(env, &args)?;
            let name = qname(&names)?;
            let found = env.lookup_operator(name.schema.as_deref(), &name.name, types[0], types[1])?;
            found.map(|oid| address(ObjClass::Operator, oid)).ok_or_else(|| {
                let (left, right) = (display_name(env, types[0]), display_name(env, types[1]));
                let message = format!("operator does not exist: {left} {} {right}", dotted(&names));
                PgError::new(SqlState::UNDEFINED_FUNCTION, message)
            })
        }
        "operator class" => class_or_family(env, false, &names).map(|(_, oid)| address(ObjClass::OpClass, oid)),
        "operator family" => class_or_family(env, true, &names).map(|(_, oid)| address(ObjClass::OpFamily, oid)),
        "operator of access method" => family_member(env, true, &names, &args),
        "function of access method" => family_member(env, false, &names, &args),
        "collation" => {
            let name = qname(&names)?;
            Ok(address(ObjClass::Collation, env.collation_oid(name.schema.as_deref(), &name.name)?))
        }
        "conversion" => {
            let name = qname(&names)?;
            let found = env.lookup_conversion(name.schema.as_deref(), &name.name)?;
            qualified(ObjClass::Conversion, found, "conversion")
        }
        "statistics object" => {
            let found = env.lookup_statistic(&qname(&names)?)?;
            qualified(ObjClass::Statistic, found, "statistics object")
        }
        "text search parser" => {
            let found = env.lookup_ts_parser(&qname(&names)?)?.map(|o| o.oid);
            qualified(ObjClass::TsParser, found, word)
        }
        "text search dictionary" => {
            let found = env.lookup_ts_dict(&qname(&names)?)?.map(|o| o.oid);
            qualified(ObjClass::TsDictionary, found, word)
        }
        "text search template" => {
            let found = env.lookup_ts_template(&qname(&names)?)?.map(|o| o.oid);
            qualified(ObjClass::TsTemplate, found, word)
        }
        "text search configuration" => {
            let found = env.lookup_ts_config(&qname(&names)?)?.map(|o| o.oid);
            qualified(ObjClass::TsConfig, found, word)
        }
        LARGE_OBJECT_WORD => {
            let oid = pgarbor_types::scalar::oid_types::parse_oid(name, "oid")?;
            if !large_object(oid)? {
                return Err(crate::large_object::does_not_exist(oid));
            }
            Ok(record(crate::large_object::CLASS_ID, oid, 0))
        }
        "access method" => Ok(address(ObjClass::AccessMethod, access_method(env, name)?)),
        "database" => snap.database_by_name(name).map(|d| address(ObjClass::Database, d.oid)).ok_or_else(|| {
            PgError::new(SqlState(*b"3D000"), format!("database \"{name}\" does not exist"))
        }),
        "schema" => snap
            .namespace_by_name(name)
            .map(|n| address(ObjClass::Namespace, n.oid))
            .ok_or_else(|| errors::schema_does_not_exist(name)),
        "role" => named(ObjClass::Role, snap.role_by_name(name).map(|r| r.oid), word),
        "event trigger" => {
            named(ObjClass::EventTrigger, snap.event_triggers().find(|t| t.name == name).map(|t| t.oid), word)
        }
        "extension" => named(ObjClass::Extension, env.extension_oid(name), word),
        "tablespace" => named(ObjClass::Tablespace, snap.tablespace_by_name(name).map(|t| t.oid), word),
        "language" => named(ObjClass::Language, snap.language_by_name(name).map(|l| l.oid), word),
        "foreign-data wrapper" => {
            named(ObjClass::ForeignDataWrapper, snap.foreign_wrapper_by_name(name).map(|w| w.oid), word)
        }
        "server" => named(ObjClass::ForeignServer, snap.foreign_server_by_name(name).map(|s| s.oid), word),
        "parameter ACL" => named(ObjClass::ParameterAcl, snap.parameter_acl(name).map(|p| p.oid), word),
        "publication" => {
            named(ObjClass::Publication, snap.publications().iter().find(|p| p.name == name).map(|p| p.oid), word)
        }
        "subscription" => {
            named(ObjClass::Subscription, snap.subscriptions().iter().find(|s| s.name == name).map(|s| s.oid), word)
        }
        "user mapping" => {
            let server = snap
                .foreign_server_by_name(&args[0])
                .ok_or_else(|| undefined(format!("server \"{}\" does not exist", args[0])))?;
            let user = if name == "public" { Some(0) } else { snap.role_by_name(name).map(|r| r.oid) };
            let found = user.and_then(|u| snap.user_mappings().find(|m| m.user == u && m.server == server.oid));
            found.map(|m| address(ObjClass::UserMapping, m.oid)).ok_or_else(|| {
                undefined(format!("user mapping for user \"{name}\" on server \"{}\" does not exist", args[0]))
            })
        }
        "publication relation" | "publication namespace" => {
            let of_relation = word == "publication relation";
            let member = if of_relation {
                relation(env, &names)?.0
            } else {
                snap.namespace_by_name(name).ok_or_else(|| errors::schema_does_not_exist(name))?.oid
            };
            let publication = snap
                .publications()
                .into_iter()
                .find(|p| p.name == args[0])
                .map(|p| p.oid)
                .ok_or_else(|| undefined(format!("publication \"{}\" does not exist", args[0])))?;
            let (class, found) = if of_relation {
                let rows = snap.publication_rels();
                let row = rows.iter().find(|r| r.publication == publication && r.relid == member);
                (ObjClass::PublicationRel, row.map(|r| r.oid))
            } else {
                let rows = snap.publication_schemas();
                let row = rows.iter().find(|r| r.publication == publication && r.schema == member);
                (ObjClass::PublicationNamespace, row.map(|r| r.oid))
            };
            found.map(|oid| address(class, oid)).ok_or_else(|| {
                let what = if of_relation { "publication relation" } else { "publication schema" };
                let member = if of_relation { dotted(&names) } else { name.to_string() };
                undefined(format!("{what} \"{member}\" in publication \"{}\" does not exist", args[0]))
            })
        }
        "default acl" => default_acl(env, &names, &args[0]),
        other => Err(invalid(format!("unsupported object type \"{other}\""))),
    }
}
