//! Who owns an object, and the errors for commands of a role that does not (PG `object_ownercheck`,
//! `check_object_ownership`, `aclcheck_error`).
use pgarbor_common::{Oid, PgError, Result, SqlState, FIRST_NORMAL_OID};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::names::display_name;

use crate::acl::{effective_acl, has_privilege, AclObject, RoleGraph};
use crate::builtin::BOOTSTRAP_SUPERUSER;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::snapshot::{CatalogSnapshot, ClassRef, UserTypeRef};

/// How the statement named an object: PostgreSQL's `DROP`, `COMMENT` and some `ALTER` commands repeat that name in
/// the error, where the others give the bare name of the object they found.
#[derive(Clone, Copy, Debug)]
pub struct Written<'a> {
    /// The kind, if the statement's keyword and not the object decides it.
    pub word: Option<&'static str>,
    pub name: &'a str,
}

impl<'a> Written<'a> {
    pub fn as_named(name: &'a str) -> Written<'a> {
        Written { word: None, name }
    }
}

/// Whether the current user has the privileges of the owner of `addr`.
fn owns(env: &CatalogEnv, addr: &ObjectAddress) -> Result<bool> {
    let owner = owner_of(env, addr)?;
    let user = env.current_user();
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    // PG `check_object_ownership`: access methods are treated as owned by superusers.
    Ok(graph.is_superuser(user) || addr.class != ObjClass::AccessMethod && graph.has_privs_of_role(user, owner)?)
}

/// 42501 `must be owner of <kind> <name>` unless the current user owns `addr`.
pub fn require(env: &CatalogEnv, addr: &ObjectAddress, written: Option<Written>) -> Result<()> {
    // A role does not own itself: `require_role` has the rule.
    if addr.class == ObjClass::Role {
        return require_role(env, addr.oid);
    }
    if owns(env, addr)? {
        return Ok(());
    }
    if addr.class == ObjClass::AccessMethod {
        return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "must be superuser"));
    }
    Err(not_owner(env, addr, written)?)
}

/// 42501 `must be owner of <kind> <name>`.
pub fn not_owner(env: &CatalogEnv, addr: &ObjectAddress, written: Option<Written>) -> Result<PgError> {
    let (word, name) = word_and_name(env, addr)?;
    Ok(match written {
        Some(w) => errors::must_be_owner(w.word.unwrap_or(word), w.name),
        None => errors::must_be_owner(word, &name),
    })
}

/// [`require`] for a command that drops `addr`, which the owner of its schema may do, too.
pub fn require_drop(env: &CatalogEnv, addr: &ObjectAddress, written: Written) -> Result<()> {
    if let Some(ns) = schema_of(env.snapshot(), addr)
        && owns(env, &ObjectAddress::namespace(ns))? {
            return Ok(());
        }
    require(env, addr, Some(written))
}

/// 42501 `permission denied for <kind> <name>` unless the current user may MAINTAIN the table `target`, or the table
/// of the index `target`.
pub fn require_maintain(env: &CatalogEnv, target: Oid) -> Result<()> {
    let snap = env.snapshot();
    let table = match snap.class(target) {
        Some(ClassRef::Index(index)) => snap.index(index).map(|i| i.table),
        _ => Some(target),
    };
    let (owner, acl) = match table.and_then(|t| snap.relation(t)) {
        Some(r) => (r.owner, r.acl.as_ref()),
        None => (owner_of(env, &ObjectAddress::relation(target))?, None),
    };
    let graph = RoleGraph::build(snap, env.database())?;
    let acl = effective_acl(AclObject::Table, owner, acl)?;
    if has_privilege(&graph, env.current_user(), owner, &acl, acl_mode::MAINTAIN)? {
        return Ok(());
    }
    let (word, name) = word_and_name(env, &ObjectAddress::relation(target))?;
    Err(errors::permission_denied_for(word, &name))
}

/// Roles have no owner: CREATEROLE and the ADMIN option stand for it, SUPERUSER for superusers.
fn require_role(env: &CatalogEnv, role: Oid) -> Result<()> {
    let snap = env.snapshot();
    let user = env.current_user();
    let graph = RoleGraph::build(snap, env.database())?;
    let denied = |need: String| {
        let e = PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "permission denied");
        Err(e.with_detail(format!("The current user must have the {need}.")))
    };
    if graph.is_superuser(user) {
        Ok(())
    } else if graph.is_superuser(role) {
        denied("SUPERUSER attribute".to_string())
    } else if !snap.role(user).is_some_and(|r| r.create_role) {
        denied("CREATEROLE attribute".to_string())
    } else if !crate::ddl::role::is_admin_of_role(snap.data(), user, role) {
        denied(format!("ADMIN option on role \"{}\"", snap.role_name(role).unwrap_or_default()))
    } else {
        Ok(())
    }
}

