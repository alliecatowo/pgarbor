//! Generic DDL for the extensibility objects of amendment pgarbor-catalog-09 (`ExtObject`):
//! ALTER ... OWNER TO / RENAME TO / SET SCHEMA and the drop of one object (called by `drop.rs`).
//! PG sources: `commands/alter.c` (`AlterObjectOwner_internal`, `AlterObjectRename_internal`,
//! `AlterObjectNamespace_internal`), `commands/collationcmds.c` (`IsThereCollationInNamespace`),
//! `commands/opclasscmds.c` (`IsThereOpClassInNamespace`, `IsThereOpFamilyInNamespace`),
//! `catalog/pg_operator.c` (`OperatorUpd` on drop).
//!
//! Permission order (PG): superusers skip every check; otherwise the current user must have the
//! privileges of the owner (42501 `must be owner of operator class x`), then for OWNER TO must be able
//! to SET ROLE to the new owner and the NEW owner needs CREATE on the object's schema; RENAME needs
//! CREATE on the schema for the current user; SET SCHEMA needs CREATE on the target schema.
//! Name conflicts: collation 42710 `collation "x" for encoding "UTF8" already exists in schema "s"`
//! (or the any-encoding form), operator class/family 42710 `operator class "x" for access method
//! "btree" already exists in schema "s"`, conversion 42710 `conversion "x" already exists in schema
//! "s"`, operator (no friendly check in PG) 23505 on `pg_operator_oprname_l_r_n_index`.
use crate::acl::{self, AclObject, RoleGraph};
use crate::builtin;
use crate::ddl::schema::check_can_set_role;
use crate::errors;
use crate::model::*;
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, SqlState};

impl<'a> CatalogTxn<'a> {
    /// Write (insert or replace) an extensibility object.
    pub fn put_ext(&mut self, obj: ExtObject) -> Result<()> {
        self.put(CatalogObject::Ext(obj))
    }

    /// A persisted extensibility object by key OID.
    pub fn ext_object(&self, oid: Oid) -> Option<ExtObject> {
        self.data().ext.get(&oid).cloned()
    }

    /// Current user is a superuser.
    pub fn current_is_superuser_ext(&mut self) -> Result<bool> {
        let cur = self.current_user();
        self.is_superuser(cur)
    }

    /// CREATE privilege of `role` on schema `ns` (42501 `permission denied for schema s`).
    pub fn require_schema_create_for(&mut self, role: Oid, ns: Oid) -> Result<()> {
        self.ensure_temp_namespace(ns)?;
        if self.is_superuser(role)? {
            return Ok(());
        }
        let env = self.env()?;
        if env.path().temp_namespace == Some(ns) {
            return env.check_temp_create(role, ns);
        }
        let snap = self.snapshot()?;
        let schema = snap.namespace(ns).ok_or_else(|| errors::cache_lookup_failed("schema", ns))?;
        let eff = acl::effective_acl(AclObject::Schema, schema.owner, schema.acl.as_ref())?;
        let graph = RoleGraph::build(&snap, env.database())?;
        if acl::has_privilege(&graph, role, schema.owner, &eff, acl_mode::CREATE)? {
            Ok(())
        } else {
            Err(errors::permission_denied_for("schema", &schema.name))
        }
    }

    /// USAGE on a type for the current user (42501 `permission denied for type t`). Arrays go by their element
    /// type, which the message then names (PG `aclcheck_error_type`).
    pub(crate) fn require_type_usage(&mut self, oid: Oid) -> Result<()> {
        let env = self.env()?;
        env.require_type_usage(oid, &env)
    }

