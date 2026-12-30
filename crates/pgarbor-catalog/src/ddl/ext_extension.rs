//! ALTER/DROP EXTENSION and extension membership management.

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::context::TypeEnv;

use crate::ddl::ext_run::resolve_ext_object;
use crate::ddl::ext_spec::*;
use crate::ddl::spec::ExprRewriter;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::*;
use crate::ownership::Written;
use crate::txn::CatalogTxn;

impl<'a> CatalogTxn<'a> {
    /// ALTER EXTENSION ... SET SCHEMA: move every member that lives in a schema. All members
    /// must still be in the extension's schema.
    pub fn alter_extension_schema(&mut self, name: &str, schema: &str, rewriter: &dyn ExprRewriter) -> Result<()> {
        let env = self.env()?;
        let Some(oid) = env.extension_oid(name) else {
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist")));
        };
        // PG `LookupCreationNamespace` checks CREATE on the destination before ownership, and even
        // when no member has to move or the extension already is there.
        let target = env.namespace_oid(schema)?;
        self.require_schema_create(target)?;
        if let Err(e) = self.require_owner(&ObjectAddress::new(ObjClass::Extension, oid)) {
            return Err(if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE { errors::must_be_owner("extension", name) } else { e });
        }
        let (source, relocatable, maybe_user_ext) = match env.snapshot().user_extension(oid).cloned() {
            Some(e) => (e.namespace, e.relocatable, Some(e)),
            None => match env.snapshot().builtin_extensions().find(|e| e.oid == oid) {
                Some(e) => (e.namespace, e.relocatable, None),
                None => return Err(errors::cache_lookup_failed("extension", oid)),
            },
        };
        if maybe_user_ext.as_ref().is_some_and(|e| e.members.contains(&ObjectAddress::new(ObjClass::Namespace, target))) {
            return Err(PgError::new(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot move extension \"{name}\" into schema \"{schema}\" because the extension contains the schema"),
            ));
        }
        if target == source {
            return Ok(());
        }
        let refused = || PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("extension \"{name}\" does not support SET SCHEMA"));
        let Some(mut extension) = maybe_user_ext.filter(|_| relocatable) else {
            return Err(refused());
        };
        for member in extension.members.clone() {
            let env = self.env()?;
            let snap = env.snapshot();
            let current = match member.class {
                ObjClass::Type => snap.type_obj(member.oid).map(|t| t.namespace),
                ObjClass::Proc => snap.function(member.oid).map(|f| f.namespace),
                ObjClass::Relation => {
                    let relation = snap.relation(member.oid).map(|r| r.namespace);
                    relation.or_else(|| snap.sequence(member.oid).map(|s| s.namespace))
                }
                ObjClass::Operator
                | ObjClass::OpClass
                | ObjClass::OpFamily
                | ObjClass::Conversion
                | ObjClass::Collation
                | ObjClass::Statistic
                | ObjClass::TsConfig
                | ObjClass::TsDictionary
                | ObjClass::TsParser
                | ObjClass::TsTemplate => {
                    Some(self.ext_ns_owner(&member)?.0)
                }
                // PG `AlterObjectNamespace_oid` default branch: ignore object types without
                // schema-qualified names.
                _ => None,
            };
            let Some(current) = current else { continue };
            if current != source {
                let object = crate::describe::describe_existing(&env, &member)?;
                let old = snap.namespace(source).map(|n| n.name.clone()).unwrap_or_default();
                return Err(refused().with_detail(format!("{object} is not in the extension's schema \"{old}\"")));
            }
            match member.class {
                ObjClass::Type => self.set_type_schema(member.oid, target, rewriter)?,
                ObjClass::Proc => self.set_function_schema(member.oid, target, rewriter)?,
                ObjClass::Relation => self.set_relation_schema(member.oid, target, rewriter)?,
                _ => self.set_ext_schema(&member, target)?,
            }
        }
        extension.namespace = target;
        self.put_ext(ExtObject::Extension(extension))
    }

    /// `new` takes the place of `old` in what extensions own or are followed by.
    pub(crate) fn replace_dependent(&mut self, old: &ObjectAddress, new: &ObjectAddress) -> Result<()> {
        let extensions: Vec<Extension> = self
            .snapshot()?
            .user_extensions()
            .filter(|e| e.auto_dependents.contains(old) || e.members.contains(old))
            .cloned()
            .collect();
        for mut extension in extensions {
            let listed = extension.auto_dependents.iter_mut().chain(&mut extension.members);
            listed.filter(|m| *m == old).for_each(|m| *m = *new);
            self.put_ext(ExtObject::Extension(extension))?;
        }
        Ok(())
    }

    /// Load a stored extension or materialize a built-in one (`pg_extension` keeps the built-in row).
    fn load_or_materialize_extension(&mut self, oid: Oid) -> Result<Extension> {
        if let Some(e) = self.snapshot()?.user_extension(oid) {
            return Ok(e.clone());
        }
        let b = crate::builtin::EXTENSIONS
            .iter()
            .find(|e| e.oid == oid)
            .ok_or_else(|| crate::errors::cache_lookup_failed("extension", oid))?;
        Ok(Extension {
            oid, name: b.name.to_string(), owner: b.owner, namespace: b.namespace,
            relocatable: b.relocatable, version: b.version.to_string(),
            members: Vec::new(), auto_dependents: Vec::new(), requires: Vec::new(),
        })
    }

    /// ALTER ... [NO] DEPENDS ON EXTENSION: dropping the extension then drops the object.
    pub fn alter_depends_on_extension(&mut self, object: &ExtObjRef, no: bool, name: &str) -> Result<()> {
        let env = self.env()?;
        let target = resolve_ext_object(&env, object, false)?
            .ok_or_else(|| PgError::internal("DEPENDS ON EXTENSION target not resolved"))?;
        match object {
            // A trigger belongs to its table's owner.
            ExtObjRef::Trigger { table, .. } => {
                let relation = env.resolve_relation(table.schema.as_deref(), &table.name)?.oid;
                self.require_owner(&ObjectAddress::relation(relation))?;
            }
            _ => match object.written() {
                Some((word, name)) => self.require_owner_of(&target, Written { word, name: &name })?,
                None => self.require_owner(&target)?,
            },
        }
        let Some(oid) = env.extension_oid(name) else {
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist")));
        };
        let mut extension = self.load_or_materialize_extension(oid)?;
        extension.auto_dependents.retain(|m| *m != target);
        if !no {
            extension.auto_dependents.push(target);
        }
        self.put_ext(ExtObject::Extension(extension))
    }

    /// DROP EXTENSION.
    pub fn drop_extensions(&mut self, if_exists: bool, names: &[String], cascade: bool) -> Result<()> {
        let env = self.env()?;
        let mut targets = Vec::new();
        for n in names {
            match env.extension_oid(n) {
                Some(o) => {
                    let addr = ObjectAddress::new(ObjClass::Extension, o);
                    if !addr.is_pinned() {
                        self.require_owner(&addr)?;
                    }
                    targets.push(addr);
                }
                None => {
                    if if_exists {
                        self.notice(PgError::notice(format!("extension \"{n}\" does not exist, skipping")));
                    } else {
                        return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{n}\" does not exist")));
                    }
                }
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    /// ALTER EXTENSION name ADD|DROP object (PG `ExecAlterExtensionContentsStmt`): the caller must own
    /// the extension; membership is the extension's `members` list (the `pg_depend` deptype `e` rows).
    pub fn alter_extension_member(&mut self, name: &str, add: bool, object: &ExtObjRef) -> Result<()> {
        let env = self.env()?;
        let Some(oid) = env.extension_oid(name) else {
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist")));
        };
        let ext_addr = ObjectAddress::new(ObjClass::Extension, oid);
        if let Err(e) = self.require_owner(&ext_addr) {
            return Err(if e.sqlstate == SqlState::INSUFFICIENT_PRIVILEGE { errors::must_be_owner("extension", name) } else { e });
        }
        let addr = match resolve_ext_object(&env, object, false)? {
            Some(a) => a,
            None => return Err(PgError::internal("ALTER EXTENSION member target not resolved")),
        };
        let mut ext = self.load_or_materialize_extension(oid)?;
        match addr.class {
            ObjClass::Cast => {
                let cast = env.cast_info(addr.oid).ok_or_else(|| errors::cache_lookup_failed("cast", addr.oid))?;
                self.require_cast_owner(cast.source, cast.target)?;
            }
            ObjClass::Transform => {
                let transform = env.snapshot().transform(addr.oid).ok_or_else(|| errors::cache_lookup_failed("transform", addr.oid))?;
                self.require_owner(&ObjectAddress::type_(transform.type_oid))?;
            }
            _ => self.require_owner(&addr)?,
        }
        // The array, row and multirange types created with the object follow it (PG
        // `ExecAlterExtensionContentsRecurse`). All are checked before the member list changes.
        for addr in with_subsidiary_types(&env, addr) {
            let desc = crate::describe::describe_existing(&env, &addr)?;
            let member = addr.whole();
            let current = env.snapshot().extension_member_of(&addr);
            if add {
                if let Some(other) = current {
                    let other_name = env.extension_name(other).unwrap_or_default();
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("{desc} is already a member of extension \"{other_name}\""),
                    ));
                }
                if member == ObjectAddress::new(ObjClass::Namespace, ext.namespace) {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("cannot add {desc} to extension \"{name}\" because the schema contains the extension"),
                    ));
                }
                ext.members.push(member);
            } else {
                if current != Some(oid) {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("{desc} is not a member of extension \"{name}\""),
                    ));
                }
                ext.members.retain(|m| *m != member);
            }
        }
        self.put_ext(ExtObject::Extension(ext))
    }
}