/// The schema of an object, if it has one of its own.
fn schema_of(snap: &CatalogSnapshot, addr: &ObjectAddress) -> Option<Oid> {
    match addr.class {
        ObjClass::Relation if !addr.is_column() => snap.class_identity(addr.oid).map(|(ns, ..)| ns),
        ObjClass::Type => snap.type_obj(addr.oid).map(|t| t.namespace),
        ObjClass::Proc => snap.function(addr.oid).map(|f| f.namespace),
        _ => match snap.data().ext.get(&addr.oid)? {
            ExtObject::Operator(o) => Some(o.namespace),
            ExtObject::OpFamily(f) => Some(f.namespace),
            ExtObject::OpClass(c) => Some(c.namespace),
            ExtObject::Conversion(c) => Some(c.namespace),
            ExtObject::Collation(c) => Some(c.namespace),
            ExtObject::TsConfig(c) => Some(c.namespace),
            ExtObject::TsDict(d) => Some(d.namespace),
            ExtObject::TsParser(p) => Some(p.namespace),
            ExtObject::TsTemplate(t) => Some(t.namespace),
            ExtObject::Statistic(s) => Some(s.namespace),
            _ => None,
        },
    }
}

/// The owner of an object; objects that belong to a relation or type have that one's. Built-in objects without a
/// stored row belong to the bootstrap superuser, any other missing OID is XX000.
pub fn owner_of(env: &CatalogEnv, addr: &ObjectAddress) -> Result<Oid> {
    let snap = env.snapshot();
    let oid = addr.oid;
    match addr.class {
        ObjClass::Relation => relation_owner(snap, oid),
        // A view's `_RETURN` rule has the view's OID; a user rule belongs to its relation.
        ObjClass::Rewrite => match snap.user_relations().into_iter().find(|r| r.rules.iter().any(|x| x.oid == oid)) {
            Some(r) => Ok(r.owner),
            None => relation_owner(snap, oid),
        },
        ObjClass::Type => type_owner(snap, oid),
        ObjClass::Namespace => match snap.namespace(oid) {
            Some(n) => Ok(n.owner),
            None => builtin_or_missing_owner(oid, "schema"),
        },
        ObjClass::Constraint => match snap.constraint(oid) {
            Some(c) if c.table != 0 => relation_owner(snap, c.table),
            Some(c) => type_owner(snap, c.domain),
            None => Err(errors::cache_lookup_failed("constraint", oid)),
        },
        ObjClass::AttrDefault => match snap.indexes().attrdef_owner.get(&oid) {
            Some((rel, _)) => relation_owner(snap, *rel),
            None => Err(errors::cache_lookup_failed("attrdef", oid)),
        },
        ObjClass::Proc => match snap.function(oid) {
            Some(f) => Ok(f.owner),
            None => builtin_or_missing_owner(oid, "function"),
        },
        ObjClass::Role => match snap.role(oid) {
            // Roles have no owner: the role itself stands in (PG checks CREATEROLE instead).
            Some(_) => Ok(oid),
            None => Err(errors::cache_lookup_failed("role", oid)),
        },
        ObjClass::Database => match snap.database(oid) {
            Some(d) => Ok(d.owner),
            None => builtin_or_missing_owner(oid, "database"),
        },
        ObjClass::Tablespace => match snap.tablespace(oid) {
            Some(t) => Ok(t.owner),
            None => builtin_or_missing_owner(oid, "tablespace"),
        },
        ObjClass::Trigger => match snap.trigger(oid) {
            Some(t) => relation_owner(snap, t.relation),
            None => Err(errors::cache_lookup_failed("trigger", oid)),
        },
        ObjClass::Policy => match crate::describe::user_policy(snap, oid) {
            Some((r, _)) => Ok(r.owner),
            None => Err(errors::cache_lookup_failed("policy", oid)),
        },
        ObjClass::Operator
        | ObjClass::OpClass
        | ObjClass::OpFamily
        | ObjClass::Conversion
        | ObjClass::Collation
        | ObjClass::Extension
        | ObjClass::Statistic
        | ObjClass::Language
        | ObjClass::EventTrigger
        | ObjClass::Publication
        | ObjClass::Subscription
        | ObjClass::ForeignDataWrapper
        | ObjClass::ForeignServer
        | ObjClass::TsConfig
        | ObjClass::TsDictionary => match env.ext_owner_word_name(addr) {
            Some((owner, _, _)) => Ok(owner),
            None => builtin_or_missing_owner(oid, class_word(addr.class)),
        },
        ObjClass::AccessMethod if env.access_method_display_name(oid).is_some() => Ok(BOOTSTRAP_SUPERUSER),
        ObjClass::TsParser | ObjClass::TsTemplate => Ok(BOOTSTRAP_SUPERUSER),
        other => builtin_or_missing_owner(oid, class_word(other)),
    }
}

