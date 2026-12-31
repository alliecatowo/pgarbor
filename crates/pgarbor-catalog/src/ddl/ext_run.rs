//! Dispatch of one [`ExtDdl`] statement (amendment pgarbor-catalog-09) and COMMENT ON /
//! ALTER EXTENSION ADD|DROP object resolution for the extensibility kinds.
use crate::ddl::ext_operator::{lookup_oper_with_args, resolve_tn};
use crate::ddl::ext_spec::*;
use crate::env::CatalogEnv;
use crate::snapshot::ClassRef;
use crate::errors;
use pgarbor_types::catalog_data::ProcKind;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::names::display_name;
use crate::model::*;
use crate::ownership::Written;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};

impl<'a> CatalogTxn<'a> {
    /// Execute one extensibility statement.
    pub fn run_ext(&mut self, stmt: &ExtDdl) -> Result<()> {
        match stmt {
            ExtDdl::CreateStatistics(spec) => self.create_statistics(spec),
            ExtDdl::AlterStatistics { name, action } => self.alter_statistics(name, action),
            ExtDdl::SetStatisticsTarget { name, if_exists, target } => self.set_statistics_target(name, *if_exists, *target),
            ExtDdl::DropStatistics { names, if_exists, cascade } => self.drop_statistics(names, *if_exists, *cascade),
            ExtDdl::CreateTsConfig { name, defs } => self.create_ts_config(name, defs),
            ExtDdl::CreateType { name, definition } => match definition {
                TypeDefinition::Shell => self.create_shell_type(name).map(|_| ()),
                TypeDefinition::Base(defs) => self.create_base_type(name, defs).map(|_| ()),
                TypeDefinition::Range(defs) => self.create_range_type(name, defs).map(|_| ()),
            },
            ExtDdl::AlterTypeSet { ty, defs } => self.alter_base_type(*ty, defs),
            ExtDdl::AlterTsConfig { name, action } => self.alter_ts_config(name, action),
            ExtDdl::MapTsConfig { name, tokens, action } => self.map_ts_config(name, tokens, action),
            ExtDdl::DropTsConfig { names, if_exists, cascade } => self.drop_ts_configs(names, *if_exists, *cascade),
            ExtDdl::CreateTsDictionary { name, defs } => self.create_ts_dict(name, defs),
            ExtDdl::AlterTsDictionaryOptions { name, defs } => self.alter_ts_dict_options(name, defs),
            ExtDdl::AlterTsDictionary { name, action } => self.alter_ts_dict(name, action),
            ExtDdl::DropTsDictionaries { names, if_exists, cascade } => self.drop_ts_dicts(names, *if_exists, *cascade),
            ExtDdl::CreateTsSupport { template, name, defs } => self.create_ts_support(*template, name, defs),
            ExtDdl::AlterTsSupport { template, name, action } => self.alter_ts_support(*template, name, action),
            ExtDdl::DropTsParsers { template, names, if_exists, cascade } => {
                self.drop_ts_parsers(*template, names, *if_exists, *cascade)
            }
            ExtDdl::CreateOperator { name, defs } => self.create_operator(name, defs).map(|_| ()),
            ExtDdl::AlterOperatorSet { op, defs } => self.alter_operator_set(op, defs),
            ExtDdl::AlterOperatorOwner { op, owner } => self.alter_operator_owner(op, *owner),
            ExtDdl::AlterOperatorSchema { op, schema } => self.alter_operator_schema(op, schema),
            ExtDdl::DropOperators { if_exists, ops, cascade } => self.drop_operators(*if_exists, ops, *cascade),
            ExtDdl::CreateAggregate { or_replace, name, args, defs } => {
                self.create_aggregate(*or_replace, name, args.as_ref(), defs).map(|_| ())
            }
            ExtDdl::Comment { object, text } => {
                let env = self.env()?;
                let addr = resolve_ext_object(&env, object, false)?
                    .ok_or_else(|| PgError::internal("COMMENT target not resolved"))?;
                let written = object.written();
                let written = written.as_ref().map(|(word, name)| Written { word: *word, name });
                self.comment_on_ext(&addr, written, text.as_deref())
            }
            ExtDdl::CreateOpFamily { name, method } => self.create_opfamily(name, method).map(|_| ()),
            ExtDdl::AlterOpFamilyAdd { name, method, items } => self.alter_opfamily_add(name, method, items),
            ExtDdl::AlterOpFamilyDrop { name, method, items } => self.alter_opfamily_drop(name, method, items),
            ExtDdl::AlterOpFamily { name, method, action } => self.alter_opclass_generic(true, name, method, action),
            ExtDdl::DropOpFamilies { if_exists, names, method, cascade } => {
                self.drop_opclasses(true, *if_exists, names, method, *cascade)
            }
            ExtDdl::CreateOpClass { name, is_default, for_type, method, family, items } => self
                .create_opclass(name, *is_default, for_type, method, family.as_ref(), items)
                .map(|_| ()),
            ExtDdl::AlterOpClass { name, method, action } => self.alter_opclass_generic(false, name, method, action),
            ExtDdl::DropOpClasses { if_exists, names, method, cascade } => {
                self.drop_opclasses(false, *if_exists, names, method, *cascade)
            }
            ExtDdl::CreateEventTrigger { name, event, filters, function } => {
                self.create_event_trigger(name, event, filters, function)
            }
            ExtDdl::AlterEventTrigger { name, enabled, action } => self.alter_event_trigger(name, *enabled, action.as_ref()),
            ExtDdl::DropEventTriggers { if_exists, names, cascade } => self.drop_event_triggers(*if_exists, names, *cascade),
            ExtDdl::CreatePublication { name, all_tables, defs, tables, schemas } => {
                self.create_publication(name, *all_tables, defs, tables, schemas).map(|_| ())
            }
            ExtDdl::DropPublications { if_exists, names, cascade } => self.drop_publications(*if_exists, names, *cascade),
            ExtDdl::AlterPublicationOptions { name, defs } => self.alter_publication_options(name, defs),
            ExtDdl::AlterPublication { name, action } => self.alter_publication(name, action),
            ExtDdl::CreateSubscription { name, conninfo, publications, defs } => {
                self.create_subscription(name, conninfo, publications, defs)
            }
            ExtDdl::AlterSubscription { name, change } => self.alter_subscription(name, change),
            ExtDdl::DropSubscription { name, if_exists } => self.drop_subscription(name, *if_exists),
            ExtDdl::AlterPublicationMembers { name, op, tables, schemas } => {
                self.alter_publication_members(name, *op, tables, schemas)
            }
            ExtDdl::CreateCast { source, target, func, inout, context } => {
                self.create_cast(source, target, func.as_ref(), *inout, *context).map(|_| ())
            }
            ExtDdl::DropCast { if_exists, source, target, cascade } => self.drop_cast(*if_exists, source, target, *cascade),
            ExtDdl::CreateConversion { is_default, name, for_encoding, to_encoding, func } => {
                self.create_conversion(*is_default, name, for_encoding, to_encoding, func).map(|_| ())
            }
            ExtDdl::AlterConversion { name, action } => {
                let addr = self.conversion_addr(name)?;
                self.alter_ext_generic(&addr, action)
            }
            ExtDdl::DropConversions { if_exists, names, cascade } => {
                self.drop_named_ext(ObjClass::Conversion, "conversion", *if_exists, names, *cascade)
            }
            ExtDdl::CreateCollation { if_not_exists, name, from, defs } => {
                self.create_collation(*if_not_exists, name, from.as_ref(), defs).map(|_| ())
            }
            ExtDdl::AlterCollation { name, action } => self.alter_collation(name, action.as_ref()),
            ExtDdl::DropCollations { if_exists, names, cascade } => {
                self.drop_named_ext(ObjClass::Collation, "collation", *if_exists, names, *cascade)
            }
            // The SQL statements of an extension's script need the executor (`ddl_ext::create_extension`).
            ExtDdl::CreateExtension { .. } => Err(PgError::internal("CREATE EXTENSION reached the catalog without the executor")),
            ExtDdl::AlterExtensionUpdate { .. } => Err(PgError::internal("ALTER EXTENSION UPDATE reached the catalog without the executor")),
            ExtDdl::AlterExtensionSchema { .. } => Err(PgError::internal("ALTER EXTENSION SET SCHEMA reached the catalog without the executor")),
            ExtDdl::AlterExtensionMember { name, add, object } => self.alter_extension_member(name, *add, object),
            ExtDdl::DependsOnExtension { object, no, extension, .. } => self.alter_depends_on_extension(object, *no, extension),
            ExtDdl::DropExtensions { if_exists, names, cascade } => self.drop_extensions(*if_exists, names, *cascade),
            ExtDdl::CreateAccessMethod { name, index, handler } => self.create_access_method(name, *index, handler).map(|_| ()),
            ExtDdl::DropAccessMethod { if_exists, names, cascade } => self.drop_access_methods(*if_exists, names, *cascade),
            // Option validators need it too (`run_foreign`).
            ExtDdl::Foreign(_) => Err(PgError::internal("a foreign object statement reached the catalog without the executor")),
            ExtDdl::CreateLanguage { or_replace, trusted, name, handler, inline, validator } => self
                .create_language(*or_replace, *trusted, name, handler, inline.as_ref(), validator.as_ref())
                .map(|_| ()),
            ExtDdl::AlterLanguage { name, action } => self.alter_language(name, action),
            ExtDdl::DropLanguages { if_exists, names, cascade } => self.drop_languages(*if_exists, names, *cascade),
            ExtDdl::CreateTransform { or_replace, for_type, language, from_sql, to_sql } => self
                .create_transform(*or_replace, for_type, language, from_sql.as_ref(), to_sql.as_ref())
                .map(|_| ()),
            ExtDdl::DropTransform { if_exists, for_type, language, cascade } => {
                self.drop_transform(*if_exists, for_type, language, *cascade)
            }
            ExtDdl::SecurityLabel { provider, object, label } => {
                let provider = crate::seclabel::find_provider(provider.as_deref())?;
                let env = self.env()?;
                let addr = resolve_ext_object(&env, object, false)?
                    .ok_or_else(|| PgError::internal("SECURITY LABEL target not resolved"))?;
                self.security_label(&addr, &provider, label.as_deref())
            }
        }
    }