/// `object` followed by the types that exist because of it: a relation's row type, a range's
/// multirange, and the array type of each.
fn with_subsidiary_types(env: &CatalogEnv, object: ObjectAddress) -> Vec<ObjectAddress> {
    let mut objects = vec![object];
    let mut next = 0;
    while let Some(&current) = objects.get(next) {
        next += 1;
        let mut types = Vec::new();
        match current.class {
            ObjClass::Relation => types.extend(env.snapshot().relation(current.oid).map(|r| r.rowtype)),
            ObjClass::Type => {
                types.extend(env.type_info(current.oid).map(|t| t.array));
                types.extend(env.range_info(current.oid).map(|r| r.multirange));
            }
            _ => {}
        }
        objects.extend(types.into_iter().filter(|&t| t != 0).map(ObjectAddress::type_));
    }
    objects
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use crate::ddl::spec::{ColumnSpec, CreateRoleSpec, CreateTableSpec, NoRewrite};
    use crate::model::{Persistence, RelKind};
    use crate::search_path::SearchPath;
    use crate::testing;
    use pgarbor_types::TypeId;

    #[test]
    fn extension_cannot_adopt_its_own_schema() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let oid = t.new_oid()?;
            t.put_ext(ExtObject::Extension(crate::model::ext::Extension {
                oid, name: "test_ext".into(), namespace: 2200, owner: 10,
                version: "1".into(), relocatable: true, members: Vec::new(),
                auto_dependents: Vec::new(), requires: Vec::new(),
            }))
        })?;
        let schema = ObjectAddress::new(ObjClass::Namespace, 2200);
        let mut txn = CatalogTxn::begin(&mut kv, &env)?;
        let error = txn.alter_extension_member("test_ext", true, &ExtObjRef::Address(schema)).expect_err("extension's schema");
        assert_eq!(error.sqlstate.code(), "55000");
        assert!(txn.env()?.snapshot().extension_member_of(&schema).is_none());
        Ok(())
    }

    #[test]
    fn extension_membership_follows_row_and_array_types() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let spec = CreateTableSpec {
            namespace: 2200, name: "member_table".into(), owner: 10,
            kind: RelKind::Table, persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("id", TypeId::INT4)], constraints: Vec::new(),
            options: Vec::new(), if_not_exists: false, inherits: Vec::new(), extra: Default::default(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
        let table = env.resolve_relation(None, "member_table")?.oid;
        let (rowtype, array) = env.snapshot().relation(table).map(|r| (r.rowtype, r.array_type)).expect("table");
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let oid = t.new_oid()?;
            t.put_ext(ExtObject::Extension(crate::model::ext::Extension {
                oid, name: "test_ext".into(), namespace: 2200, owner: 10, version: "1".into(), relocatable: true,
                members: Vec::new(), auto_dependents: Vec::new(), requires: Vec::new(),
            }))
        })?;
        let object = ExtObjRef::Address(ObjectAddress::relation(table));
        let members = [ObjectAddress::relation(table), ObjectAddress::type_(rowtype), ObjectAddress::type_(array)];
        let (_, env) = testing::run(&mut kv, &env, |t| t.alter_extension_member("test_ext", true, &object))?;
        assert!(members.iter().all(|m| env.snapshot().extension_member_of(m).is_some()));
        let (_, env) = testing::run(&mut kv, &env, |t| t.alter_extension_member("test_ext", false, &object))?;
        assert!(members.iter().all(|m| env.snapshot().extension_member_of(m).is_none()));

        // A subsidiary type that is already a member refuses the whole change.
        let array_object = ExtObjRef::Address(ObjectAddress::type_(array));
        let (_, env) = testing::run(&mut kv, &env, |t| t.alter_extension_member("test_ext", true, &array_object))?;
        let mut txn = CatalogTxn::begin(&mut kv, &env)?;
        let error = txn.alter_extension_member("test_ext", true, &object).expect_err("array type is a member");
        assert_eq!(error.sqlstate.code(), "55000");
        assert!(txn.env()?.snapshot().extension_member_of(&ObjectAddress::relation(table)).is_none());
        drop(txn);

        // DROP EXTENSION takes the member and its types with it.
        let (_, dropped) = testing::run(&mut kv, &env, |t| {
            t.alter_extension_member("test_ext", false, &array_object)?;
            t.alter_extension_member("test_ext", true, &object)?;
            t.drop_extensions(false, &["test_ext".into()], false)
        })?;
        assert!(dropped.snapshot().relation(table).is_none());
        Ok(())
    }

    #[test]
    fn extension_owner_cannot_adopt_another_roles_table() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let mut owner = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            owner = t.create_role(&CreateRoleSpec::new("ext_owner"))?;
            Ok(())
        })?;
        let spec = CreateTableSpec {
            namespace: 2200, name: "other_table".into(), owner: 10,
            kind: RelKind::Table, persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("id", TypeId::INT4)], constraints: Vec::new(),
            options: Vec::new(), if_not_exists: false, inherits: Vec::new(), extra: Default::default(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&spec).map(|_| ()))?;
        let table = env.resolve_relation(None, "other_table")?.oid;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            let oid = t.new_oid()?;
            t.put_ext(ExtObject::Extension(crate::model::ext::Extension {
                oid, name: "test_ext".into(), namespace: 2200, owner, version: "1".into(), relocatable: true,
                members: Vec::new(), auto_dependents: Vec::new(), requires: Vec::new(),
            }))
        })?;
        let env = env.with_current_user(owner, &SearchPath::default())?;
        let mut txn = CatalogTxn::begin(&mut kv, &env)?;
        let error = txn.alter_extension_member("test_ext", true, &ExtObjRef::Address(ObjectAddress::relation(table))).expect_err("must own member");
        assert_eq!(error.sqlstate.code(), "42501");
        assert!(txn.env()?.snapshot().extension_member_of(&ObjectAddress::relation(table)).is_none());
        Ok(())
    }

    #[test]
    fn extension_set_schema_requires_create_on_the_destination_without_members() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let mut owner = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            owner = t.create_role(&CreateRoleSpec::new("ext_owner"))?;
            let oid = t.new_oid()?;
            // Nothing to move, so no member move can check the destination for us.
            t.put_ext(ExtObject::Extension(crate::model::ext::Extension {
                oid, name: "test_ext".into(), namespace: 11, owner, version: "1".into(), relocatable: true,
                members: Vec::new(), auto_dependents: Vec::new(), requires: Vec::new(),
            }))
        })?;
        let env = env.with_current_user(owner, &SearchPath::default())?;
        let mut txn = CatalogTxn::begin(&mut kv, &env)?;
        for schema in ["public", "pg_catalog"] {
            let error = txn.alter_extension_schema("test_ext", schema, &NoRewrite).expect_err("no CREATE");
            assert_eq!(error.sqlstate.code(), "42501", "{schema}");
        }
        Ok(())
    }

    #[test]
    fn extension_set_schema_moves_ts_and_stats_and_ignores_unqualified_members() -> Result<()> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (mut target_ns, mut parser_oid, mut cfg_oid, mut stat_oid, mut lang_oid, mut ext_oid) = (0, 0, 0, 0, 0, 0);
        let (_, env) = testing::run(&mut kv, &env, |t| {
            target_ns = t.create_schema("ext_dest", 10, false)?.expect("schema oid");
            let tspec = CreateTableSpec {
                namespace: 2200, name: "st_tbl".into(), owner: 10,
                kind: RelKind::Table, persistence: Persistence::Permanent,
                columns: vec![ColumnSpec::new("a", TypeId::INT4), ColumnSpec::new("b", TypeId::INT4)],
                constraints: Vec::new(), options: Vec::new(), if_not_exists: false,
                inherits: Vec::new(), extra: Default::default(),
            };
            let table = t.create_table(&tspec)?.expect("created table").table;
            parser_oid = t.new_oid()?;
            t.put_ext(ExtObject::TsParser(crate::model::ext::TsParser {
                oid: parser_oid, name: "ext_prs".into(), namespace: 2200,
                start: 0, token: 0, end: 0, lextype: 0, headline: 0,
            }))?;
            cfg_oid = t.new_oid()?;
            t.put_ext(ExtObject::TsConfig(crate::model::ext::TsConfig {
                oid: cfg_oid, name: "ext_cfg".into(), namespace: 2200, owner: 10,
                parser: parser_oid, mappings: Default::default(),
            }))?;
            stat_oid = t.new_oid()?;
            t.put_ext(ExtObject::Statistic(crate::model::stats::StatisticExt {
                oid: stat_oid, name: "ext_stat".into(), namespace: 2200, owner: 10,
                relation: table, keys: vec![1, 2], kinds: vec![b'd'],
                exprs: Vec::new(), expr_types: Vec::new(), target: None,
            }))?;
            lang_oid = t.new_oid()?;
            t.put_ext(ExtObject::Language(crate::model::ext::Language {
                oid: lang_oid, name: "ext_lang".into(), owner: 10, is_pl: true,
                trusted: true, call_handler: 0, inline_handler: 0, validator: 0, acl: None,
            }))?;
            ext_oid = t.new_oid()?;
            t.put_ext(ExtObject::Extension(crate::model::ext::Extension {
                oid: ext_oid, name: "move_ext".into(), namespace: 2200, owner: 10,
                version: "1".into(), relocatable: true,
                members: vec![
                    ObjectAddress::new(ObjClass::TsParser, parser_oid),
                    ObjectAddress::new(ObjClass::TsConfig, cfg_oid),
                    ObjectAddress::new(ObjClass::Statistic, stat_oid),
                    ObjectAddress::new(ObjClass::Language, lang_oid),
                ],
                auto_dependents: Vec::new(), requires: Vec::new(),
            }))
        })?;
        let (_, moved) = testing::run(&mut kv, &env, |t| t.alter_extension_schema("move_ext", "ext_dest", &NoRewrite))?;
        let snap = moved.snapshot();
        assert_eq!(snap.user_extension(ext_oid).map(|e| e.namespace), Some(target_ns));
        for oid in [parser_oid, cfg_oid, stat_oid] {
            let ns = match snap.data().ext.get(&oid) {
                Some(ExtObject::TsParser(p)) => p.namespace,
                Some(ExtObject::TsConfig(c)) => c.namespace,
                Some(ExtObject::Statistic(s)) => s.namespace,
                other => return Err(PgError::internal(format!("unexpected ext object: {other:?}"))),
            };
            assert_eq!(ns, target_ns, "member {oid} should move to ext_dest");
        }
        assert!(matches!(snap.data().ext.get(&lang_oid), Some(ExtObject::Language(_))));
        Ok(())
    }
}