/// `(kind word, bare name)` of an object address for ownership errors.
fn word_and_name(env: &CatalogEnv, addr: &ObjectAddress) -> Result<(&'static str, String)> {
    let snap = env.snapshot();
    let oid = addr.oid;
    let word_and_name = match addr.class {
        ObjClass::Relation => match snap.class_identity(oid) {
            // A column address (COMMENT ON COLUMN) reports `OBJECT_COLUMN`, which aclcheck_error words
            // as plain "relation".
            Some((_, name, _)) if addr.is_column() => ("relation", name.to_string()),
            Some((_, name, kind)) => (relkind_word(kind), name.to_string()),
            None => return Err(errors::cache_lookup_failed("relation", oid)),
        },
        ObjClass::Policy => match crate::describe::user_policy(snap, oid) {
            Some((r, _)) => ("relation", r.name.clone()),
            None => return Err(errors::cache_lookup_failed("policy", oid)),
        },
        ObjClass::Rewrite => match snap.user_relations().into_iter().find(|r| r.rules.iter().any(|x| x.oid == oid)) {
            Some(r) => ("relation", r.name.clone()),
            None => ("view", relation_name(snap, oid)),
        },
        ObjClass::Type => {
            let shown = match snap.user_type(oid) {
                Some(UserTypeRef::TypeArray(elem)) => elem,
                _ => oid,
            };
            ("type", display_name(env as &dyn TypeEnv, shown))
        }
        ObjClass::Namespace => ("schema", name_or_oid(snap.namespace(oid).map(|n| n.name.as_str()), oid)),
        ObjClass::Constraint => match snap.constraint(oid) {
            Some(c) if c.table != 0 => ("relation", relation_name(snap, c.table)),
            Some(c) => ("type", display_name(env as &dyn TypeEnv, c.domain)),
            None => return Err(errors::cache_lookup_failed("constraint", oid)),
        },
        ObjClass::AttrDefault => match snap.indexes().attrdef_owner.get(&oid) {
            Some((rel, _)) => ("table", relation_name(snap, *rel)),
            None => return Err(errors::cache_lookup_failed("attrdef", oid)),
        },
        ObjClass::Proc => match snap.function(oid) {
            // PG names every pg_proc row a function here (`get_object_type`).
            Some(f) => ("function", f.name.clone()),
            None => {
                let builtin = pgarbor_types::catalog_data::builtin_proc(oid);
                ("function", builtin.map_or_else(|| oid.to_string(), |p| p.name.to_string()))
            }
        },
        // aclcheck_error words an object without an owner of its own by its relation.
        ObjClass::Trigger => match snap.trigger(oid) {
            Some(t) => ("relation", relation_name(snap, t.relation)),
            None => return Err(errors::cache_lookup_failed("trigger", oid)),
        },
        ObjClass::Role => ("role", name_or_oid(snap.role(oid).map(|r| r.name.as_str()), oid)),
        ObjClass::Database => ("database", name_or_oid(snap.database(oid).map(|d| d.name.as_str()), oid)),
        ObjClass::Tablespace => ("tablespace", name_or_oid(snap.tablespace(oid).map(|t| t.name.as_str()), oid)),
        ObjClass::Operator
        | ObjClass::OpClass
        | ObjClass::OpFamily
        | ObjClass::Conversion
        | ObjClass::Collation
        | ObjClass::Extension
        | ObjClass::Statistic
        | ObjClass::Language
        | ObjClass::EventTrigger
        | ObjClass::Publication
        | ObjClass::Subscription
        | ObjClass::ForeignDataWrapper
        | ObjClass::ForeignServer
        | ObjClass::TsConfig
        | ObjClass::TsDictionary => match env.ext_owner_word_name(addr) {
            Some((_, word, name)) => (word, name),
            None => (class_word(addr.class), oid.to_string()),
        },
        other => (class_word(other), oid.to_string()),
    };
    Ok(word_and_name)
}

/// Word used in `must be owner of <word> <name>` for a pg_class kind.
fn relkind_word(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table | RelKind::PartitionedTable | RelKind::CompositeType | RelKind::Toast => "table",
        RelKind::Index | RelKind::PartitionedIndex => "index",
        RelKind::Sequence => "sequence",
        RelKind::View => "view",
        RelKind::MatView => "materialized view",
        RelKind::ForeignTable => "foreign table",
    }
}

