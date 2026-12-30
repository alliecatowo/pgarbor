//! Transactional DDL for foreign-data wrappers, servers, user mappings, and foreign table
//! options extracted from `foreign`.
use super::*;

impl<'a> CatalogTxn<'a> {
    /// Run one statement, up to the call of a user-defined validator if it needs one. Then the change is
    /// returned and still has to be [stored](Self::store_foreign).
    pub fn run_foreign(&mut self, stmt: &ForeignDdl) -> Result<Option<ForeignChange>> {
        match self.prepare_foreign(stmt)? {
            Some(change) if change.check.is_none() => self.store_foreign(change).map(|()| None),
            pending => Ok(pending),
        }
    }

    /// Store the row of a CREATE or ALTER.
    pub fn store_foreign(&mut self, mut change: ForeignChange) -> Result<()> {
        if !change.created {
            return self.put_ext(change.object);
        }
        change.check_still_free(&self.snapshot()?)?;
        let oid = self.new_oid()?;
        let class = match &mut change.object {
            ExtObject::ForeignDataWrapper(w) => {
                w.oid = oid;
                ObjClass::ForeignDataWrapper
            }
            ExtObject::ForeignServer(s) => {
                s.oid = oid;
                ObjClass::ForeignServer
            }
            ExtObject::UserMapping(m) => {
                m.oid = oid;
                ObjClass::UserMapping
            }
            _ => return Err(PgError::internal("unexpected foreign object")),
        };
        self.put_ext(change.object)?;
        self.record_created(ObjectAddress::new(class, oid));
        Ok(())
    }