    /// COMMENT ON for any address (extensibility kinds included): ownership as PG
    /// `check_object_ownership` (casts: owner of the source or target type).
    fn comment_on_ext(&mut self, addr: &ObjectAddress, written: Option<Written>, text: Option<&str>) -> Result<()> {
        if let Some(written) = written {
            self.require_owner_of(addr, written)?;
        }
        match addr.class {
            ObjClass::Operator
            | ObjClass::OpClass
            | ObjClass::OpFamily
            | ObjClass::Conversion
            | ObjClass::Collation
            | ObjClass::Statistic
            | ObjClass::Language
            | ObjClass::ForeignDataWrapper
            | ObjClass::ForeignServer
            | ObjClass::Extension => {
                self.require_owner(addr)?;
                let key = DescriptionKey { objoid: addr.oid, classoid: addr.class.classid(), objsubid: 0 };
                self.set_description(key, text)
            }
            ObjClass::Cast => {
                let env = self.env()?;
                let cast = env.cast_info(addr.oid).ok_or_else(|| crate::errors::cache_lookup_failed("cast", addr.oid))?;
                self.require_cast_owner(cast.source, cast.target)?;
                let key = DescriptionKey { objoid: addr.oid, classoid: addr.class.classid(), objsubid: 0 };
                self.set_description(key, text)
            }
            ObjClass::Transform => {
                let snap = self.snapshot()?;
                let t = snap.transform(addr.oid).ok_or_else(|| crate::errors::cache_lookup_failed("transform", addr.oid))?;
                self.require_owner(&ObjectAddress::type_(t.type_oid))?;
                let key = DescriptionKey { objoid: addr.oid, classoid: addr.class.classid(), objsubid: 0 };
                self.set_description(key, text)
            }
            _ => self.comment_on(addr, text),
        }
    }

