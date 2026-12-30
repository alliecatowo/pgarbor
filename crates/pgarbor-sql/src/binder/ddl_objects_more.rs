//! CREATE TYPE / DOMAIN / ROLE / DATABASE and ALTER DATABASE option binding (split from `ddl_objects.rs`).
use super::*;

/// `CREATE TYPE name AS ENUM (...)` and `CREATE TYPE name AS (...)`; the other forms are
/// `ExtStmt::CreateType`.
pub fn bind_create_type(
    b: &mut Binder,
    name: &ObjectName,
    representation: Option<&UserDefinedTypeRepresentation>,
) -> Result<BoundStatement> {
    let (schema, type_name, _) = target_name(b, name)?;
    let namespace = creation_namespace(b, schema.as_deref(), &type_name, None)?;
    let env = b.env;
    let owner = env.current_user();
    match representation {
        Some(UserDefinedTypeRepresentation::Enum { labels }) => {
            let mut out: Vec<String> = Vec::with_capacity(labels.len());
            for id in labels {
                let label = id.value.clone();
                // PG `EnumValuesCreate`: labels are stored in a NAMEDATALEN field (63 bytes).
                if label.len() > 63 {
                    return Err(errors::invalid_enum_label(&label));
                }
                out.push(label);
            }
            // PG `DefineEnum` does not check duplicates; the unique index on pg_enum rejects them.
            for (i, label) in out.iter().enumerate() {
                if out[..i].contains(label) {
                    return Err(PgError::new(
                        SqlState::UNIQUE_VIOLATION,
                        "duplicate key value violates unique constraint \"pg_enum_typid_label_index\"",
                    )
                    .with_table("pg_catalog", "pg_enum")
                    .with_constraint("pg_enum_typid_label_index"));
                }
            }
            Ok(BoundStatement::CreateEnum(CreateEnumSpec { namespace, name: type_name, owner, labels: out }))
        }
        Some(UserDefinedTypeRepresentation::Composite { attributes }) => {
            let mut cols: Vec<ColumnSpec> = Vec::with_capacity(attributes.len());
            for attr in attributes {
                let attr_name = b.ident(&attr.name);
                if SYSTEM_COLUMN_NAMES.contains(&attr_name.as_str()) {
                    return Err(PgError::new(
                        SqlState::DUPLICATE_COLUMN,
                        format!("column name \"{attr_name}\" conflicts with a system column name"),
                    ));
                }
                if cols.iter().any(|c| c.name == attr_name) {
                    return Err(PgError::new(
                        SqlState::DUPLICATE_COLUMN,
                        format!("column \"{attr_name}\" specified more than once"),
                    ));
                }
                let resolved = types::resolve_data_type(b, &attr.data_type, None)?;
                if types::is_pseudo_type(resolved.id.oid) {
                    let shown = b.type_name(resolved.id);
                    return Err(PgError::new(
                        SqlState::INVALID_TABLE_DEFINITION,
                        format!("column \"{attr_name}\" has pseudo-type {shown}"),
                    ));
                }
                let mut col = ColumnSpec::new(attr_name, resolved.id);
                col.ndims = resolved.ndims;
                if let Some(coll) = &attr.collation {
                    let q = b.qual(coll)?;
                    col.collation = Some(env.collation_oid(q.schema.as_deref(), &q.name)?);
                }
                cols.push(col);
            }
            Ok(BoundStatement::CreateComposite(CreateCompositeSpec { namespace, name: type_name, owner, attributes: cols }))
        }
        Some(UserDefinedTypeRepresentation::Range { .. })
        | Some(UserDefinedTypeRepresentation::SqlDefinition { .. })
        | None => Err(PgError::internal("binder: bind_create_type called for another form of CREATE TYPE")),
    }
}

/// CHECK expression of a domain: bound in a one-column scope `VALUE` of the base type (module docs).
/// The stored text writes it as `VALUE`, as PostgreSQL does.
fn bind_domain_check(b: &mut Binder, e: &Expr, base: TypeId, domain_name: &str) -> Result<StoredExpr> {
    let columns = [("value".to_string(), base)];
    stored::table_expr_scope(b, domain_name, &columns)?;
    let mut refs: Vec<i16> = Vec::new();
    let names = |_: i16| -> Option<String> { Some("value".to_string()) };
    // PG cooks domain CHECKs with a parse state that has no source text, so their errors carry no
    // position (DEFAULT, by contrast, keeps one).
    let result = stored::bind_ddl_expr(b, e, ExprCtx::check(), None, None, &mut refs, &names);
    b.scopes.pop();
    let (bound, mut stored_expr) = result.map_err(|mut err| {
        err.position = None;
        err
    })?;
    if bound.ty.oid != oids::BOOL {
        let shown = b.type_name(bound.ty);
        return Err(diag::not_boolean("CHECK", &shown, None));
    }
    stored_expr.sql = stored::deparse_domain_check(b.env, &bound, crate::deparse::DeparseOptions::default())?;
    Ok(stored_expr)
}