    /// EXECUTE on a function for the current user (42501 `permission denied for function f`).
    pub(crate) fn require_function_execute(&mut self, oid: Oid) -> Result<()> {
        let snap = self.snapshot()?;
        let Some(f) = snap.function(oid) else {
            let Some(p) = pgarbor_types::catalog_data::builtin_proc(oid) else { return Ok(()) };
            let acl = snap.builtin_routine_acl(oid);
            let owner = builtin::BOOTSTRAP_SUPERUSER;
            return self.require_acl(&snap, AclObject::Function, owner, acl.as_ref(), acl_mode::EXECUTE, p.name);
        };
        self.require_acl(&snap, AclObject::Function, f.owner, f.acl.as_ref(), acl_mode::EXECUTE, &f.name)
    }

    fn require_acl(
        &mut self,
        snap: &CatalogSnapshot,
        kind: AclObject,
        owner: Oid,
        acl: Option<&Acl>,
        privilege: u32,
        name: &str,
    ) -> Result<()> {
        let cur = self.current_user();
        if self.is_superuser(cur)? {
            return Ok(());
        }
        let eff = acl::effective_acl(kind, owner, acl)?;
        let graph = RoleGraph::build(snap, self.env()?.database())?;
        if acl::has_privilege(&graph, cur, owner, &eff, privilege)? {
            Ok(())
        } else {
            Err(errors::permission_denied_for(kind.word(), name))
        }
    }

    pub(super) fn schema_name(&mut self, ns: Oid) -> Result<String> {
        let snap = self.snapshot()?;
        Ok(snap.namespace(ns).map(|n| n.name.clone()).unwrap_or_else(|| ns.to_string()))
    }

    /// `(namespace, owner)` of a user extensibility object, or XX000 for builtin/missing ones.
    pub(super) fn ext_ns_owner(&self, addr: &ObjectAddress) -> Result<(Oid, Oid)> {
        match self.data().ext.get(&addr.oid) {
            Some(ExtObject::Operator(o)) => Ok((o.namespace, o.owner)),
            Some(ExtObject::OpClass(c)) => Ok((c.namespace, c.owner)),
            Some(ExtObject::BuiltinNamed(b)) => Ok((b.namespace, b.owner)),
            Some(ExtObject::OpFamily(f)) => Ok((f.namespace, f.owner)),
            Some(ExtObject::Conversion(c)) => Ok((c.namespace, c.owner)),
            Some(ExtObject::Collation(c)) => Ok((c.namespace, c.owner)),
            Some(ExtObject::Extension(e)) => Ok((e.namespace, e.owner)),
            Some(ExtObject::TsConfig(c)) => Ok((c.namespace, c.owner)),
            Some(ExtObject::Statistic(s)) => Ok((s.namespace, s.owner)),
            Some(ExtObject::TsDict(d)) => Ok((d.namespace, d.owner)),
            Some(ExtObject::TsParser(p)) => Ok((p.namespace, crate::builtin::BOOTSTRAP_SUPERUSER)),
            Some(ExtObject::TsTemplate(t)) => Ok((t.namespace, crate::builtin::BOOTSTRAP_SUPERUSER)),
            _ => Err(errors::cache_lookup_failed("object", addr.oid)),
        }
    }