    /// PG `check_object_ownership` for casts: owner of the source or the target type, else 42501
    /// `must be owner of type x or type y`.
    pub fn require_cast_owner(&mut self, source: Oid, target: Oid) -> Result<()> {
        if self.current_is_superuser_ext()? {
            return Ok(());
        }
        let s = self.require_owner(&ObjectAddress::type_(source));
        let t = self.require_owner(&ObjectAddress::type_(target));
        if s.is_ok() || t.is_ok() {
            return Ok(());
        }
        let env = self.env()?;
        Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!(
                "must be owner of type {} or type {}",
                pgarbor_types::names::display_name(&env, source),
                pgarbor_types::names::display_name(&env, target)
            ),
        ))
    }
}

/// Resolve an [`ExtObjRef`] to an address (PG `get_object_address`). `missing_ok` returns `Ok(None)`
/// for a missing object.
pub fn resolve_ext_object(env: &CatalogEnv, r: &ExtObjRef, missing_ok: bool) -> Result<Option<ObjectAddress>> {
    match r {
        ExtObjRef::Address(a) => Ok(Some(*a)),
        ExtObjRef::Unresolved(e) => Err((**e).clone()),
        ExtObjRef::Domain(tn) => {
            let oid = resolve_tn(env, tn)?;
            if !env.snapshot().type_obj(oid).is_some_and(|t| t.is_domain()) {
                // PG `TypeNameToString`: a grammar spelling (`int`) is named `pg_catalog.int4`.
                let element = resolve_tn(env, &pgarbor_types::names::TypeName { array_dims: 0, ..tn.clone() })?;
                let name = match (&tn.schema, pgarbor_types::TypeEnv::type_info(env, element)) {
                    (Some(schema), _) => format!("{schema}.{}", tn.name),
                    (None, Some(info)) if info.name != tn.name => format!("pg_catalog.{}", info.name),
                    (None, _) => tn.name.clone(),
                };
                let written = format!("{name}{}", "[]".repeat(tn.array_dims as usize));
                return Err(crate::errors::drop_not_a_domain(&written));
            }
            Ok(Some(ObjectAddress::type_(oid)))
        }
        ExtObjRef::Relation { keyword, name } => resolve_relation_member(env, keyword, name).map(Some),
        ExtObjRef::Column { table, column } => resolve_column_member(env, table, column).map(Some),
        ExtObjRef::Type { domain, name } => {
            let oid = crate::ddl::ext_operator::resolve_tn(env, name)?;
            if *domain && env.type_info(oid).is_none_or(|t| t.typtype != b'd') {
                let shown = display_name(env, oid);
                return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{shown}\" is not a domain")));
            }
            Ok(Some(ObjectAddress::type_(oid)))
        }
        ExtObjRef::Trigger { name, table } => {
            let relation = env.resolve_relation(table.schema.as_deref(), &table.name)?.oid;
            let found = env.snapshot().data().triggers.values().find(|t| t.relation == relation && t.name == *name);
            match found {
                Some(t) => Ok(Some(ObjectAddress::new(ObjClass::Trigger, t.oid))),
                None => Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!("trigger \"{name}\" for table \"{}\" does not exist", table.name),
                )),
            }
        }
        ExtObjRef::Schema(name) => Ok(Some(ObjectAddress::new(ObjClass::Namespace, env.namespace_oid(name)?))),
        ExtObjRef::Routine { keyword, func } => resolve_routine_member(env, keyword, func).map(Some),
        ExtObjRef::Operator(op) => {
            Ok(lookup_oper_with_args(env, op, missing_ok)?.map(|o| ObjectAddress::new(ObjClass::Operator, o)))
        }
        ExtObjRef::Aggregate(agg) => Ok(crate::ddl::ext_aggregate::lookup_aggregate(env, agg, missing_ok)?.map(ObjectAddress::proc)),
        ExtObjRef::OpClass { name, method } => {
            let am = env.access_method_oid(method).ok_or_else(|| crate::ext::access_method_does_not_exist(method))?;
            match env.lookup_opclass(am, name.schema.as_deref(), &name.name)? {
                Some(o) => Ok(Some(ObjectAddress::new(ObjClass::OpClass, o))),
                None if missing_ok => Ok(None),
                None => Err(crate::ext::opclass_does_not_exist(&name.display(), method)),
            }
        }
        ExtObjRef::OpFamily { name, method } => {
            let am = env.access_method_oid(method).ok_or_else(|| crate::ext::access_method_does_not_exist(method))?;
            match env.lookup_opfamily(am, name.schema.as_deref(), &name.name)? {
                Some(o) => Ok(Some(ObjectAddress::new(ObjClass::OpFamily, o))),
                None if missing_ok => Ok(None),
                None => Err(crate::ext::opfamily_does_not_exist(&name.display(), method)),
            }
        }
        ExtObjRef::Cast { source, target } => {
            let s = resolve_tn(env, source)?;
            let t = resolve_tn(env, target)?;
            match env.find_cast(s, t) {
                Some(c) => Ok(Some(ObjectAddress::new(ObjClass::Cast, c.oid))),
                None if missing_ok => Ok(None),
                None => Err(PgError::new(
                    SqlState::UNDEFINED_OBJECT,
                    format!(
                        "cast from type {} to type {} does not exist",
                        pgarbor_types::names::display_name(env, s),
                        pgarbor_types::names::display_name(env, t)
                    ),
                )),
            }
        }
        ExtObjRef::Subscription(name) => {
            match env.snapshot().subscriptions().into_iter().find(|s| s.database == env.database() && &s.name == name) {
                Some(s) => Ok(Some(ObjectAddress::new(ObjClass::Subscription, s.oid))),
                None if missing_ok => Ok(None),
                None => Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("subscription \"{name}\" does not exist"))),
            }
        }
        ExtObjRef::Publication(name) => match env.snapshot().publications().into_iter().find(|p| &p.name == name) {
            Some(p) => Ok(Some(ObjectAddress::new(ObjClass::Publication, p.oid))),
            None if missing_ok => Ok(None),
            None => Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("publication \"{name}\" does not exist"))),
        },
        ExtObjRef::EventTrigger(name) => match env.snapshot().event_triggers().find(|t| &t.name == name) {
            Some(t) => Ok(Some(ObjectAddress::new(ObjClass::EventTrigger, t.oid))),
            None if missing_ok => Ok(None),
            None => Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("event trigger \"{name}\" does not exist"))),
        },
        ExtObjRef::Conversion(name) => match env.lookup_conversion(name.schema.as_deref(), &name.name)? {
            Some(o) => Ok(Some(ObjectAddress::new(ObjClass::Conversion, o))),
            None if missing_ok => Ok(None),
            None => Err(PgError::new(
                SqlState::UNDEFINED_OBJECT,
                format!("conversion \"{}\" does not exist", name.display()),
            )),
        },
        ExtObjRef::Collation(name) => match env.collation_oid(name.schema.as_deref(), &name.name) {
            Ok(o) => Ok(Some(ObjectAddress::new(ObjClass::Collation, o))),
            Err(e) if missing_ok && e.sqlstate == SqlState::UNDEFINED_OBJECT => Ok(None),
            Err(e) => Err(e),
        },
        ExtObjRef::Statistic(name) => crate::ddl::statistics::resolve(env, name, missing_ok),
        ExtObjRef::Language(name) => match env.snapshot().language_by_name(name) {
            Some(l) => Ok(Some(ObjectAddress::new(ObjClass::Language, l.oid))),
            None if missing_ok => Ok(None),
            None => Err(crate::ext::language_does_not_exist(name)),
        },
        ExtObjRef::Transform { for_type, language } => {
            let ty = resolve_tn(env, for_type)?;
            let lang = env.snapshot().language_by_name(language);
            match lang.as_ref().and_then(|l| env.snapshot().transform_for(ty, l.oid)) {
                Some(t) => Ok(Some(ObjectAddress::new(ObjClass::Transform, t.oid))),
                None if missing_ok => Ok(None),
                None if lang.is_none() => Err(crate::ext::language_does_not_exist(language)),
                None => Err(crate::ddl::ext_language::transform_does_not_exist(env, ty, language)),
            }
        }
        ExtObjRef::Extension(name) => match env.extension_oid(name) {
            Some(o) => Ok(Some(ObjectAddress::new(ObjClass::Extension, o))),
            None if missing_ok => Ok(None),
            None => Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist"))),
        },
        ExtObjRef::LargeObject(oid) => Ok(Some(ObjectAddress::new(ObjClass::LargeObject, *oid))),
    }
}