/// DEFAULT expression of a domain: no column references, coerced (assignment) to the base type.
/// `None` when the default is a bare NULL: PG `DefineDomain` treats it as no default at all, so nothing is stored.
fn bind_domain_default(b: &mut Binder, e: &Expr, base: TypeId) -> Result<Option<StoredExpr>> {
    let mut refs: Vec<i16> = Vec::new();
    let no_names = |_: i16| -> Option<String> { None };
    let (_bound, stored_expr) =
        stored::bind_ddl_expr_with_source(b, e, ExprCtx::column_default(), Some(base), None, &mut refs, &no_names)?;
    Ok((!stored_expr.null_const).then_some(stored_expr))
}

/// The error `DefineDomain` raises for a qualifier that a domain cannot have, by its parser marker.
fn refused_domain_qualifier(marker: &str) -> Option<(SqlState, &'static str)> {
    use crate::parser as p;
    Some(match marker {
        p::DOMAIN_NOT_NULL_NO_INHERIT_MARKER => {
            (SqlState::INVALID_OBJECT_DEFINITION, "not-null constraints for domains cannot be marked NO INHERIT")
        }
        p::DOMAIN_CHECK_NO_INHERIT_MARKER => {
            (SqlState::INVALID_OBJECT_DEFINITION, "check constraints for domains cannot be marked NO INHERIT")
        }
        p::DOMAIN_UNIQUE_MARKER => (SqlState::SYNTAX_ERROR, "unique constraints not possible for domains"),
        p::DOMAIN_PRIMARY_MARKER => (SqlState::SYNTAX_ERROR, "primary key constraints not possible for domains"),
        p::DOMAIN_FOREIGN_MARKER => (SqlState::SYNTAX_ERROR, "foreign key constraints not possible for domains"),
        p::DOMAIN_EXCLUSION_MARKER => (SqlState::SYNTAX_ERROR, "exclusion constraints not possible for domains"),
        p::DOMAIN_DEFERRABILITY_MARKER => {
            (SqlState::FEATURE_NOT_SUPPORTED, "specifying constraint deferrability not supported for domains")
        }
        p::DOMAIN_GENERATED_MARKER => (SqlState::FEATURE_NOT_SUPPORTED, "specifying GENERATED not supported for domains"),
        p::DOMAIN_ENFORCEABILITY_MARKER => {
            (SqlState::INVALID_OBJECT_DEFINITION, "specifying constraint enforceability not supported for domains")
        }
        p::DOMAIN_SECOND_DEFAULT_MARKER => (SqlState::SYNTAX_ERROR, "multiple default expressions"),
        _ => return None,
    })
}

