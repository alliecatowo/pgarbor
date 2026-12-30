//! Extension planning, installation, adoption, and update execution on [`CatalogTxn`].
use super::super::ext_misc;
use super::super::ext_operator;
use super::super::ext_spec::{AggArgSpec, AggArgsSpec, DefVal, FuncRef, OpClassItemSpec, OpFamilyDropSpec, OperRef};
use super::super::function::{self, FunctionChanges};
use super::super::spec::{ColumnSpec, CreateCompositeSpec};
use super::super::typedef::non_canonical_array_name;
use super::contrib_plan::{
    def, family_items, operator_definition, Changes, Contents, Control, ExtensionPlan, FunctionSpec, Installing,
    OpClassSpec, TypeSpec,
};
use super::control;
use crate::builtin;
use crate::model::*;
use crate::naming;
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};
use pgarbor_types::TypeId;

const LEASE: &str = "CAT-EXT-05";

impl<'a> CatalogTxn<'a> {
    /// The checks of CREATE EXTENSION that come before its script (PG `CreateExtension` and
    /// `CreateExtensionInternal`). `None` when `IF NOT EXISTS` finds the extension.
    pub fn plan_extension(
        &mut self,
        if_not_exists: bool,
        name: &str,
        schema: Option<&str>,
        version: Option<&str>,
        cascade: bool,
    ) -> Result<Option<ExtensionPlan>> {
        let env = self.env()?;
        if env.extension_oid(name).is_some() {
            if if_not_exists {
                let msg = format!("extension \"{name}\" already exists, skipping");
                self.notice(PgError::new(SqlState::DUPLICATE_OBJECT, msg).with_severity(Severity::Notice));
                return Ok(None);
            }
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("extension \"{name}\" already exists")));
        }
        let Some(control) = control(name) else {
            if ext_misc::CONTRIB_EXTENSIONS.contains(&name) {
                return Err(PgError::unimplemented(LEASE, format!("CREATE EXTENSION {name}")));
            }
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("extension \"{name}\" is not available"))
                .with_hint("The extension must first be installed on the system where PostgreSQL is running."));
        };
        let version_index = match version {
            None => control.versions.len() - 1,
            Some(v) => match control.versions.iter().position(|have| *have == v) {
                Some(i) => i,
                None => {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("extension \"{name}\" has no installation script nor update path for version \"{v}\""),
                    ));
                }
            },
        };
        let namespace = match (schema, control.schema) {
            (Some(s), fixed) => {
                let written = env.namespace_oid(s)?;
                match fixed {
                    // CASCADE hands the same SCHEMA to every extension, so there it gives way.
                    Some(fixed) if fixed != s && !cascade => {
                        return Err(PgError::new(
                            SqlState::FEATURE_NOT_SUPPORTED,
                            format!("extension \"{name}\" must be installed in schema \"{fixed}\""),
                        ));
                    }
                    Some(fixed) => env.namespace_oid(fixed)?,
                    None => written,
                }
            }
            (None, Some(fixed)) => env.namespace_oid(fixed)?,
            (None, None) => env.creation_namespace()?,
        };
        // Objects in a temporary schema could be replaced by anyone who later gets that schema (18.7
        // `extension_search_path_element_check`, CVE-2026-6467).
        // The session's temporary schema has a name before it has a row: it is made for the first temporary object.
        let schema = match env.snapshot().namespace(namespace) {
            Some(n) => Some(n.name.clone()),
            None => env.path().temp_namespace.filter(|t| *t == namespace).map(crate::search_path::temp_namespace_name),
        };
        if let Some(n) = schema
            && (n == "$user" || n == "pg_temp" || n.starts_with("pg_temp_") || n.starts_with("pg_toast_temp_")) {
                let message = format!("unacceptable extension schema name \"{n}\"");
                return Err(PgError::new(SqlState(*b"42939"), message));
            }
        let mut missing = Vec::new();
        for dep in control.requires {
            if env.extension_oid(dep).is_some() {
                continue;
            }
            if !cascade {
                return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("required extension \"{dep}\" is not installed"))
                    .with_hint("Use CREATE EXTENSION ... CASCADE to install required extensions too."));
            }
            missing.push(*dep);
        }
        Ok(Some(ExtensionPlan { control, version: version_index, from: None, namespace, owner: self.current_user(), missing }))
    }

    /// Create the extension and the objects of its script; returns the statements left to run.
    pub fn install_extension(&mut self, plan: &ExtensionPlan) -> Result<&'static [&'static str]> {
        let control = plan.control;
        if control.name == "plpgsql" {
            self.restore_plpgsql(plan)?;
            return Ok(control.sql);
        }
        let env = self.env()?;
        let mut requires = Vec::new();
        for dep in control.requires {
            let oid = env.extension_oid(dep).ok_or_else(|| {
                PgError::new(SqlState::UNDEFINED_OBJECT, format!("required extension \"{dep}\" is not installed"))
            })?;
            requires.push(oid);
        }
        let members = self.install_objects(control, plan.version, plan.namespace)?;
        let oid = self.new_oid()?;
        self.put_ext(ExtObject::Extension(Extension {
            oid,
            name: control.name.to_string(),
            owner: plan.owner,
            namespace: plan.namespace,
            relocatable: control.relocatable,
            version: control.versions[plan.version].to_string(),
            members,
            auto_dependents: Vec::new(),
            requires,
        }))?;
        self.comment_extension(oid, control.comment)?;
        Ok(control.sql)
    }

    /// PG `CreateExtensionInternal` comments the extension with the `comment` of its control file.
    fn comment_extension(&mut self, oid: Oid, comment: &str) -> Result<()> {
        let key = DescriptionKey { objoid: oid, classoid: ObjClass::Extension.classid(), objsubid: 0 };
        self.set_description(key, Some(comment))
    }

    /// Make the functions and types that exist now but not in `before` members of the planned
    /// extension: its SQL statements created them.
    pub fn adopt_script_objects(&mut self, plan: &ExtensionPlan, before: &CatalogSnapshot) -> Result<()> {
        let snap = self.snapshot()?;
        let namespaces = snap
            .data()
            .namespaces
            .keys()
            .filter(|o| !before.data().namespaces.contains_key(*o))
            .map(|o| ObjectAddress::new(ObjClass::Namespace, *o));
        let relations = snap
            .data()
            .relations
            .keys()
            .filter(|o| !before.data().relations.contains_key(*o))
            .map(|o| ObjectAddress::relation(*o));
        // Standalone sequences, or sequences owned by pre-existing tables, must be adopted so
        // DROP EXTENSION does not orphan them. Sequences owned by newly created tables follow
        // their table's dependency drop.
        let sequences = snap
            .data()
            .sequences
            .iter()
            .filter(|(o, s)| {
                !before.data().sequences.contains_key(*o)
                    && s.owned_by.is_none_or(|(tbl, _)| before.data().relations.contains_key(&tbl))
            })
            .map(|(o, _)| ObjectAddress::relation(*o));
        // Indexes on newly created tables drop with their table; adopt indexes added to
        // pre-existing tables so DROP EXTENSION cleans them up.
        let indexes = snap
            .data()
            .indexes
            .iter()
            .filter(|(o, idx)| {
                !before.data().indexes.contains_key(*o)
                    && before.data().relations.contains_key(&idx.table)
            })
            .map(|(o, _)| ObjectAddress::relation(*o));
        let functions = snap.data().functions.keys().filter(|o| before.function(**o).is_none()).map(|o| ObjectAddress::proc(*o));
        // A type's array type is created with it, so it is a member too (PG `recordDependencyOnCurrentExtension`).
        let types = snap.data().types.iter().filter(|(o, _)| before.type_obj(**o).is_none()).flat_map(|(o, t)| {
            let array = (t.array_type != 0).then_some(t.array_type);
            std::iter::once(*o).chain(array).map(ObjectAddress::type_)
        });
        let dictionaries = snap.data().ext.iter().filter_map(|(o, object)| {
            let class = match object {
                ExtObject::TsDict(_) => ObjClass::TsDictionary,
                ExtObject::TsTemplate(_) => ObjClass::TsTemplate,
                _ => return None,
            };
            (!before.data().ext.contains_key(o)).then(|| ObjectAddress::new(class, *o))
        });
        let wrappers = snap
            .foreign_wrappers()
            .filter(|w| before.foreign_wrapper(w.oid).is_none())
            .map(|w| ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid));
        let access_methods = snap
            .user_access_methods()
            .into_iter()
            .filter(|a| before.user_access_methods().iter().all(|b| b.oid != a.oid))
            .map(|a| ObjectAddress::new(ObjClass::AccessMethod, a.oid));
        let opclasses = snap
            .user_opclasses()
            .filter(|c| before.user_opclass(c.oid).is_none())
            .map(|c| ObjectAddress::new(ObjClass::OpClass, c.oid));
        let opfamilies = snap
            .user_opfamilies()
            .filter(|f| before.user_opfamily(f.oid).is_none())
            .map(|f| ObjectAddress::new(ObjClass::OpFamily, f.oid));
        let created: Vec<ObjectAddress> = namespaces
            .chain(relations)
            .chain(sequences)
            .chain(indexes)
            .chain(functions)
            .chain(types)
            .chain(dictionaries)
            .chain(wrappers)
            .chain(access_methods)
            .chain(opclasses)
            .chain(opfamilies)
            .collect();
        let mut extension = snap
            .user_extensions()
            .find(|e| e.name == plan.control.name)
            .cloned()
            .ok_or_else(|| PgError::internal("the extension being installed is gone"))?;
        for object in created {
            if !extension.members.contains(&object) {
                extension.members.push(object);
            }
        }
        self.put_ext(ExtObject::Extension(extension))
    }

    /// CREATE EXTENSION plpgsql after it was dropped: its language and handlers are compiled in, so
    /// they come back with the OIDs initdb gave them.
    fn restore_plpgsql(&mut self, plan: &ExtensionPlan) -> Result<()> {
        for oid in builtin::PLPGSQL_HANDLERS {
            self.remove(ObjKind::Ext, oid)?;
        }
        self.remove(ObjKind::Ext, builtin::LANG_PLPGSQL)?;
        let owner = self.current_user();
        if owner != builtin::BOOTSTRAP_SUPERUSER {
            let language = self.snapshot()?.language(builtin::LANG_PLPGSQL);
            let language = language.ok_or_else(|| crate::errors::cache_lookup_failed("language", builtin::LANG_PLPGSQL))?;
            self.put_ext(ExtObject::Language(Language { owner, ..language }))?;
        }
        self.put_ext(ExtObject::Extension(Extension {
            oid: builtin::EXTENSION_PLPGSQL,
            name: plan.control.name.to_string(),
            owner: plan.owner,
            namespace: plan.namespace,
            relocatable: plan.control.relocatable,
            version: plan.control.versions[plan.version].to_string(),
            members: Vec::new(),
            auto_dependents: Vec::new(),
            requires: Vec::new(),
        }))?;
        self.comment_extension(builtin::EXTENSION_PLPGSQL, plan.control.comment)
    }

    /// Run the object lists of `control`'s version in schema `namespace` and return the members.
    fn install_objects(&mut self, control: &Control, version: usize, namespace: Oid) -> Result<Vec<ObjectAddress>> {
        let mut x = self.installing(control, namespace)?;
        let all = control.contents(version);
        for (name, columns) in control.composites {
            self.install_composite(&mut x, name, columns)?;
        }
        self.install_contents(&mut x, &all, &all)?;
        Ok(x.members)
    }

    fn install_composite(&mut self, x: &mut Installing, name: &'static str, columns: &[(&str, &str)]) -> Result<()> {
        let mut attributes = Vec::with_capacity(columns.len());
        for (column, ty) in columns {
            attributes.push(ColumnSpec::new(*column, TypeId::of(self.script_type(x, ty)?)));
        }
        let owner = self.current_user();
        let spec = CreateCompositeSpec { namespace: x.namespace, name: name.to_string(), owner, attributes };
        // It answers with the OID of the relation, not of the type.
        self.create_composite(&spec)?;
        x.own.push((name, 0));
        let env = self.env()?;
        let oid = ext_operator::resolve_tn(&env, &x.type_name(name))?;
        let array = pgarbor_types::registry::array_type_of(&env, oid);
        if let Some(own) = x.own.last_mut() {
            own.1 = oid;
        }
        x.members.extend(std::iter::once(oid).chain(array).map(ObjectAddress::type_));
        Ok(())
    }

    fn installing(&mut self, control: &Control, namespace: Oid) -> Result<Installing> {
        let env = self.env()?;
        let schema = env.snapshot().namespace(namespace).ok_or_else(|| crate::errors::cache_lookup_failed("namespace", namespace))?.name.clone();
        let mut x = Installing { schema, namespace, own: Vec::new(), required: Vec::new(), members: Vec::new() };
        // The types of required extensions are named like the script's own.
        for dep in &control.requires.iter().filter_map(|d| env.extension_oid(d)).collect::<Vec<Oid>>() {
            let Some(extension) = env.snapshot().user_extension(*dep) else { continue };
            for member in extension.members.iter().filter(|m| m.class == ObjClass::Type) {
                if let Some(t) = env.snapshot().type_obj(member.oid) {
                    let schema = env.snapshot().namespace(t.namespace).map(|n| n.name.clone()).unwrap_or_default();
                    x.required.push((t.name.clone(), schema));
                }
            }
        }
        Ok(x)
    }

    /// ALTER EXTENSION name UPDATE [TO version] (PG `ExecAlterExtensionStmt`), up to the script. `None`
    /// when that version is installed.
    pub fn plan_extension_update(&mut self, name: &str, version: Option<&str>) -> Result<Option<ExtensionPlan>> {
        let env = self.env()?;
        let Some(oid) = env.extension_oid(name) else {
            return Err(PgError::new(SqlState::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist")));
        };
        if self.require_owner(&ObjectAddress::new(ObjClass::Extension, oid)).is_err() {
            return Err(crate::errors::must_be_owner("extension", name));
        }
        let snap = env.snapshot();
        let stored = snap.user_extension(oid).map(|e| (e.version.clone(), e.namespace));
        let (current, namespace) = stored
            .or_else(|| snap.builtin_extensions().find(|e| e.oid == oid).map(|e| (e.version.to_string(), e.namespace)))
            .ok_or_else(|| crate::errors::cache_lookup_failed("extension", oid))?;
        let control = control(name).ok_or_else(|| PgError::internal(format!("extension \"{name}\" has no control data")))?;
        let target = version.unwrap_or(control.default_version());
        if target == current {
            self.notice(PgError::notice(format!("version \"{current}\" of extension \"{name}\" is already installed")));
            return Ok(None);
        }
        let index = |v: &str| control.versions.iter().position(|have| *have == v);
        // The update scripts only go forward.
        match (index(&current), index(target)) {
            (Some(from), Some(to)) if from < to => {
                let owner = self.current_user();
                Ok(Some(ExtensionPlan { control, version: to, from: Some(from), namespace, owner, missing: Vec::new() }))
            }
            _ => Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("extension \"{name}\" has no update path from version \"{current}\" to version \"{target}\""),
            )),
        }
    }

    /// What the update scripts between the versions of `plan` do.
    pub fn update_extension(&mut self, plan: &ExtensionPlan) -> Result<()> {
        let control = plan.control;
        let from = plan.from.ok_or_else(|| PgError::internal("extension update without a version to start from"))?;
        let (old, all) = (control.contents(from), control.contents(plan.version));
        let Some(Changes { add, families, dropped, dropped_fns }) = old.changes(&all) else {
            let (from, to) = (control.versions[from], control.versions[plan.version]);
            let what = format!("updating extension \"{}\" from version \"{from}\" to version \"{to}\"", control.name);
            return Err(PgError::unimplemented(LEASE, what));
        };
        let snap = self.snapshot()?;
        let mut extension = snap
            .user_extensions()
            .find(|e| e.name == control.name)
            .cloned()
            .ok_or_else(|| PgError::internal("the extension being updated is gone"))?;
        let mut x = self.installing(control, plan.namespace)?;
        for t in &old.types {
            let member = extension.members.iter().filter(|m| m.class == ObjClass::Type).find(|m| snap.type_obj(m.oid).is_some_and(|o| o.name == t.name));
            let missing = || PgError::new(SqlState::UNDEFINED_OBJECT, format!("type \"{}\" does not exist", t.name));
            x.own.push((t.name, member.ok_or_else(missing)?.oid));
        }
        if all.parallel && !old.parallel {
            // The script names each function, so one that was renamed or moved away fails the update.
            for spec in old.functions.iter().filter(|f| !dropped_fns.contains(f)) {
                let oid = self.script_function(&x, spec, &snap)?;
                self.alter_function_attrs(oid, &FunctionChanges { parallel: Some(spec.parallel), ..FunctionChanges::default() })?;
            }
        }
        if !dropped_fns.is_empty() {
            let gone: Vec<Oid> = dropped_fns.iter().map(|s| self.script_function(&x, s, &snap)).collect::<Result<_>>()?;
            extension.members.retain(|m| m.class != ObjClass::Proc || !gone.contains(&m.oid));
            self.put_ext(ExtObject::Extension(extension.clone()))?;
            let addrs: Vec<_> = gone.into_iter().map(ObjectAddress::proc).collect();
            self.drop_objects(&addrs, DropBehavior::Restrict)?;
        }
        self.install_contents(&mut x, &add, &all)?;
        for family in &families {
            if !family.removed.is_empty() {
                let items: Vec<_> = family
                    .removed
                    .iter()
                    .map(|(number, _, left, right, _)| OpFamilyDropSpec { is_operator: true, number: *number, types: vec![x.type_name(left), x.type_name(right)] })
                    .collect();
                self.alter_opfamily_drop(&x.qname(family.name), family.method, &items)?;
            }
            let items = family_items(&x, &family.operators, &family.functions, &all);
            self.alter_opfamily_add(&x.qname(family.name), family.method, &items)?;
        }
        extension.members.append(&mut x.members);
        extension.version = control.versions[plan.version].to_string();
        extension.relocatable = control.relocatable;
        let mut targets = Vec::new();
        for o in dropped {
            let typed = |n: &str| (!n.is_empty()).then(|| x.type_name(n));
            targets.push(OperRef { name: x.qname(o.name), left: typed(o.left), right: typed(o.right) });
        }
        if targets.is_empty() {
            return self.put_ext(ExtObject::Extension(extension));
        }
        // They stop being members first: a member cannot be dropped by itself.
        let env = self.env()?;
        let mut gone = Vec::new();
        for target in &targets {
            gone.extend(ext_operator::lookup_oper_with_args(&env, target, false)?);
        }
        extension.members.retain(|m| m.class != ObjClass::Operator || !gone.contains(&m.oid));
        self.put_ext(ExtObject::Extension(extension))?;
        self.drop_operators(false, &targets, false)
    }

    /// The function of the extension's schema that an update script names as `spec` declares it: by name
    /// and input types.
    fn script_function(&mut self, x: &Installing, spec: &FunctionSpec, snap: &CatalogSnapshot) -> Result<Oid> {
        let input = |mode: &ArgMode| !matches!(mode, ArgMode::Out | ArgMode::Table);
        let declared = spec.args.iter().filter(|(_, _, mode)| !matches!(mode, b'o' | b't'));
        let declared = declared.map(|(ty, _, _)| self.script_type(x, ty)).collect::<Result<Vec<_>>>()?;
        let found = snap.data().functions.values().find(|f| {
            f.namespace == x.namespace
                && f.name == spec.name
                && f.args.iter().filter(|a| input(&a.mode)).map(|a| a.type_oid).eq(declared.iter().copied())
        });
        match found {
            Some(f) => Ok(f.oid),
            None => {
                let signature = function::funcname_signature(&self.env()?, spec.name, &declared)?;
                Err(crate::errors::function_does_not_exist(&signature))
            }
        }
    }

    /// Make the objects `add`, which belong to `all`.
    fn install_contents(&mut self, x: &mut Installing, add: &Contents, all: &Contents) -> Result<()> {
        let Contents { types, functions, operators, .. } = add;
        let namespace = x.namespace;
        for t in types {
            self.check_type_name_free(namespace, t.name)?;
            let oid = self.put_shell_type(namespace, t.name)?;
            x.own.push((t.name, oid));
            x.members.push(ObjectAddress::type_(oid));
        }
        // I/O functions come first, while their types are still shells.
        let io = |name: &str| types.iter().any(|t| t.io.contains(&name));
        for spec in functions.iter().filter(|s| io(s.name)) {
            self.install_function(x, spec, all.parallel)?;
        }
        for t in types {
            self.install_type(x, t)?;
        }
        for spec in functions.iter().filter(|s| !io(s.name)) {
            self.install_function(x, spec, all.parallel)?;
        }
        for o in operators {
            let oid = self.create_operator(&x.qname(o.name), &operator_definition(x, o, all))?;
            x.members.push(ObjectAddress::new(ObjClass::Operator, oid));
        }
        for a in &add.aggregates {
            let ty = x.type_name(a.ty);
            let arg = AggArgSpec { name: String::new(), ty: ty.clone(), mode: b'i', explicit_mode: false };
            let args = AggArgsSpec { args: vec![arg], order_by_at: -1, star: false };
            let function = DefVal::Type { tn: ty.clone(), setof: false, qname: Some(x.qname(a.transfn)) };
            let defs = [
                def("sfunc", function.clone()),
                def("stype", DefVal::Type { tn: ty, setof: false, qname: None }),
                def("combinefunc", function),
                def("sortop", DefVal::Oper(x.qname(a.sortop))),
                def("parallel", DefVal::Str("safe".to_string())),
            ];
            let oid = self.create_aggregate(false, &x.qname(a.name), Some(&args), &defs)?;
            x.members.push(ObjectAddress::proc(oid));
        }
        for c in &add.casts {
            let (source, target) = (x.type_name(c.source), x.type_name(c.target));
            let function = (!c.function.is_empty()).then(|| FuncRef { name: x.qname(c.function), args: Some(vec![source.clone()]) });
            let oid = self.create_cast(&source, &target, function.as_ref(), false, c.context)?;
            x.members.push(ObjectAddress::new(ObjClass::Cast, oid));
        }
        for c in &add.opclasses {
            self.install_opclass(x, c, all)?;
        }
        Ok(())
    }

    fn install_opclass(&mut self, x: &mut Installing, spec: &OpClassSpec, all: &Contents) -> Result<()> {
        let mut items = family_items(x, &spec.operators.iter().collect::<Vec<_>>(), &spec.functions.iter().collect::<Vec<_>>(), all);
        if !spec.storage.is_empty() {
            items.push(OpClassItemSpec::Storage(x.type_name(spec.storage)));
        }
        let name = x.qname(spec.name);
        let oid = self.create_opclass(&name, spec.default, &x.type_name(spec.ty), spec.method, None, &items)?;
        let family = self.snapshot()?.user_opclass(oid).map(|c| c.family);
        let family = family.ok_or_else(|| crate::errors::cache_lookup_failed("operator class", oid))?;
        x.members.push(ObjectAddress::new(ObjClass::OpFamily, family));
        x.members.push(ObjectAddress::new(ObjClass::OpClass, oid));
        Ok(())
    }

    fn script_type(&mut self, x: &Installing, name: &str) -> Result<Oid> {
        if let Some((_, oid)) = x.own.iter().find(|(n, _)| *n == name) {
            return Ok(*oid);
        }
        let env = self.env()?;
        ext_operator::resolve_tn(&env, &x.type_name(name))
    }

    fn install_function(&mut self, x: &mut Installing, spec: &'static FunctionSpec, parallel: bool) -> Result<()> {
        let mut args = Vec::new();
        for (ty, name, mode) in spec.args {
            let mode = match mode {
                b'o' => ArgMode::Out,
                b'b' => ArgMode::InOut,
                b'v' => ArgMode::Variadic,
                b't' => ArgMode::Table,
                _ => ArgMode::In,
            };
            args.push(FuncArg { name: name.to_string(), type_oid: self.script_type(x, ty)?, mode, default: None });
        }
        if !spec.defaults.is_empty() {
            let in_indices: Vec<usize> = args
                .iter()
                .enumerate()
                .filter(|(_, a)| matches!(a.mode, ArgMode::In | ArgMode::InOut | ArgMode::Variadic))
                .map(|(i, _)| i)
                .collect();
            let start = in_indices.len().saturating_sub(spec.defaults.len());
            for (idx, sql) in in_indices[start..].iter().zip(spec.defaults.iter()) {
                args[*idx].default = Some(StoredExpr { sql: (*sql).to_string(), ..StoredExpr::default() });
            }
        }
        let function = Function {
            probin: None,
            oid: 0,
            name: spec.name.to_string(),
            namespace: x.namespace,
            owner: self.current_user(),
            kind: FuncKind::Function,
            language: if spec.internal { builtin::LANG_INTERNAL } else { builtin::LANG_C },
            args,
            ret: self.script_type(x, spec.ret)?,
            retset: spec.retset,
            volatility: match spec.volatility {
                b'i' => FuncVolatility::Immutable,
                b's' => FuncVolatility::Stable,
                _ => FuncVolatility::Volatile,
            },
            strict: spec.strict,
            security_definer: false,
            leakproof: false,
            parallel: if parallel { spec.parallel } else { b'u' },
            cost: 1.0,
            rows: if spec.retset { 1000.0 } else { 0.0 },
            body: spec.symbol.to_string(),
            sql_body: None,
            extensions: Vec::new(),
            config: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
            support: 0,
        };
        let oid = self.store_function(&function, false)?;
        x.members.push(ObjectAddress::proc(oid));
        Ok(())
    }

    /// Turn the shell type into the extension's base type.
    fn install_type(&mut self, x: &Installing, spec: &TypeSpec) -> Result<()> {
        let env = self.env()?;
        let Some((_, oid)) = x.own.iter().find(|(n, _)| *n == spec.name) else {
            return Err(PgError::internal("extension type has no shell"));
        };
        let shell = env.snapshot().type_obj(*oid).ok_or_else(|| crate::errors::cache_lookup_failed("type", *oid))?.clone();
        let mut ids = [0; 4];
        let mut symbols: [String; 4] = Default::default();
        for (i, name) in spec.io.iter().enumerate() {
            if name.is_empty() {
                continue;
            }
            let found = x.members.iter().find_map(|m| {
                let f = env.snapshot().function(m.oid)?;
                if f.name != *name {
                    return None;
                }
                // Match I/O functions by signature so overloaded names (e.g. isn's ean13_out/isn_out)
                // resolve to the right type's overload.
                let matches_sig = match i {
                    0 | 2 => f.ret == *oid,
                    _ => f.args.first().is_some_and(|a| a.type_oid == *oid),
                };
                matches_sig.then(|| (f.oid, f.body.clone()))
            });
            (ids[i], symbols[i]) =
                found.ok_or_else(|| PgError::unimplemented(LEASE, format!("extension type function {name}")))?;
        }
        let [input, output, receive, send] = ids;
        let [input_symbol, output_symbol, receive_symbol, send_symbol] = symbols;
        let base = BaseTypeDef {
            typmod_in: 0,
            typmod_out: 0,
            analyze: 0,
            subscript: 0,
            input,
            output,
            receive,
            send,
            input_symbol,
            output_symbol,
            receive_symbol,
            send_symbol,
            len: spec.len,
            byval: false,
            category: spec.category,
            preferred: false,
            delim: b',',
            elem: 0,
            align: spec.align,
            storage: spec.storage,
            collation: if spec.collatable { pgarbor_types::oids::DEFAULT_COLLATION } else { 0 },
            default: None,
        };
        let array_type = self.new_oid()?;
        let snap = self.snapshot()?;
        let array_name = naming::choose_array_type_name(&snap, x.namespace, spec.name, &[])?;
        self.put(CatalogObject::Type(TypeObj {
            array_type,
            array_type_name: non_canonical_array_name(spec.name, array_name),
            def: TypeDef::Base(Box::new(base)),
            ..shell
        }))
    }
}