/// The address of `table.column` (PG `get_object_address_attribute`): the columns of a sequence are
/// `last_value`, `log_cnt` and `is_called`.
fn resolve_column_member(env: &CatalogEnv, table: &QName, column: &str) -> Result<ObjectAddress> {
    let snap = env.snapshot();
    let class = env.resolve_class(table.schema.as_deref(), &table.name)?;
    let (oid, attnum) = match class {
        ClassRef::Sequence(oid) => {
            let attnum = crate::ddl::seclabel::SEQUENCE_COLUMNS.iter().position(|c| *c == column).map(|i| i as i16 + 1);
            (oid, attnum)
        }
        ClassRef::Relation(oid) => {
            let attnum = snap.relation(oid).and_then(|r| r.column_by_name(column)).filter(|c| !c.dropped).map(|c| c.attnum);
            (oid, attnum)
        }
        ClassRef::Index(oid) => {
            // PG `get_object_address_attribute` finds index columns too; callers (`ExecSecLabelStmt`,
            // `CommentObject`) reject unsupported relkinds with 42809.
            let attnum = snap.index(oid).and_then(|i| i.keys.iter().position(|k| k.name == column)).map(|p| p as i16 + 1);
            (oid, attnum)
        }
        ClassRef::SystemIndex(oid) => {
            let attnum = crate::builtin::system_rel(oid)
                .and_then(|r| r.columns.iter().find(|c| c.name == column))
                .map(|c| c.attnum);
            (oid, attnum)
        }
    };
    let attnum = attnum.ok_or_else(|| {
        let rel = snap.class_identity(oid).map_or(table.name.as_str(), |(_, n, _)| n);
        PgError::new(SqlState::UNDEFINED_COLUMN, format!("column \"{column}\" of relation \"{rel}\" does not exist"))
    })?;
    Ok(ObjectAddress::column(oid, attnum))
}