/// `Statement::CreateDomain`.
pub fn bind_create_domain(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let Statement::CreateDomain(dom) = stmt else {
        return Err(PgError::internal("binder: bind_create_domain called for another statement"));
    };
    let pos = obj_pos(b, &dom.name);
    let (schema, name, qpos) = target_name(b, &dom.name)?;
    let namespace = b.env.object_creation_namespace_for(schema.as_deref(), &name).map_err(|e| diag::with_position(e, qpos))?;
    // PG reports type errors of CREATE DOMAIN at the base type name, not at the domain name.
    let type_pos = domain_type_pos(b, &dom.name).or(pos);
    let base = types::resolve_data_type(b, &dom.data_type, type_pos)?;
    // PG DefineDomain: only base, composite, domain, enum, range and multirange types may be the base
    // type; a pseudo-type (void, record, ...) is 42804 at the base type name.
    let base_is_valid = pgarbor_types::TypeEnv::type_info(b.env, base.id.oid)
        .is_some_and(|t| matches!(t.typtype, b'b' | b'c' | b'd' | b'e' | b'r' | b'm'));
    if !base_is_valid {
        let shown = pgarbor_types::names::display_name(b.env, base.id.oid);
        return Err(diag::with_position(
            PgError::new(SqlState::DATATYPE_MISMATCH, format!("\"{shown}\" is not a valid base type for a domain")),
            type_pos,
        ));
    }
    let env = b.env;
    let collation = match &dom.collation {
        Some(id) => {
            let coll_name = b.ident(id);
            let (schema, name) = match coll_name.split_once(crate::parser::COLLATION_QUALIFIER) {
                Some((schema, name)) => (Some(schema), name),
                None => (None, coll_name.as_str()),
            };
            Some(env.collation_oid(schema, name)?)
        }
        None => None,
    };
    // PG DefineDomain: COLLATE over a base type that cannot collate is 42804, at the base type name.
    if collation.is_some() && !pgarbor_types::TypeEnv::type_info(env, base.id.oid).is_some_and(|t| t.is_collatable()) {
        let shown = b.type_name(base.id);
        return Err(diag::with_position(
            PgError::new(SqlState::DATATYPE_MISMATCH, format!("collations are not supported by type {shown}")),
            type_pos,
        ));
    }
    let default = match &dom.default {
        Some(e) => bind_domain_default(b, e, base.id)?,
        None => None,
    };
    let mut checks: Vec<DomainConstraintSpec> = Vec::new();
    // PG DefineDomain: `nullDefined` / `typNotNull` over the NULL and NOT NULL constraints (the parser
    // encodes them as `CHECK (marker)`).
    let mut deferred_checks = Vec::new();
    let mut null_defined = false;
    let mut not_null: Option<Option<String>> = None;
    for constraint in &dom.constraints {
        match constraint {
            TableConstraint::Check(check)
                if matches!(&*check.expr, Expr::Identifier(id) if refused_domain_qualifier(&id.value).is_some()) =>
            {
                if let Expr::Identifier(id) = &*check.expr
                    && let Some((state, message)) = refused_domain_qualifier(&id.value) {
                        let mut e = PgError::new(state, message);
                        e.position = b.pos_span(id.span);
                        return Err(e);
                    }
            }
            TableConstraint::Check(check)
                if matches!(&*check.expr, Expr::Identifier(id)
                    if id.value == DOMAIN_NOT_NULL_MARKER || id.value == DOMAIN_NULL_MARKER) =>
            {
                let (is_not_null, mpos) = match &*check.expr {
                    Expr::Identifier(id) => (id.value == DOMAIN_NOT_NULL_MARKER, b.pos_span(id.span)),
                    _ => (false, pos),
                };
                if is_not_null {
                    if null_defined {
                        return Err(if not_null.is_none() {
                            PgError::syntax("conflicting NULL/NOT NULL constraints", mpos)
                        } else {
                            let mut e = PgError::new(
                                SqlState::INVALID_OBJECT_DEFINITION,
                                "redundant NOT NULL constraint definition",
                            );
                            e.position = mpos;
                            e
                        });
                    }
                    not_null = Some(check.name.as_ref().map(|id| b.ident(id)));
                } else {
                    if null_defined && not_null.is_some() {
                        return Err(PgError::syntax("conflicting NULL/NOT NULL constraints", mpos));
                    }
                    not_null = None;
                }
                null_defined = true;
            }
            TableConstraint::Check(check) => deferred_checks.push(check),
            _ => return Err(PgError::syntax("syntax error", pos)),
        }
    }
    // PG binds the CHECK expressions only after every qualifier has been accepted.
    for check in deferred_checks {
        let cname = check.name.as_ref().map(|id| b.ident(id));
        let expr = bind_domain_check(b, &check.expr, base.id, &name)?;
        checks.push(DomainConstraintSpec { name: cname, expr, not_valid: false });
    }
    let owner = env.current_user();
    let spec = CreateDomainSpec {
        namespace,
        name,
        owner,
        base: base.id,
        collation,
        default,
        not_null,
        checks,
        ndims: base.ndims,
    };
    Ok(BoundStatement::CreateDomain(Box::new(spec)))
}

/// 42601 `conflicting or redundant options` at the repeated role option.
fn role_conflict(item: &RoleOptionItem) -> PgError {
    conflicting_options(item.pos)
}