    /// Check a CREATE or ALTER and build its row; None if IF NOT EXISTS found the object. The other
    /// statements call no validator and are run.
    fn prepare_foreign(&mut self, stmt: &ForeignDdl) -> Result<Option<ForeignChange>> {
        Ok(Some(match stmt {
            ForeignDdl::CreateWrapper { name, handler, validator, options } => {
                self.prepare_create_wrapper(name, handler.as_ref(), validator.as_ref(), options)?
            }
            ForeignDdl::AlterWrapper { name, handler, validator, options } => {
                self.prepare_alter_wrapper(name, handler.as_ref(), validator.as_ref(), options)?
            }
            ForeignDdl::CreateServer { if_not_exists, name, server_type, version, wrapper, options } => {
                let snap = self.snapshot()?;
                if snap.foreign_server_by_name(name).is_some() {
                    let error = duplicate(format!("server \"{name}\" already exists"));
                    return self.skip_existing(*if_not_exists, error);
                }
                let w = snap.foreign_wrapper_by_name(wrapper).ok_or_else(|| wrapper_does_not_exist(wrapper))?.clone();
                self.require_wrapper_usage(self.current_user(), &w)?;
                let options = apply_option_changes(&[], options)?;
                let check = check_options(&self.env()?, w.validator, &options, class_oid::PG_FOREIGN_SERVER)?;
                let row = ForeignServer {
                    oid: 0,
                    name: name.clone(),
                    owner: self.current_user(),
                    wrapper: w.oid,
                    server_type: server_type.clone(),
                    version: version.clone(),
                    acl: None,
                    options,
                };
                stored(ExtObject::ForeignServer(row), true, check)
            }
            ForeignDdl::AlterServer { name, version, options } => {
                let snap = self.snapshot()?;
                let mut s = snap.foreign_server_by_name(name).ok_or_else(|| server_does_not_exist(name))?.clone();
                self.require_owner(&ObjectAddress::new(ObjClass::ForeignServer, s.oid))?;
                if let Some(version) = version {
                    s.version = version.clone();
                }
                let mut check = None;
                if !options.is_empty() {
                    s.options = apply_option_changes(&s.options, options)?;
                    check = self.server_check(&s, &s.options, class_oid::PG_FOREIGN_SERVER)?;
                }
                stored(ExtObject::ForeignServer(s), false, check)
            }
            ForeignDdl::CreateMapping { if_not_exists, user, server, options } => {
                let snap = self.snapshot()?;
                let user = mapping_role(user)?;
                let s = snap.foreign_server_by_name(server).ok_or_else(|| server_does_not_exist(server))?.clone();
                self.require_mapping_rights(user, &s)?;
                if snap.user_mapping(user, s.oid).is_some() {
                    let shown = snap.mapping_user_name(user);
                    let error = duplicate(format!("user mapping for \"{shown}\" already exists for server \"{server}\""));
                    return self.skip_existing(*if_not_exists, error);
                }
                let options = apply_option_changes(&[], options)?;
                let check = self.server_check(&s, &options, class_oid::PG_USER_MAPPING)?;
                stored(ExtObject::UserMapping(UserMapping { oid: 0, user, server: s.oid, options }), true, check)
            }
            ForeignDdl::AlterMapping { user, server, options } => {
                let snap = self.snapshot()?;
                let user = mapping_role(user)?;
                let s = snap.foreign_server_by_name(server).ok_or_else(|| server_does_not_exist(server))?.clone();
                let mut m = snap
                    .user_mapping(user, s.oid)
                    .ok_or_else(|| mapping_does_not_exist(&snap.mapping_user_name(user), server))?
                    .clone();
                self.require_mapping_rights(user, &s)?;
                m.options = apply_option_changes(&m.options, options)?;
                let check = self.server_check(&s, &m.options, class_oid::PG_USER_MAPPING)?;
                stored(ExtObject::UserMapping(m), false, check)
            }
            ForeignDdl::DropMapping { if_exists, user, server } => {
                return self.drop_user_mapping(*if_exists, user, server).map(|()| None);
            }
            ForeignDdl::Alter { kind, name, action } => return self.alter_foreign(*kind, name, action).map(|()| None),
            ForeignDdl::Drop { kind, if_exists, names, cascade } => {
                return self.drop_foreign(*kind, *if_exists, names, *cascade).map(|()| None);
            }
            ForeignDdl::ImportSchema { server, local_schema, .. } => {
                // PG `ImportForeignSchema`: the server and USAGE on it, the schema, then the wrapper's handler.
                let snap = self.snapshot()?;
                let s = snap.foreign_server_by_name(server).ok_or_else(|| server_does_not_exist(server))?.clone();
                self.require_server_usage(self.current_user(), &s)?;
                let ns = self.env()?.namespace_oid(local_schema)?;
                self.require_schema_create(ns)?;
                let Some(w) = snap.foreign_wrapper(s.wrapper) else {
                    return Err(errors::cache_lookup_failed("foreign-data wrapper", s.wrapper));
                };
                if w.handler == 0 {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("foreign-data wrapper \"{}\" has no handler", w.name),
                    ));
                }
                return Err(PgError::unimplemented("CAT-13", "IMPORT FOREIGN SCHEMA through a foreign-data wrapper handler"));
            }
            ForeignDdl::TableOptions { foreign, if_exists, table, changes } => {
                return self.alter_foreign_options(*foreign, *if_exists, table, changes).map(|()| None);
            }
        }))
    }

    /// The object a CREATE names exists: skipped under IF NOT EXISTS, else the error.
    fn skip_existing(&mut self, if_not_exists: bool, error: PgError) -> Result<Option<ForeignChange>> {
        if !if_not_exists {
            return Err(error);
        }
        self.notice(skipping(error));
        Ok(None)
    }

    fn prepare_create_wrapper(
        &mut self,
        name: &str,
        handler: Option<&QName>,
        validator: Option<&QName>,
        options: &[OptionChange],
    ) -> Result<ForeignChange> {
        if !self.current_is_superuser_ext()? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to create foreign-data wrapper \"{name}\""),
            )
            .with_hint("Must be superuser to create a foreign-data wrapper."));
        }
        let env = self.env()?;
        if env.snapshot().foreign_wrapper_by_name(name).is_some() {
            return Err(duplicate(format!("foreign-data wrapper \"{name}\" already exists")));
        }
        let handler = handler.map_or(Ok(0), |f| handler_oid(&env, f))?;
        let validator = validator.map_or(Ok(0), |f| validator_oid(&env, f))?;
        let options = apply_option_changes(&[], options)?;
        let check = check_options(&env, validator, &options, class_oid::PG_FOREIGN_DATA_WRAPPER)?;
        let owner = self.current_user();
        let row = ForeignDataWrapper { oid: 0, name: name.to_string(), owner, handler, validator, acl: None, options };
        Ok(stored(ExtObject::ForeignDataWrapper(row), true, check))
    }

    fn prepare_alter_wrapper(
        &mut self,
        name: &str,
        handler: Option<&Option<QName>>,
        validator: Option<&Option<QName>>,
        options: &[OptionChange],
    ) -> Result<ForeignChange> {
        if !self.current_is_superuser_ext()? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to alter foreign-data wrapper \"{name}\""),
            )
            .with_hint("Must be superuser to alter a foreign-data wrapper."));
        }
        let env = self.env()?;
        let mut w = env.snapshot().foreign_wrapper_by_name(name).ok_or_else(|| wrapper_does_not_exist(name))?.clone();
        if let Some(handler) = handler {
            w.handler = handler.as_ref().map_or(Ok(0), |f| handler_oid(&env, f))?;
            self.notice(warning(
                "changing the foreign-data wrapper handler can change behavior of existing foreign tables",
            ));
        }
        if let Some(validator) = validator {
            w.validator = validator.as_ref().map_or(Ok(0), |f| validator_oid(&env, f))?;
            // Without a validator nothing can become invalid.
            if w.validator != 0 {
                self.notice(warning(
                    "changing the foreign-data wrapper validator can cause the options for dependent objects to become invalid",
                ));
            }
        }
        let mut check = None;
        if !options.is_empty() {
            w.options = apply_option_changes(&w.options, options)?;
            check = check_options(&env, w.validator, &w.options, class_oid::PG_FOREIGN_DATA_WRAPPER)?;
        }
        Ok(stored(ExtObject::ForeignDataWrapper(w), false, check))
    }

    /// The validator call for options of `catalog` that hang off `server`.
    pub(crate) fn server_check(
        &mut self,
        server: &ForeignServer,
        options: &[(String, String)],
        catalog: Oid,
    ) -> Result<Option<OptionCheck>> {
        let env = self.env()?;
        let validator = env.snapshot().foreign_wrapper(server.wrapper).map_or(0, |w| w.validator);
        check_options(&env, validator, options, catalog)
    }

    fn require_wrapper_usage(&mut self, role: Oid, w: &ForeignDataWrapper) -> Result<()> {
        if self.has_usage(role, AclObject::ForeignDataWrapper, w.owner, w.acl.as_ref())? {
            return Ok(());
        }
        Err(errors::permission_denied_for("foreign-data wrapper", &w.name))
    }

    /// 42501 `permission denied for foreign server x` without USAGE for `role`.
    pub(crate) fn require_server_usage(&mut self, role: Oid, s: &ForeignServer) -> Result<()> {
        if self.has_usage(role, AclObject::ForeignServer, s.owner, s.acl.as_ref())? {
            return Ok(());
        }
        Err(errors::permission_denied_for("foreign server", &s.name))
    }

    fn has_usage(&mut self, role: Oid, kind: AclObject, owner: Oid, stored: Option<&Acl>) -> Result<bool> {
        let snap = self.snapshot()?;
        let graph = RoleGraph::build(&snap, self.env()?.database())?;
        acl::has_privilege(&graph, role, owner, &acl::effective_acl(kind, owner, stored)?, acl_mode::USAGE)
    }

    /// PG `user_mapping_ddl_aclcheck`: the owner of the server may change every mapping, another role its
    /// own one when it has USAGE on the server.
    fn require_mapping_rights(&mut self, user: Oid, server: &ForeignServer) -> Result<()> {
        let owned = self.require_owner(&ObjectAddress::new(ObjClass::ForeignServer, server.oid));
        if owned.is_ok() || user != self.current_user() {
            return owned;
        }
        self.require_server_usage(user, server)
    }

    fn drop_user_mapping(&mut self, if_exists: bool, user: &MappingUser, server: &str) -> Result<()> {
        let missing = |txn: &mut Self, error: PgError| {
            if !if_exists {
                return Err(error);
            }
            txn.notice(PgError::notice(format!("{}, skipping", error.message)));
            Ok(())
        };
        let user = match user {
            MappingUser::Missing(name) => return missing(self, undefined(format!("role \"{name}\" does not exist"))),
            other => mapping_role(other)?,
        };
        let snap = self.snapshot()?;
        let Some(s) = snap.foreign_server_by_name(server).cloned() else {
            return missing(self, server_does_not_exist(server));
        };
        let Some(m) = snap.user_mapping(user, s.oid) else {
            return missing(self, mapping_does_not_exist(&snap.mapping_user_name(user), server));
        };
        self.require_mapping_rights(user, &s)?;
        self.drop_objects(&[ObjectAddress::new(ObjClass::UserMapping, m.oid)], DropBehavior::Cascade)
    }

    fn alter_foreign(&mut self, kind: ForeignKind, name: &str, action: &AlterExt) -> Result<()> {
        let snap = self.snapshot()?;
        match (kind, action) {
            (_, AlterExt::SetSchema(_)) => Err(PgError::internal("foreign objects have no schema")),
            (ForeignKind::Wrapper, AlterExt::Rename(new_name)) => {
                let mut w = snap.foreign_wrapper_by_name(name).ok_or_else(|| wrapper_does_not_exist(name))?.clone();
                self.require_owner(&ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid))?;
                if snap.foreign_wrapper_by_name(new_name).is_some() {
                    return Err(duplicate(format!("foreign-data wrapper \"{new_name}\" already exists")));
                }
                w.name = new_name.clone();
                self.put_ext(ExtObject::ForeignDataWrapper(w))
            }
            (ForeignKind::Server, AlterExt::Rename(new_name)) => {
                let mut s = snap.foreign_server_by_name(name).ok_or_else(|| server_does_not_exist(name))?.clone();
                self.require_owner(&ObjectAddress::new(ObjClass::ForeignServer, s.oid))?;
                if snap.foreign_server_by_name(new_name).is_some() {
                    return Err(duplicate(format!("server \"{new_name}\" already exists")));
                }
                s.name = new_name.clone();
                self.put_ext(ExtObject::ForeignServer(s))
            }
            (ForeignKind::Wrapper, AlterExt::Owner(owner)) => {
                let w = snap.foreign_wrapper_by_name(name).ok_or_else(|| wrapper_does_not_exist(name))?.clone();
                self.set_wrapper_owner(w, *owner)
            }
            (ForeignKind::Server, AlterExt::Owner(owner)) => {
                let s = snap.foreign_server_by_name(name).ok_or_else(|| server_does_not_exist(name))?.clone();
                self.set_server_owner(s, *owner)
            }
        }
    }

    /// PG `AlterForeignDataWrapperOwner_internal`.
    pub(crate) fn set_wrapper_owner(&mut self, mut w: ForeignDataWrapper, new_owner: Oid) -> Result<()> {
        let denied = |hint: &str| {
            PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to change owner of foreign-data wrapper \"{}\"", w.name),
            )
            .with_hint(hint)
        };
        if !self.current_is_superuser_ext()? {
            return Err(denied("Must be superuser to change owner of a foreign-data wrapper."));
        }
        if !self.is_superuser(new_owner)? {
            return Err(denied("The owner of a foreign-data wrapper must be a superuser."));
        }
        if w.owner == new_owner {
            return Ok(());
        }
        w.acl = w.acl.as_ref().map(|a| aclnewowner(a, w.owner, new_owner)).transpose()?;
        w.owner = new_owner;
        self.put_ext(ExtObject::ForeignDataWrapper(w))
    }

    /// PG `AlterForeignServerOwner_internal`.
    pub(crate) fn set_server_owner(&mut self, mut s: ForeignServer, new_owner: Oid) -> Result<()> {
        if s.owner == new_owner {
            return Ok(());
        }
        if !self.current_is_superuser_ext()? {
            self.require_owner(&ObjectAddress::new(ObjClass::ForeignServer, s.oid))?;
            let snap = self.snapshot()?;
            let graph = RoleGraph::build(&snap, self.env()?.database())?;
            check_can_set_role(&snap, &graph, self.current_user(), new_owner)?;
            if let Some(w) = snap.foreign_wrapper(s.wrapper) {
                self.require_wrapper_usage(new_owner, w)?;
            }
        }
        s.acl = s.acl.as_ref().map(|a| aclnewowner(a, s.owner, new_owner)).transpose()?;
        s.owner = new_owner;
        self.put_ext(ExtObject::ForeignServer(s))
    }

    fn drop_foreign(&mut self, kind: ForeignKind, if_exists: bool, names: &[String], cascade: bool) -> Result<()> {
        let mut targets = Vec::new();
        for name in names {
            let snap = self.snapshot()?;
            let (found, error) = match kind {
                ForeignKind::Wrapper => (
                    snap.foreign_wrapper_by_name(name).map(|w| ObjectAddress::new(ObjClass::ForeignDataWrapper, w.oid)),
                    wrapper_does_not_exist(name),
                ),
                ForeignKind::Server => (
                    snap.foreign_server_by_name(name).map(|s| ObjectAddress::new(ObjClass::ForeignServer, s.oid)),
                    server_does_not_exist(name),
                ),
            };
            match found {
                Some(addr) => {
                    self.require_owner(&addr)?;
                    targets.push(addr);
                }
                None if if_exists => self.notice(PgError::notice(format!("{}, skipping", error.message))),
                None => return Err(error),
            }
        }
        if targets.is_empty() {
            return Ok(());
        }
        self.drop_objects(&targets, if cascade { DropBehavior::Cascade } else { DropBehavior::Restrict })
    }

    /// The end of CREATE FOREIGN TABLE (PG `CreateForeignTable`): the server and the options of `table`.
    pub(crate) fn attach_foreign_table(&mut self, table: Oid, spec: &ForeignTableSpec) -> Result<()> {
        let snap = self.snapshot()?;
        let server = snap.foreign_server_by_name(&spec.server).ok_or_else(|| server_does_not_exist(&spec.server))?.clone();
        self.require_server_usage(self.current_user(), &server)?;
        let options = apply_option_changes(&[], &spec.options)?;
        let mut columns = std::collections::BTreeMap::new();
        for (name, changes) in &spec.columns {
            let attnum = foreign_column(&snap, table, name)?;
            columns.insert(attnum, apply_option_changes(&[], changes)?);
        }
        self.update_relation(table, |r| {
            r.foreign = Some(ForeignTable { server: server.oid, options, columns });
            Ok(())
        })?;
        foreign_table_checks(&self.env()?, table).map(|_| ())
    }

    /// `OPTIONS (..)` of a column ALTER TABLE has just added, which only a foreign table takes.
    pub(crate) fn set_added_column_options(&mut self, table: Oid, attnum: i16, changes: &[OptionChange]) -> Result<()> {
        let options = apply_option_changes(&[], changes)?;
        self.update_relation(table, |r| {
            let Some(foreign) = r.foreign.as_mut() else {
                return Err(PgError::new(SqlState::WRONG_OBJECT_TYPE, format!("\"{}\" is not a foreign table", r.name)));
            };
            foreign.columns.insert(attnum, options);
            Ok(())
        })
    }

    fn alter_foreign_options(
        &mut self,
        foreign: bool,
        if_exists: bool,
        table: &QName,
        changes: &[(Option<String>, Vec<OptionChange>)],
    ) -> Result<()> {
        let env = self.env()?;
        let oid = match env.lookup_class(table.schema.as_deref(), &table.name)? {
            Some(ClassRef::Relation(oid)) => oid,
            Some(_) => return Err(errors::not_a(&table.name, if foreign { "foreign table" } else { "table" })),
            None if if_exists => {
                self.notice(PgError::notice(format!("relation \"{}\" does not exist, skipping", table.name)));
                return Ok(());
            }
            None => return Err(env.missing_relation(table.schema.as_deref(), &table.name)),
        };
        self.require_owner(&ObjectAddress::relation(oid))?;
        let snap = self.snapshot()?;
        let rel = snap.relation(oid).ok_or_else(|| errors::cache_lookup_failed("relation", oid))?;
        let Some(mut row) = rel.foreign.clone() else {
            if foreign {
                return Err(errors::not_a(&table.name, "foreign table"));
            }
            let on_column = changes.first().is_some_and(|(column, _)| column.is_some());
            let action = if on_column { "ALTER COLUMN ... OPTIONS" } else { "OPTIONS" };
            return Err(PgError::new(
                SqlState::WRONG_OBJECT_TYPE,
                format!("ALTER action {action} cannot be performed on relation \"{}\"", rel.name),
            )
            .with_detail(format!(
                "This operation is not supported for {}.",
                crate::ddl::alter_table::kind_plural(rel.kind)
            )));
        };
        change_table_options(&env, &snap, oid, &mut row, changes).1?;
        self.update_relation(oid, |r| {
            r.foreign = Some(row);
            Ok(())
        })
    }
}