fn resolve_relation_member(env: &CatalogEnv, keyword: &str, name: &QName) -> Result<ObjectAddress> {
    use RelKind::{ForeignTable, Index, MatView, PartitionedIndex, PartitionedTable, Sequence, Table, View};
    let wanted: &[RelKind] = match keyword.to_ascii_lowercase().as_str() {
        "table" => &[Table, PartitionedTable],
        "view" => &[View],
        "materialized view" => &[MatView],
        "sequence" => &[Sequence],
        "index" => &[Index, PartitionedIndex],
        "foreign table" => &[ForeignTable],
        // PG 18.7 `gram.y` `object_type_any_name`: all relation-like kinds are listed above.
        _ => return Err(PgError::internal(format!("unexpected relation object kind {keyword:?} in ALTER EXTENSION"))),
    };
    let class = env.resolve_class(name.schema.as_deref(), &name.name)?;
    let (oid, kind) = match class {
        ClassRef::Sequence(oid) => (oid, Some(Sequence)),
        ClassRef::Index(oid) => (oid, env.snapshot().index(oid).map(|_| Index)),
        ClassRef::Relation(oid) => (oid, env.snapshot().relation(oid).map(|r| r.kind)),
        ClassRef::SystemIndex(oid) => (oid, Some(Index)),
    };
    if !kind.is_some_and(|k| wanted.contains(&k)) {
        let article = if keyword.eq_ignore_ascii_case("index") { "an" } else { "a" };
        let word = keyword.to_ascii_lowercase();
        return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not {article} {word}", name.name)));
    }
    Ok(ObjectAddress::relation(oid))
}