/// PG `CreateRole`: option loop (conflicts), then value checks, reserved name, member lists.
/// `CREATE USER` defaults to LOGIN; `CREATE GROUP` is `CREATE ROLE`.
fn create_role_spec(b: &mut Binder, kind: RoleStmtKind, name: &Ident, options: &[RoleOptionItem]) -> Result<CreateRoleSpec> {
    let mut seen: Vec<&'static str> = Vec::new();
    let mut spec = CreateRoleSpec::new(b.ident(name));
    if kind == RoleStmtKind::User {
        spec.can_login = true;
    }
    let mut conn_limit: Option<i32> = None;
    let mut password: Option<Option<String>> = None;
    let mut valid_until: Option<(&str, Option<u32>)> = None;
    let mut in_roles: &[Ident] = &[];
    let mut members: &[Ident] = &[];
    let mut admins: &[Ident] = &[];
    for item in options {
        let key = match &item.option {
            RoleOptionAst::Password(_) => "password",
            RoleOptionAst::Superuser(_) => "superuser",
            RoleOptionAst::Inherit(_) => "inherit",
            RoleOptionAst::CreateRole(_) => "createrole",
            RoleOptionAst::CreateDb(_) => "createdb",
            RoleOptionAst::Login(_) => "canlogin",
            RoleOptionAst::Replication(_) => "isreplication",
            RoleOptionAst::BypassRls(_) => "bypassrls",
            RoleOptionAst::ConnectionLimit(_) => "connectionlimit",
            RoleOptionAst::ValidUntil(_) => "validUntil",
            RoleOptionAst::RoleMembers(_) => "rolemembers",
            RoleOptionAst::AddRoleTo(_) => "addroleto",
            RoleOptionAst::AdminMembers(_) => "adminmembers",
            RoleOptionAst::Sysid => {
                // PG only warns, once per SYSID, and does not treat repeats as conflicts.
                b.notice(PgError::notice("SYSID can no longer be specified"));
                continue;
            }
        };
        if seen.contains(&key) {
            return Err(role_conflict(item));
        }
        seen.push(key);
        match &item.option {
            RoleOptionAst::Password(p) => password = Some(p.clone()),
            RoleOptionAst::Superuser(v) => spec.superuser = *v,
            RoleOptionAst::Inherit(v) => spec.inherit = *v,
            RoleOptionAst::CreateRole(v) => spec.create_role = *v,
            RoleOptionAst::CreateDb(v) => spec.create_db = *v,
            RoleOptionAst::Login(v) => spec.can_login = *v,
            RoleOptionAst::Replication(v) => spec.replication = *v,
            RoleOptionAst::BypassRls(v) => spec.bypass_rls = *v,
            RoleOptionAst::ConnectionLimit(v) => conn_limit = Some(*v),
            RoleOptionAst::ValidUntil(t) => valid_until = Some((t.as_str(), item.pos)),
            RoleOptionAst::RoleMembers(l) => members = l,
            RoleOptionAst::AddRoleTo(l) => in_roles = l,
            RoleOptionAst::AdminMembers(l) => admins = l,
            RoleOptionAst::Sysid => {}
        }
    }
    if let Some(limit) = conn_limit {
        if limit < -1 {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid connection limit: {limit}")));
        }
        spec.conn_limit = limit;
    }
    if spec.name.starts_with("pg_") {
        return Err(errors::reserved_role_name(&spec.name));
    }
    if let Some((text, _tpos)) = valid_until {
        // PG evaluates the VALID UNTIL string without a statement position.
        let ctx = b.io_ctx();
        let datum = pgarbor_types::io::input(&ctx, TypeId::of(oids::TIMESTAMPTZ), text)?;
        match datum {
            Datum::TimestampTz(us) => spec.valid_until = Some(us),
            _ => return Err(PgError::internal("binder: timestamptz input produced another datum")),
        }
    }
    if let Some(p) = password {
        spec.password = p;
    }
    for id in in_roles {
        spec.in_roles.push(new_role_or_oid(b, id, &spec.name)?);
    }
    for id in members {
        spec.members.push(new_role_or_oid(b, id, &spec.name)?);
    }
    for id in admins {
        spec.admins.push(new_role_or_oid(b, id, &spec.name)?);
    }
    Ok(spec)
}

/// `ExtraStatement::CreateRole` (`CREATE ROLE|USER|GROUP`).
pub fn bind_create_role(b: &mut Binder, kind: RoleStmtKind, name: &Ident, options: &[RoleOptionItem]) -> Result<BoundStatement> {
    let spec = create_role_spec(b, kind, name, options)?;
    Ok(BoundStatement::CreateRole(Box::new(spec)))
}