/// Word for a non-relation, non-type object class (ownership error text and shared display table).
pub(crate) fn class_word(class: ObjClass) -> &'static str {
    match class {
        ObjClass::Relation | ObjClass::Rewrite => "table",
        ObjClass::Type => "type",
        ObjClass::Namespace => "schema",
        ObjClass::Constraint => "constraint",
        ObjClass::AttrDefault => "default value",
        ObjClass::Proc => "function",
        ObjClass::Role => "role",
        ObjClass::Database => "database",
        ObjClass::Collation => "collation",
        ObjClass::Operator => "operator",
        ObjClass::Cast => "cast",
        ObjClass::Language => "language",
        ObjClass::AccessMethod => "access method",
        ObjClass::ForeignDataWrapper => "foreign-data wrapper",
        ObjClass::ForeignServer => "foreign server",
        ObjClass::UserMapping => "user mapping",
        ObjClass::Extension => "extension",
        ObjClass::Trigger => "trigger",
        ObjClass::Policy => "policy",
        ObjClass::Tablespace => "tablespace",
        ObjClass::OpClass => "operator class",
        ObjClass::OpFamily => "operator family",
        ObjClass::AmOp => "operator of access method",
        ObjClass::AmProc => "function of access method",
        ObjClass::Conversion => "conversion",
        ObjClass::TsConfig => "text search configuration",
        ObjClass::EventTrigger => "event trigger",
        ObjClass::Publication => "publication",
        ObjClass::PublicationRel => "publication relation",
        ObjClass::PublicationNamespace => "publication namespace",
        ObjClass::Subscription => "subscription",
        ObjClass::Statistic => "statistics object",
        ObjClass::TsDictionary => "text search dictionary",
        ObjClass::TsParser => "text search parser",
        ObjClass::TsTemplate => "text search template",
        ObjClass::Transform => "transform",
        ObjClass::ParameterAcl => "parameter ACL",
        ObjClass::DefaultAcl => "default acl",
        ObjClass::LargeObject => "large object",
    }
}

/// Owner of a builtin object that is missing from the working data (compiled-in objects belong to
/// the bootstrap superuser); any other missing OID is XX000 `cache lookup failed`.
fn builtin_or_missing_owner(oid: Oid, what: &str) -> Result<Oid> {
    if oid < FIRST_NORMAL_OID {
        Ok(BOOTSTRAP_SUPERUSER)
    } else {
        Err(errors::cache_lookup_failed(what, oid))
    }
}

/// Owner of a pg_class OID (table, view, index, sequence, system relation).
fn relation_owner(snap: &CatalogSnapshot, oid: Oid) -> Result<Oid> {
    match snap.class(oid) {
        Some(ClassRef::Relation(o)) => {
            snap.relation(o).map(|r| r.owner).ok_or_else(|| errors::cache_lookup_failed("relation", oid))
        }
        Some(ClassRef::Index(o)) => {
            snap.index(o).map(|i| i.owner).ok_or_else(|| errors::cache_lookup_failed("index", oid))
        }
        Some(ClassRef::Sequence(o)) => {
            snap.sequence(o).map(|s| s.owner).ok_or_else(|| errors::cache_lookup_failed("sequence", oid))
        }
        Some(ClassRef::SystemIndex(_)) => Ok(BOOTSTRAP_SUPERUSER),
        None => builtin_or_missing_owner(oid, "relation"),
    }
}

/// Owner of a pg_type OID: enum/domain types, relation rowtypes and the implicit array types.
fn type_owner(snap: &CatalogSnapshot, oid: Oid) -> Result<Oid> {
    if let Some(t) = snap.type_obj(oid) {
        return Ok(t.owner);
    }
    match snap.user_type(oid) {
        Some(UserTypeRef::Type(t)) => {
            snap.type_obj(t).map(|t| t.owner).ok_or_else(|| errors::cache_lookup_failed("type", oid))
        }
        Some(UserTypeRef::TypeArray(elem)) => {
            snap.type_obj(elem).map(|t| t.owner).ok_or_else(|| errors::cache_lookup_failed("type", oid))
        }
        Some(UserTypeRef::RowType(rel) | UserTypeRef::RowTypeArray(rel)) => relation_owner(snap, rel),
        None => builtin_or_missing_owner(oid, "type"),
    }
}

/// Name of a relation for messages (bare name; the OID itself when unknown).
fn relation_name(snap: &CatalogSnapshot, oid: Oid) -> String {
    match snap.class_identity(oid) {
        Some((_, name, _)) => name.to_string(),
        None => oid.to_string(),
    }
}

/// Name or the OID when the object is unknown (builtin objects outside the working data).
fn name_or_oid(name: Option<&str>, oid: Oid) -> String {
    match name {
        Some(n) => n.to_string(),
        None => oid.to_string(),
    }
}