fn resolve_routine_member(env: &CatalogEnv, keyword: &str, func: &FuncRef) -> Result<ObjectAddress> {
    if keyword.eq_ignore_ascii_case("function") {
        return Ok(ObjectAddress::proc(crate::ddl::ext_operator::lookup_func_ref(env, func)?));
    }
    let procedure = keyword.eq_ignore_ascii_case("procedure");
    let shown = func.name.display();
    let types = match &func.args {
        Some(args) => Some(args.iter().map(|a| crate::ddl::ext_operator::resolve_tn(env, a)).collect::<Result<Vec<Oid>>>()?),
        None => None,
    };
    let cands = env.function_candidates(func.name.schema.as_deref(), &func.name.name)?;
    // PG names the signature whenever an argument list was written, even an empty one.
    let signature = types.as_ref().map(|t| crate::ddl::ext_operator::func_signature(env, &func.name, t));
    let written = signature.as_deref().unwrap_or(&shown);
    let mut found = cands.iter().filter(|c| match &types {
        Some(t) => c.arg_types == *t,
        None => !procedure || c.kind == ProcKind::Procedure,
    });
    match (found.next(), found.next()) {
        (Some(c), None) if procedure && c.kind != ProcKind::Procedure => Err(errors::wrong_routine_kind(written, "procedure")),
        (Some(c), None) => Ok(ObjectAddress::proc(c.oid)),
        (Some(_), Some(_)) => Err(errors::function_name_not_unique(&shown)),
        _ => {
            // PG words a missing ROUTINE as a missing function.
            let kind = if procedure { "procedure" } else { "function" };
            Err(match &signature {
                Some(s) if procedure => errors::procedure_does_not_exist(s),
                Some(s) => errors::function_does_not_exist(s),
                None => errors::no_function_named(kind, &shown),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ddl::spec::{ColumnSpec, CreateTableSpec};
    use crate::seclabel::LabelProvider;
    use crate::testing;
    use pgarbor_types::TypeId;

    fn test_provider() -> LabelProvider {
        LabelProvider { name: "dummy".into(), check: std::sync::Arc::new(|_, _| Ok(())) }
    }

    #[test]
    fn security_label_on_index_column_is_42809() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let tspec = CreateTableSpec {
            namespace: 2200,
            name: "t_idx".into(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", TypeId::INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let mut idx_oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let table = t.create_table(&tspec)?.expect("created table").table;
            idx_oid = t.new_oid()?;
            t.put(CatalogObject::Index(Index {
                checked_with: 0,
                filenode: 0,
                tablespace: 0,
                oid: idx_oid,
                name: "t_idx_a_idx".into(),
                namespace: 2200,
                table,
                owner: 10,
                method: IndexMethod::Btree,
                user_am: 0,
                keys: vec![IndexKey {
                    column: Some(1),
                    expr: None,
                    name: "a".into(),
                    type_id: TypeId::INT4,
                    collation: 0,
                    expr_collation: 0,
                    opclass: 1978,
                    descending: false,
                    nulls_first: false,
                    stat_target: None,
                    opclass_options: Vec::new(),
                    entry_collation: 0,
                }],
                n_key_columns: 1,
                unique: false,
                nulls_not_distinct: false,
                primary: false,
                exclusion: false,
                immediate: true,
                clustered: false,
                valid: true,
                state: Default::default(),
                replident: false,
                predicate: None,
                constraint: None,
                options: Vec::new(),
                persistence: Persistence::Permanent,
                parent: 0,
                citext_by_ctype: true,
                keys_by_opclass: true,
            }))
        })?;
        let idx_col = QName { schema: Some("public".into()), name: "t_idx_a_idx".into() };
        let addr = resolve_column_member(&env, &idx_col, "a")?;
        assert_eq!(addr, ObjectAddress::column(idx_oid, 1));
        let err = testing::run(&mut kv, &env, |t| t.security_label(&addr, &test_provider(), Some("lbl"))).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(err.message, "cannot set security label on relation \"t_idx_a_idx\"");
        assert_eq!(err.detail.as_deref(), Some("This operation is not supported for indexes."));

        // Missing column on an index reports 42703.
        let missing = resolve_column_member(&env, &idx_col, "no_such_col").unwrap_err();
        assert_eq!(missing.sqlstate, SqlState::UNDEFINED_COLUMN);
        assert_eq!(missing.message, "column \"no_such_col\" of relation \"t_idx_a_idx\" does not exist");

        // System index column also resolves and is rejected with 42809 by security_label.
        let sys_idx = crate::builtin::SYSTEM_RELS
            .iter()
            .find(|r| r.kind == b'i' && !r.columns.is_empty())
            .expect("builtin system index");
        let sys_qname = QName { schema: Some("pg_catalog".into()), name: sys_idx.name.into() };
        let sys_addr = resolve_column_member(&env, &sys_qname, sys_idx.columns[0].name)?;
        assert_eq!(sys_addr, ObjectAddress::column(sys_idx.oid, sys_idx.columns[0].attnum));
        let err = testing::run(&mut kv, &env, |t| t.security_label(&sys_addr, &test_provider(), Some("lbl"))).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(err.message, format!("cannot set security label on relation \"{}\"", sys_idx.name));
        assert_eq!(err.detail.as_deref(), Some("This operation is not supported for indexes."));
        Ok(())
    }

    #[test]
    fn resolve_relation_member_covers_pg187_object_type_any_name() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let rel = |oid: Oid, name: &str, kind: RelKind| Relation {
            filenode: 0,
            tablespace: 0,
            detach_pending: false,
            had_subclass: false,
            had_index: false,
            had_trigger: false,
            system_acls: Vec::new(),
            oid,
            name: name.into(),
            namespace: 2200,
            kind,
            owner: 10,
            persistence: Persistence::Permanent,
            on_commit: Default::default(),
            columns: vec![Column::new(1, "a", TypeId::INT4, 0)],
            rowtype: 0,
            array_type: 0,
            array_type_name: None,
            options: Vec::new(),
            acl: None,
            replica_identity: ReplicaIdentity::Default,
            row_security: false,
            force_row_security: false,
            toast: None,
            policies: Vec::new(),
            rules: Vec::new(),
            foreign: None,
            view: None,
            partition_key: None,
            partition_of: None,
            of_type: None,
            access_method: 0,
            inherits: Vec::new(),
        };
        let (mut tbl, mut vw, mut mv, mut ft, mut seq, mut ix) = (0, 0, 0, 0, 0, 0);
        let (_, env) = testing::run(&mut kv, &env, |t| {
            tbl = t.new_oid()?;
            t.put(CatalogObject::Relation(rel(tbl, "m_tbl", RelKind::Table)))?;
            vw = t.new_oid()?;
            t.put(CatalogObject::Relation(rel(vw, "m_vw", RelKind::View)))?;
            mv = t.new_oid()?;
            t.put(CatalogObject::Relation(rel(mv, "m_mv", RelKind::MatView)))?;
            ft = t.new_oid()?;
            t.put(CatalogObject::Relation(rel(ft, "m_ft", RelKind::ForeignTable)))?;
            seq = t.new_oid()?;
            t.put(CatalogObject::Sequence(Sequence {
                oid: seq,
                name: "m_seq".into(),
                namespace: 2200,
                owner: 10,
                persistence: Persistence::Permanent,
                type_oid: 20,
                start: 1,
                increment: 1,
                min: 1,
                max: i64::MAX,
                cache: 1,
                cycle: false,
                owned_by: None,
                identity: false,
                acl: None,
                column_acls: Default::default(),
            }))?;
            ix = t.new_oid()?;
            t.put(CatalogObject::Index(Index {
                checked_with: 0,
                filenode: 0,
                tablespace: 0,
                oid: ix,
                name: "m_ix".into(),
                namespace: 2200,
                table: tbl,
                owner: 10,
                method: IndexMethod::Btree,
                user_am: 0,
                keys: Vec::new(),
                n_key_columns: 0,
                unique: false,
                nulls_not_distinct: false,
                primary: false,
                exclusion: false,
                immediate: true,
                clustered: false,
                valid: true,
                state: Default::default(),
                replident: false,
                predicate: None,
                constraint: None,
                options: Vec::new(),
                persistence: Persistence::Permanent,
                parent: 0,
                citext_by_ctype: true,
                keys_by_opclass: true,
            }))
        })?;
        let q = |n: &str| QName { schema: Some("public".into()), name: n.into() };
        for (kw, name, oid) in [
            ("table", "m_tbl", tbl),
            ("view", "m_vw", vw),
            ("materialized view", "m_mv", mv),
            ("sequence", "m_seq", seq),
            ("index", "m_ix", ix),
            ("foreign table", "m_ft", ft),
        ] {
            assert_eq!(resolve_relation_member(&env, kw, &q(name))?, ObjectAddress::relation(oid));
        }
        let wrong = resolve_relation_member(&env, "view", &q("m_tbl")).unwrap_err();
        assert_eq!(wrong.sqlstate, SqlState::WRONG_OBJECT_TYPE);
        assert_eq!(wrong.message, "\"m_tbl\" is not a view");
        let bad = resolve_relation_member(&env, "bogus", &q("m_tbl")).unwrap_err();
        assert_eq!(bad.sqlstate, SqlState::INTERNAL_ERROR);
        Ok(())
    }

    #[test]
    fn resolve_ext_object_handles_language_event_trigger_publication_subscription() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (mut et_oid, mut pub_oid, mut sub_oid) = (0, 0, 0);
        let (_, env) = testing::run(&mut kv, &env, |t| {
            et_oid = t.new_oid()?;
            t.put_ext(ExtObject::EventTrigger(crate::model::ext::EventTrigger {
                oid: et_oid,
                name: "et_lbl".into(),
                owner: 10,
                event: "ddl_command_start".into(),
                func: 0,
                enabled: b'O',
                tags: Vec::new(),
            }))?;
            pub_oid = t.new_oid()?;
            t.put_ext(ExtObject::Publication(crate::model::ext::Publication {
                oid: pub_oid,
                name: "pub_lbl".into(),
                owner: 10,
                all_tables: true,
                insert: true,
                update: true,
                delete: true,
                truncate: true,
                via_partition_root: false,
                generated_stored: false,
            }))?;
            sub_oid = t.new_oid()?;
            t.put_ext(ExtObject::Subscription(crate::model::ext::Subscription {
                oid: sub_oid,
                database: env.database(),
                name: "sub_lbl".into(),
                owner: 10,
                conninfo: "dbname=test".into(),
                publications: vec!["pub_lbl".into()],
                enabled: false,
                slot_name: None,
                binary: false,
                streaming: b'f',
                two_phase: false,
                disable_on_error: false,
                password_required: true,
                run_as_owner: false,
                failover: false,
                origin: "any".into(),
                skip_lsn: 0,
                synchronous_commit: "off".into(),
            }))
        })?;
        let lang_addr = resolve_ext_object(&env, &ExtObjRef::Language("sql".into()), false)?.expect("sql lang");
        assert_eq!(lang_addr.class, ObjClass::Language);
        assert_eq!(resolve_ext_object(&env, &ExtObjRef::EventTrigger("et_lbl".into()), false)?, Some(ObjectAddress::new(ObjClass::EventTrigger, et_oid)));
        assert_eq!(resolve_ext_object(&env, &ExtObjRef::Publication("pub_lbl".into()), false)?, Some(ObjectAddress::new(ObjClass::Publication, pub_oid)));
        assert_eq!(resolve_ext_object(&env, &ExtObjRef::Subscription("sub_lbl".into()), false)?, Some(ObjectAddress::new(ObjClass::Subscription, sub_oid)));
        for missing in [
            ExtObjRef::Language("no_such_lang".into()),
            ExtObjRef::EventTrigger("no_such_et".into()),
            ExtObjRef::Publication("no_such_pub".into()),
            ExtObjRef::Subscription("no_such_sub".into()),
        ] {
            assert_eq!(resolve_ext_object(&env, &missing, true)?, None);
            assert_eq!(resolve_ext_object(&env, &missing, false).unwrap_err().sqlstate, SqlState::UNDEFINED_OBJECT);
        }
        Ok(())
    }
}