/// `Statement::CreateDatabase`: sqlparser's dialect forms. PostgreSQL's own grammar is parsed by
/// `parser_extra` and bound by [`bind_create_database_options`].
pub fn bind_create_database(b: &mut Binder, stmt: &Statement) -> Result<BoundStatement> {
    let Statement::CreateDatabase { db_name, .. } = stmt else {
        return Err(PgError::internal("binder: bind_create_database called for another statement"));
    };
    let pos = obj_pos(b, db_name);
    Err(diag::syntax("syntax error", pos))
}

/// The option called `name`, unless its value is `DEFAULT`.
fn given_option<'a>(options: &'a [DatabaseOption], name: &str) -> Option<&'a DatabaseOption> {
    options.iter().find(|o| o.name == name && o.value != DatabaseOptionValue::Default)
}

/// PG `defGetBoolean` of a database option.
fn database_boolean(options: &[DatabaseOption], name: &str) -> Result<Option<bool>> {
    match given_option(options, name).map(|o| &o.value) {
        None => Ok(None),
        Some(DatabaseOptionValue::Integer(n @ (0 | 1))) => Ok(Some(*n == 1)),
        Some(DatabaseOptionValue::Text(s)) if ["true", "on"].iter().any(|t| s.eq_ignore_ascii_case(t)) => Ok(Some(true)),
        Some(DatabaseOptionValue::Text(s)) if ["false", "off"].iter().any(|t| s.eq_ignore_ascii_case(t)) => Ok(Some(false)),
        Some(_) => Err(PgError::new(SqlState::SYNTAX_ERROR, format!("{name} requires a Boolean value"))),
    }
}

/// The `CONNECTION LIMIT` of a database: an integer from -1 up.
fn database_connection_limit(options: &[DatabaseOption]) -> Result<Option<i32>> {
    match given_option(options, "connection_limit").map(|o| &o.value) {
        None => Ok(None),
        Some(DatabaseOptionValue::Integer(n)) => match i32::try_from(*n) {
            Ok(n) if n >= -1 => Ok(Some(n)),
            _ => Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid connection limit: {n}"))),
        },
        Some(_) => Err(PgError::new(SqlState::SYNTAX_ERROR, "connection_limit requires an integer value")),
    }
}

/// PG `AlterDatabase`'s checks of its option list, before it looks at the database. A value of `DEFAULT`
/// sets the value a new database gets.
pub(in crate::binder) fn bind_alter_database_options(name: String, options: &[DatabaseOption]) -> Result<AlterAction> {
    for (i, option) in options.iter().enumerate() {
        if !["is_template", "allow_connections", "connection_limit", "tablespace"].contains(&option.name.as_str()) {
            return Err(diag::syntax(format!("option \"{}\" not recognized", option.name), option.pos));
        }
        if options.iter().take(i).any(|o| o.name == option.name) {
            return Err(conflicting_options(option.pos));
        }
    }
    if let Some(option) = options.iter().find(|o| o.name == "tablespace") {
        if options.len() != 1 {
            let e = "option \"tablespace\" cannot be specified with other options";
            return Err(diag::with_position(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, e), option.pos));
        }
        let tablespace = match &option.value {
            DatabaseOptionValue::Integer(n) => n.to_string(),
            DatabaseOptionValue::Text(s) => s.clone(),
            DatabaseOptionValue::Default => {
                return Err(PgError::new(SqlState::SYNTAX_ERROR, "tablespace requires a parameter"));
            }
        };
        return Ok(AlterAction::DatabaseTablespace { name, tablespace });
    }
    let listed = |name: &str| options.iter().any(|o| o.name == name);
    let is_template = database_boolean(options, "is_template")?.or(listed("is_template").then_some(false));
    let allow_conn = database_boolean(options, "allow_connections")?.or(listed("allow_connections").then_some(true));
    let conn_limit = database_connection_limit(options)?.or(listed("connection_limit").then_some(-1));
    Ok(AlterAction::DatabaseOptions { name, allow_conn, conn_limit, is_template })
}