    /// Name-conflict check of PG `IsThere*InNamespace` for `addr` renamed to `name` in `ns`.
    fn check_ext_name_free(&mut self, addr: &ObjectAddress, name: &str, ns: Oid) -> Result<()> {
        let env = self.env()?;
        let ns_name = self.schema_name(ns)?;
        match self.data().ext.get(&addr.oid).cloned() {
            Some(ExtObject::Collation(_)) => {
                let encoding = env.database_encoding();
                let own = |c: i32| c == encoding;
                let in_ns = |enc_ok: &dyn Fn(i32) -> bool| -> bool {
                    (ns == builtin::PG_CATALOG_NAMESPACE
                        && env.snapshot().builtin_collations().any(|c| c.name == name && enc_ok(c.encoding)))
                        || env.snapshot().user_collations().any(|c| c.namespace == ns && c.name == name && enc_ok(c.encoding))
                };
                if in_ns(&own) {
                    return Err(PgError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("collation \"{name}\" for encoding \"{}\" already exists in schema \"{ns_name}\"", crate::ext::encoding_name(encoding)),
                    ));
                }
                if in_ns(&|c| c == -1) {
                    return Err(PgError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("collation \"{name}\" already exists in schema \"{ns_name}\""),
                    ));
                }
            }
            Some(ExtObject::OpClass(c)) => {
                if env.all_opclasses().iter().any(|o| o.namespace == ns && o.method == c.method && o.name == name) {
                    let am = env
                        .access_method_display_name(c.method)
                        .ok_or_else(|| errors::cache_lookup_failed("access method", c.method))?;
                    return Err(PgError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("operator class \"{name}\" for access method \"{am}\" already exists in schema \"{ns_name}\""),
                    ));
                }
            }
            Some(ExtObject::OpFamily(f)) => {
                if env.all_opfamilies().iter().any(|o| o.namespace == ns && o.method == f.method && o.name == name) {
                    let am = env
                        .access_method_display_name(f.method)
                        .ok_or_else(|| errors::cache_lookup_failed("access method", f.method))?;
                    return Err(PgError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!(
                            "operator family \"{name}\" for access method \"{am}\" already exists in schema \"{ns_name}\""
                        ),
                    ));
                }
            }
            Some(ExtObject::Conversion(_)) => {
                if env.all_conversions().iter().any(|c| c.namespace == ns && c.name == name) {
                    return Err(PgError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("conversion \"{name}\" already exists in schema \"{ns_name}\""),
                    ));
                }
            }
            Some(ExtObject::TsConfig(c)) => {
                if env.ts_config_in_namespace(ns, name).is_some_and(|other| other.oid != c.oid) {
                    return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!(
                        "text search configuration \"{name}\" already exists in schema \"{ns_name}\"",
                    )));
                }
            }
            Some(ExtObject::Statistic(_)) => {
                // PG `IsThereStatisticInNamespace`-style check: the object itself counts too.
                if env.snapshot().statistic_in_namespace(ns, name).is_some() {
                    return Err(PgError::new(
                        SqlState::DUPLICATE_OBJECT,
                        format!("statistics object \"{name}\" already exists in schema \"{ns_name}\""),
                    ));
                }
            }
            Some(ExtObject::TsDict(d)) => {
                if env.ts_dict_in_namespace(ns, name).is_some_and(|other| other.oid != d.oid) {
                    return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!(
                        "text search dictionary \"{name}\" already exists in schema \"{ns_name}\"",
                    )));
                }
            }
            Some(ExtObject::TsParser(p)) => {
                if env.ts_parser_in_namespace(ns, name).is_some_and(|other| other.oid != p.oid) {
                    return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!(
                        "text search parser \"{name}\" already exists in schema \"{ns_name}\"",
                    )));
                }
            }
            Some(ExtObject::TsTemplate(t)) => {
                if env.ts_template_in_namespace(ns, name).is_some_and(|other| other.oid != t.oid) {
                    return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!(
                        "text search template \"{name}\" already exists in schema \"{ns_name}\"",
                    )));
                }
            }
            Some(ExtObject::Operator(o))
                if env.operator_in_namespace(ns, name, o.left, o.right).is_some_and(|f| f != o.oid) => {
                    return Err(PgError::new(
                        SqlState::UNIQUE_VIOLATION,
                        "duplicate key value violates unique constraint \"pg_operator_oprname_l_r_n_index\"",
                    )
                    .with_detail(format!(
                        "Key (oprname, oprleft, oprright, oprnamespace)=({name}, {}, {}, {ns}) already exists.",
                        o.left, o.right
                    ))
                    .with_table("pg_catalog", "pg_operator")
                    .with_constraint("pg_operator_oprname_l_r_n_index"));
                }
            _ => {}
        }
        Ok(())
    }

    /// PG's refusal to alter an object that has no owner column.
    fn superuser_only(&mut self, addr: &ObjectAddress, verb: &str) -> Result<PgError> {
        let shown = crate::describe::describe(&self.env()?, addr)?.unwrap_or_default();
        Ok(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("must be superuser to {verb} {shown}")))
    }

    /// Generic ALTER ... OWNER TO for operators, operator classes/families, conversions, collations.
    pub fn alter_ext_owner(&mut self, addr: &ObjectAddress, new_owner: Oid) -> Result<()> {
        let cur = self.current_user();
        if matches!(addr.class, ObjClass::TsParser | ObjClass::TsTemplate) && !self.is_superuser(cur)? {
            return Err(self.superuser_only(addr, "change owner of")?);
        }
        let (ns, old_owner) = self.ext_ns_owner(addr)?;
        if old_owner == new_owner {
            return Ok(());
        }
        if !self.is_superuser(cur)? {
            self.require_owner(addr)?;
            let snap = self.snapshot()?;
            let env = self.env()?;
            let graph = RoleGraph::build(&snap, env.database())?;
            check_can_set_role(&snap, &graph, cur, new_owner)?;
            if !matches!(addr.class, ObjClass::Extension) {
                self.require_schema_create_for(new_owner, ns)?;
            }
        }
        let Some(mut obj) = self.ext_object(addr.oid) else {
            return Err(errors::cache_lookup_failed("object", addr.oid));
        };
        match &mut obj {
            ExtObject::Operator(o) => o.owner = new_owner,
            ExtObject::OpClass(c) => c.owner = new_owner,
            ExtObject::BuiltinNamed(b) => b.owner = new_owner,
            ExtObject::OpFamily(f) => f.owner = new_owner,
            ExtObject::Conversion(c) => c.owner = new_owner,
            ExtObject::Collation(c) => c.owner = new_owner,
            ExtObject::Extension(e) => e.owner = new_owner,
            ExtObject::TsConfig(c) => c.owner = new_owner,
            ExtObject::EventTrigger(t) => t.owner = new_owner,
            ExtObject::Publication(p) => p.owner = new_owner,
            ExtObject::Subscription(s) => s.owner = new_owner,
            ExtObject::Statistic(s) => s.owner = new_owner,
            ExtObject::TsDict(d) => d.owner = new_owner,
            _ => return Err(PgError::internal("ALTER OWNER on an object without owner")),
        }
        self.put_ext(obj)
    }

    /// Generic ALTER ... RENAME TO for operator classes/families, conversions, collations.
    pub fn rename_ext(&mut self, addr: &ObjectAddress, new_name: &str) -> Result<()> {
        let (ns, _) = self.ext_ns_owner(addr)?;
        let cur = self.current_user();
        if !self.is_superuser(cur)? {
            if matches!(addr.class, ObjClass::TsParser | ObjClass::TsTemplate) {
                return Err(self.superuser_only(addr, "rename")?);
            }
            self.require_owner(addr)?;
            self.require_schema_create_for(cur, ns)?;
        }
        self.check_ext_name_free(addr, new_name, ns)?;
        let Some(mut obj) = self.ext_object(addr.oid) else {
            return Err(errors::cache_lookup_failed("object", addr.oid));
        };
        match &mut obj {
            ExtObject::OpClass(c) => c.name = new_name.to_string(),
            ExtObject::BuiltinNamed(b) => b.name = new_name.to_string(),
            ExtObject::OpFamily(f) => f.name = new_name.to_string(),
            ExtObject::Conversion(c) => c.name = new_name.to_string(),
            ExtObject::Collation(c) => c.name = new_name.to_string(),
            ExtObject::Extension(e) => e.name = new_name.to_string(),
            ExtObject::TsConfig(c) => c.name = new_name.to_string(),
            ExtObject::Statistic(s) => s.name = new_name.to_string(),
            ExtObject::TsDict(d) => d.name = new_name.to_string(),
            ExtObject::TsParser(p) => p.name = new_name.to_string(),
            ExtObject::TsTemplate(t) => t.name = new_name.to_string(),
            ExtObject::Operator(o) => o.name = new_name.to_string(),
            _ => return Err(PgError::internal("RENAME on an object without a name")),
        }
        self.put_ext(obj)
    }

    /// Generic ALTER ... SET SCHEMA for operators, operator classes/families, conversions,
    /// collations. CREATE on the new schema comes first (PG `LookupCreationNamespace`); the same schema is a
    /// no-op after it.
    pub fn set_ext_schema(&mut self, addr: &ObjectAddress, new_ns: Oid) -> Result<()> {
        let (old_ns, _) = self.ext_ns_owner(addr)?;
        self.require_schema_create_for(self.current_user(), new_ns)?;
        let cur = self.current_user();
        if matches!(addr.class, ObjClass::TsParser | ObjClass::TsTemplate) && !self.is_superuser(cur)? {
            return Err(self.superuser_only(addr, "set schema of")?);
        }
        if old_ns == new_ns {
            return Ok(());
        }
        self.check_set_namespace(old_ns, new_ns)?;
        self.require_owner(addr)?;
        let name = match self.data().ext.get(&addr.oid) {
            Some(ExtObject::Operator(o)) => o.name.clone(),
            Some(ExtObject::OpClass(c)) => c.name.clone(),
            Some(ExtObject::BuiltinNamed(b)) => b.name.clone(),
            Some(ExtObject::OpFamily(f)) => f.name.clone(),
            Some(ExtObject::Conversion(c)) => c.name.clone(),
            Some(ExtObject::Collation(c)) => c.name.clone(),
            Some(ExtObject::TsConfig(c)) => c.name.clone(),
            Some(ExtObject::Statistic(s)) => s.name.clone(),
            Some(ExtObject::TsDict(d)) => d.name.clone(),
            Some(ExtObject::TsParser(p)) => p.name.clone(),
            Some(ExtObject::TsTemplate(t)) => t.name.clone(),
            _ => return Err(errors::cache_lookup_failed("object", addr.oid)),
        };
        self.check_ext_name_free(addr, &name, new_ns)?;
        let Some(mut obj) = self.ext_object(addr.oid) else {
            return Err(errors::cache_lookup_failed("object", addr.oid));
        };
        match &mut obj {
            ExtObject::Operator(o) => o.namespace = new_ns,
            ExtObject::OpClass(c) => c.namespace = new_ns,
            ExtObject::BuiltinNamed(b) => b.namespace = new_ns,
            ExtObject::OpFamily(f) => f.namespace = new_ns,
            ExtObject::Conversion(c) => c.namespace = new_ns,
            ExtObject::Collation(c) => c.namespace = new_ns,
            ExtObject::TsConfig(c) => c.namespace = new_ns,
            ExtObject::Statistic(s) => s.namespace = new_ns,
            ExtObject::TsDict(d) => d.namespace = new_ns,
            ExtObject::TsParser(p) => p.namespace = new_ns,
            ExtObject::TsTemplate(t) => t.namespace = new_ns,
            _ => return Err(PgError::internal("SET SCHEMA on an object without schema")),
        }
        self.put_ext(obj)
    }

    /// PG `CheckSetNamespace`: temp and TOAST schemas cannot take or give objects.
    pub fn check_set_namespace(&mut self, old_ns: Oid, new_ns: Oid) -> Result<()> {
        let env = self.env()?;
        let temp = env.path().temp_namespace;
        let is_temp = |ns: Oid| -> bool {
            Some(ns) == temp || env.snapshot().namespace(ns).is_some_and(|n| n.name.starts_with("pg_temp"))
        };
        if is_temp(old_ns) || is_temp(new_ns) {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot move objects into or out of temporary schemas"));
        }
        if old_ns == builtin::PG_TOAST_NAMESPACE || new_ns == builtin::PG_TOAST_NAMESPACE {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot move objects into or out of TOAST schema"));
        }
        Ok(())
    }

    /// Delete one extensibility object (a `drop.rs` plan item). Returns whether it was recorded.
    pub(crate) fn drop_ext_object(&mut self, a: ObjectAddress) -> Result<bool> {
        match a.class {
            ObjClass::AmOp | ObjClass::AmProc => {
                let owner = self.snapshot()?.amop_owner(a.oid).map(|(f, _)| f.oid);
                let Some(fam) = owner else { return Ok(false) };
                if let Some(ExtObject::OpFamily(mut f)) = self.ext_object(fam) {
                    f.operators.retain(|o| o.oid != a.oid);
                    f.procs.retain(|p| p.oid != a.oid);
                    self.put_ext(ExtObject::OpFamily(f))?;
                }
                return Ok(true);
            }
            _ => {}
        }
        if a.oid < pgarbor_common::FIRST_NORMAL_OID {
            return self.drop_builtin_object(a);
        }
        if !self.data().ext.contains_key(&a.oid) {
            return Err(errors::cache_lookup_failed("object", a.oid));
        }
        if a.class == ObjClass::Operator {
            // PG `OperatorUpd(..., isDelete=true)`: clear the partner links that point at it.
            let partners: Vec<Operator> = self
                .snapshot()?
                .user_operators()
                .filter(|o| o.oid != a.oid && (o.commutator == a.oid || o.negator == a.oid))
                .cloned()
                .collect();
            for mut p in partners {
                if p.commutator == a.oid {
                    p.commutator = 0;
                }
                if p.negator == a.oid {
                    p.negator = 0;
                }
                self.put_ext(ExtObject::Operator(p))?;
            }
            let builtin_links: Vec<BuiltinOperatorLink> = self
                .snapshot()?
                .builtin_operator_links()
                .filter(|l| l.commutator == a.oid || l.negator == a.oid)
                .cloned()
                .collect();
            for mut link in builtin_links {
                if link.commutator == a.oid {
                    link.commutator = 0;
                }
                if link.negator == a.oid {
                    link.negator = 0;
                }
                if link.commutator == 0 && link.negator == 0 {
                    self.remove(ObjKind::Ext, link.oid)?;
                } else {
                    self.put_ext(ExtObject::BuiltinOperatorLink(link))?;
                }
            }
        }
        if a.class == ObjClass::Statistic {
            self.forget_statistic_data(a.oid)?;
        }
        self.remove(ObjKind::Ext, a.oid)?;
        self.clear_descriptions(a.class.classid(), a.oid)?;
        self.forget_extension_member(a)?;
        Ok(true)
    }

    /// Record that this database dropped a compiled-in object. Only the preinstalled `plpgsql` extension
    /// and its members can be dropped; the rest are pinned (`plan_drop`).
    pub(crate) fn drop_builtin_object(&mut self, a: ObjectAddress) -> Result<bool> {
        if a.is_pinned() {
            return Err(PgError::internal(format!("drop of pinned object {:?} {}", a.class, a.oid)));
        }
        self.put_ext(ExtObject::DroppedBuiltin(a.oid))?;
        self.clear_descriptions(a.class.classid(), a.oid)?;
        self.forget_extension_member(a)?;
        Ok(true)
    }

    /// Drop the membership rows of extensions that listed `a`.
    pub(crate) fn forget_extension_member(&mut self, a: ObjectAddress) -> Result<()> {
        let exts: Vec<Extension> =
            self.snapshot()?.user_extensions().filter(|e| e.members.contains(&a) || e.auto_dependents.contains(&a)).cloned().collect();
        for mut e in exts {
            e.members.retain(|m| *m != a);
            e.auto_dependents.retain(|m| *m != a);
            self.put_ext(ExtObject::Extension(e))?;
        }
        Ok(())
    }
}