/// PG `createdb`'s option checks that need no catalog, in its order: first the names of all options, then
/// their values.
pub fn bind_create_database_options(b: &mut Binder, name: &Ident, options: &[DatabaseOption]) -> Result<BoundStatement> {
    const KNOWN: [&str; 18] = [
        "tablespace", "owner", "template", "encoding", "locale", "builtin_locale", "lc_collate", "lc_ctype", "icu_locale",
        "icu_rules", "locale_provider", "is_template", "allow_connections", "connection_limit", "collation_version",
        "location", "oid", "strategy",
    ];
    let mut oid = None;
    for (i, option) in options.iter().enumerate() {
        let known = KNOWN.contains(&option.name.as_str());
        match option.name.as_str() {
            "location" => {
                let e = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "LOCATION is not supported anymore")
                    .with_severity(pgarbor_common::Severity::Warning)
                    .with_hint("Consider using tablespaces instead.");
                b.notice(diag::with_position(e, option.pos));
            }
            _ if !known => {
                let e = format!("option \"{}\" not recognized", option.name);
                return Err(diag::syntax(&e, option.pos));
            }
            n if options.iter().take(i).any(|o| o.name == n) => return Err(conflicting_options(option.pos)),
            "oid" => oid = database_oid(&option.value)?,
            _ => {}
        }
    }
    let given = |name: &str| given_option(options, name);
    let text = |name: &str| {
        given(name).map(|o| match &o.value {
            DatabaseOptionValue::Integer(n) => n.to_string(),
            DatabaseOptionValue::Text(s) => s.clone(),
            DatabaseOptionValue::Default => String::new(),
        })
    };
    let encoding = given("encoding").map(database_encoding).transpose()?;
    let (locale, builtin_locale, icu_locale) = (text("locale"), text("builtin_locale"), text("icu_locale"));
    let locale_provider = match text("locale_provider") {
        None => None,
        Some(p) if p.eq_ignore_ascii_case("builtin") => Some(b'b'),
        Some(p) if p.eq_ignore_ascii_case("icu") => Some(b'i'),
        Some(p) if p.eq_ignore_ascii_case("libc") => Some(b'c'),
        Some(p) => {
            return Err(PgError::new(SqlState::INVALID_OBJECT_DEFINITION, format!("unrecognized locale provider: {p}")));
        }
    };
    let is_template = database_boolean(options, "is_template")?.unwrap_or(false);
    let allow_connections = database_boolean(options, "allow_connections")?.unwrap_or(true);
    let connection_limit = database_connection_limit(options)?.unwrap_or(-1);
    Ok(BoundStatement::CreateDatabase(Box::new(BoundCreateDatabase {
        name: b.ident(name),
        owner: text("owner"),
        template: text("template"),
        encoding,
        lc_collate: text("lc_collate").or_else(|| locale.clone()),
        lc_ctype: text("lc_ctype").or_else(|| locale.clone()),
        is_builtin_locale: builtin_locale.is_some(),
        is_icu_locale: icu_locale.is_some(),
        locale: icu_locale.or(builtin_locale).or(locale),
        icu_rules: text("icu_rules"),
        locale_provider,
        collation_version: text("collation_version"),
        connection_limit,
        is_template,
        allow_connections,
        tablespace: text("tablespace"),
        strategy: text("strategy"),
        oid,
    })))
}

fn database_oid(value: &DatabaseOptionValue) -> Result<Option<pgarbor_common::Oid>> {
    let number = match value {
        DatabaseOptionValue::Default => None,
        DatabaseOptionValue::Integer(n) => u32::try_from(*n).ok(),
        // A number beyond the range of an integer.
        DatabaseOptionValue::Text(s) => s.parse::<u32>().ok().filter(|n| i32::try_from(*n).is_err()),
    };
    let number = number.ok_or_else(|| PgError::new(SqlState::SYNTAX_ERROR, "oid requires a numeric value"))?;
    if number < pgarbor_common::FIRST_NORMAL_OID {
        let e = format!("OIDs less than {} are reserved for system objects", pgarbor_common::FIRST_NORMAL_OID);
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, e));
    }
    Ok(Some(number))
}

/// The server encoding an `ENCODING` option names by number or by name.
fn database_encoding(option: &DatabaseOption) -> Result<i32> {
    use pgarbor_catalog::ext::encoding_number;
    use pgarbor_types::text::encoding::is_server_encoding;
    let (encoding, problem) = match &option.value {
        DatabaseOptionValue::Integer(n) => (i32::try_from(*n).ok(), format!("{n} is not a valid encoding code")),
        DatabaseOptionValue::Text(s) => (Some(encoding_number(s)), format!("{s} is not a valid encoding name")),
        DatabaseOptionValue::Default => (None, "encoding requires a parameter".to_string()),
    };
    encoding
        .filter(|e| is_server_encoding(*e))
        .ok_or_else(|| diag::with_position(PgError::new(SqlState::UNDEFINED_OBJECT, problem), option.pos))
}
