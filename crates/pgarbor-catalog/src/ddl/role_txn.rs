//! `CatalogTxn` DDL methods for roles and role memberships (split from `role.rs`).
use super::*;

impl<'a> CatalogTxn<'a> {
    /// CREATE ROLE. Requires the CREATEROLE attribute (or superuser); creating a SUPERUSER /
    /// REPLICATION / BYPASSRLS role needs the corresponding attribute yourself (superuser for the
    /// first); else 42501 `errors::permission_denied_create_role`. Checks: reserved `pg_` prefix
    /// (42939), duplicate (42710), password hashed (22023 `errors::password_not_hashed` unless it
    /// starts with `SCRAM-SHA-256$` or is `md5` + 32 hex). Inserts `Role{..}`; processes `in_roles`,
    /// `members`, `admins` through the membership logic below (grantor = current user). Returns the
    /// new OID.
    // CONTRACT
    pub fn create_role(&mut self, spec: &CreateRoleSpec) -> Result<Oid> {
        let cur = self.current_user();
        check_conn_limit(spec.conn_limit)?;

        if !is_super(&self.data, cur) {
            let need = |attr: &str| {
                errors::permission_denied_to("create role").with_detail(format!(
                    "Only roles with the {attr} attribute may create roles with the {attr} attribute."
                ))
            };
            if !has_createrole(&self.data, cur) {
                return Err(errors::permission_denied_create_role());
            }
            if spec.superuser {
                return Err(need("SUPERUSER"));
            }
            if spec.create_db && !has_createdb(&self.data, cur) {
                return Err(need("CREATEDB"));
            }
            if spec.replication && !has_replication(&self.data, cur) {
                return Err(need("REPLICATION"));
            }
            if spec.bypass_rls && !has_bypassrls(&self.data, cur) {
                return Err(need("BYPASSRLS"));
            }
        }

        if reserved_name(&spec.name) {
            return Err(errors::reserved_role_name(&spec.name));
        }
        if role_name_taken(&self.data, &spec.name) {
            return Err(errors::role_already_exists(&spec.name));
        }

        let mut password = None;
        if let Some(p) = &spec.password {
            password = check_password(p)?;
            match &password {
                None => self.notice(empty_password_notice()),
                Some(v) if v.starts_with("md5") => self.notice(md5_password_warning()),
                Some(_) => {}
            }
        }

        let oid = self.new_oid()?;
        self.put(CatalogObject::Role(Role {
            oid,
            name: spec.name.clone(),
            superuser: spec.superuser,
            inherit: spec.inherit,
            create_role: spec.create_role,
            create_db: spec.create_db,
            can_login: spec.can_login,
            replication: spec.replication,
            bypass_rls: spec.bypass_rls,
            conn_limit: spec.conn_limit,
            password,
            valid_until: spec.valid_until,
            config: Vec::new(),
            superuser_config: Vec::new(),
        }))?;
        self.record_created(ObjectAddress::new(ObjClass::Role, oid));

        // OID 0 in the clause lists is the role being created (see `CreateRoleSpec`).
        let own = |r: Oid| if r == 0 { oid } else { r };
        // IN ROLE: the new role becomes a member of each.
        for r in spec.in_roles.iter().map(|&r| own(r)) {
            if attrs(&self.data, r).is_none() {
                return Err(errors::cache_lookup_failed("role", r));
            }
            check_membership_authorization(&self.data, cur, r, true)?;
            add_role_mems(self, cur, r, &[oid], 0, GrantOpts::default())?;
        }

        // A non-superuser creator administers the role it created (grantor: the bootstrap superuser).
        if !is_super(&self.data, cur) {
            let o = GrantOpts { admin: Some(true), inherit: Some(false), set: Some(false) };
            add_role_mems(self, BOOTSTRAP_SUPERUSER, oid, &[cur], BOOTSTRAP_SUPERUSER, o)?;
            if let Some(g) = spec.self_grant {
                let o = GrantOpts { admin: Some(false), inherit: Some(g.inherit), set: Some(g.set) };
                add_role_mems(self, cur, oid, &[cur], cur, o)?;
            }
        }

        if !spec.members.is_empty() {
            let members: Vec<Oid> = spec.members.iter().map(|&r| own(r)).collect();
            add_role_mems(self, cur, oid, &members, 0, GrantOpts::default())?;
        }
        if !spec.admins.is_empty() {
            let admins: Vec<Oid> = spec.admins.iter().map(|&r| own(r)).collect();
            add_role_mems(self, cur, oid, &admins, 0, GrantOpts { admin: Some(true), ..GrantOpts::default() })?;
        }
        Ok(oid)
    }

    /// ALTER ROLE `role` attribute changes (`user.c AlterRole`): the superuser-only attributes
    /// (SUPERUSER, REPLICATION, BYPASSRLS) need superuser; the others need CREATEROLE plus ADMIN OPTION
    /// on the target role; any role may change its own PASSWORD. The bootstrap superuser (OID 10)
    /// cannot lose SUPERUSER: 42501 `permission denied to alter role` DETAIL `The bootstrap
    /// superuser must have the SUPERUSER attribute.`
    // CONTRACT
    pub fn alter_role(&mut self, role: Oid, changes: &RoleChanges) -> Result<()> {
        let cur = self.current_user();
        if let Some(l) = changes.conn_limit {
            check_conn_limit(l)?;
        }
        let target = attrs(&self.data, role).ok_or_else(|| errors::cache_lookup_failed("role", role))?;
        if reserved_name(&target.name) {
            return Err(errors::reserved_role_name(&target.name).with_detail("Cannot alter reserved roles."));
        }
        if !self.data.roles.contains_key(&role) {
            return Err(builtin_role_error("alter role", &target.name));
        }

        let cur_super = is_super(&self.data, cur);
        if !cur_super && target.superuser {
            return Err(errors::permission_denied_to("alter role")
                .with_detail("Only roles with the SUPERUSER attribute may alter roles with the SUPERUSER attribute."));
        }
        if !cur_super && changes.superuser.is_some() {
            return Err(errors::permission_denied_to("alter role")
                .with_detail("Only roles with the SUPERUSER attribute may change the SUPERUSER attribute."));
        }

        if !has_createrole(&self.data, cur) || !is_admin_of_role(&self.data, cur, role) {
            if changes.inherit.is_some()
                || changes.create_role.is_some()
                || changes.create_db.is_some()
                || changes.can_login.is_some()
                || changes.conn_limit.is_some()
                || changes.valid_until.is_some()
                || changes.replication.is_some()
                || changes.bypass_rls.is_some()
            {
                return Err(errors::permission_denied_to("alter role").with_detail(format!(
                    "Only roles with the CREATEROLE attribute and the ADMIN option on role \"{}\" may alter this role.",
                    target.name
                )));
            }
            if changes.password.is_some() && role != cur {
                return Err(errors::permission_denied_to("alter role").with_detail(
                    "To change another role's password, the current user must have the CREATEROLE attribute and the ADMIN option on the role.",
                ));
            }
        } else if !cur_super {
            let change_attr = |attr: &str| {
                errors::permission_denied_to("alter role")
                    .with_detail(format!("Only roles with the {attr} attribute may change the {attr} attribute."))
            };
            if changes.create_db.is_some() && !has_createdb(&self.data, cur) {
                return Err(change_attr("CREATEDB"));
            }
            if changes.replication.is_some() && !has_replication(&self.data, cur) {
                return Err(change_attr("REPLICATION"));
            }
            if changes.bypass_rls.is_some() && !has_bypassrls(&self.data, cur) {
                return Err(change_attr("BYPASSRLS"));
            }
        }

        if changes.members.is_some() && !has_admin_privs_of_role(&self.data, cur, role) {
            return Err(errors::permission_denied_to("alter role").with_detail(format!(
                "Only roles with the ADMIN option on role \"{}\" may add or drop members.",
                target.name
            )));
        }

        // PG raises ERRCODE_FEATURE_NOT_SUPPORTED (0A000) here (the doc comment above says 42501).
        if changes.superuser == Some(false) && role == BOOTSTRAP_SUPERUSER {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "permission denied to alter role")
                .with_detail("The bootstrap superuser must have the SUPERUSER attribute."));
        }

        // Password: Some(Some(p)) sets, Some(None) clears.
        let new_password: Option<Option<String>> = match &changes.password {
            None => None,
            Some(None) => Some(None),
            Some(Some(p)) => {
                let v = check_password(p)?;
                match &v {
                    None => self.notice(empty_password_notice()),
                    Some(v) if v.starts_with("md5") => self.notice(md5_password_warning()),
                    Some(_) => {}
                }
                Some(v)
            }
        };

        self.update_role(role, |r| {
            if let Some(v) = changes.superuser {
                r.superuser = v;
            }
            if let Some(v) = changes.inherit {
                r.inherit = v;
            }
            if let Some(v) = changes.create_role {
                r.create_role = v;
            }
            if let Some(v) = changes.create_db {
                r.create_db = v;
            }
            if let Some(v) = changes.can_login {
                r.can_login = v;
            }
            if let Some(v) = changes.replication {
                r.replication = v;
            }
            if let Some(v) = changes.bypass_rls {
                r.bypass_rls = v;
            }
            if let Some(v) = changes.conn_limit {
                r.conn_limit = v;
            }
            if let Some(p) = &new_password {
                r.password = p.clone();
            }
            if let Some(v) = &changes.valid_until {
                r.valid_until = *v;
            }
            Ok(())
        })?;

        let Some(change) = &changes.members else { return Ok(()) };
        let env = self.env()?;
        let members = change.members.iter().map(|name| env.role_oid(name)).collect::<Result<Vec<_>>>()?;
        if change.drop {
            self.del_role_mems(role, &members, 0, None, false)
        } else {
            add_role_mems(self, cur, role, &members, 0, GrantOpts::default())
        }
    }

    /// ALTER ROLE `role` RENAME TO `new_name`: duplicate 42710; `pg_` prefix 42939; the session /
    /// current user cannot be renamed (`session user cannot be renamed`, 0A000); a role with an MD5
    /// password loses it in PG (`MD5 password cleared because of role rename` NOTICE) - only when
    /// the stored verifier starts with `md5` (SCRAM verifiers are kept).
    // CONTRACT
    pub fn rename_role(&mut self, role: Oid, new_name: &str) -> Result<()> {
        let cur = self.current_user();
        let target = attrs(&self.data, role).ok_or_else(|| errors::cache_lookup_failed("role", role))?;
        if role == self.env.session_user() {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "session user cannot be renamed"));
        }
        if role == cur {
            return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "current user cannot be renamed"));
        }
        if reserved_name(&target.name) {
            return Err(errors::reserved_role_name(&target.name));
        }
        if reserved_name(new_name) {
            return Err(errors::reserved_role_name(new_name));
        }
        if role_name_taken(&self.data, new_name) {
            return Err(errors::role_already_exists(new_name));
        }
        if target.superuser {
            if !is_super(&self.data, cur) {
                return Err(errors::permission_denied_to("rename role").with_detail(
                    "Only roles with the SUPERUSER attribute may rename roles with the SUPERUSER attribute.",
                ));
            }
        } else if !has_createrole(&self.data, cur) || !is_admin_of_role(&self.data, cur, role) {
            return Err(errors::permission_denied_to("rename role").with_detail(format!(
                "Only roles with the CREATEROLE attribute and the ADMIN option on role \"{}\" may rename this role.",
                target.name
            )));
        }

        let clear_md5 = target.password.as_deref().is_some_and(|p| p.starts_with("md5"));
        if clear_md5 {
            self.notice(notice_msg(
                SqlState::SUCCESSFUL_COMPLETION,
                "MD5 password cleared because of role rename".to_string(),
            ));
        }
        self.update_role(role, |r| {
            r.name = new_name.to_string();
            if clear_md5 {
                r.password = None;
            }
            Ok(())
        })
    }

    /// ALTER ROLE `role` SET name = value / RESET (`value = None`): updates `Role::config`.
    // CONTRACT
    pub fn set_role_config(&mut self, role: Oid, guc: &str, value: Option<&str>) -> Result<()> {
        let cur = self.current_user();
        let target = attrs(&self.data, role).ok_or_else(|| errors::cache_lookup_failed("role", role))?;
        if !self.data.roles.contains_key(&role) {
            return Err(builtin_role_error("alter role", &target.name));
        }
        if target.superuser {
            if !is_super(&self.data, cur) {
                return Err(errors::permission_denied_to("alter role")
                    .with_detail("Only roles with the SUPERUSER attribute may alter roles with the SUPERUSER attribute."));
            }
        } else if (!has_createrole(&self.data, cur) || !is_admin_of_role(&self.data, cur, role)) && role != cur {
            return Err(errors::permission_denied_to("alter role").with_detail(format!(
                "Only roles with the CREATEROLE attribute and the ADMIN option on role \"{}\" may alter this role.",
                target.name
            )));
        }

        let matches =
            |entry: &str| entry.split_once('=').is_some_and(|(n, _)| n.eq_ignore_ascii_case(guc));
        let trusted = self.may_set_parameter(guc)?;
        self.update_role(role, |r| {
            r.superuser_config.retain(|e| !matches(e.as_str()));
            match value {
                Some(v) => {
                    let item = format!("{guc}={v}");
                    if trusted {
                        r.superuser_config.push(item.clone());
                    }
                    if let Some(slot) = r.config.iter_mut().find(|e| matches(e.as_str())) {
                        *slot = item;
                    } else {
                        r.config.push(item);
                    }
                }
                None => r.config.retain(|e| !matches(e.as_str())),
            }
            Ok(())
        })
    }

    /// ALTER ROLE {name | ALL} [IN DATABASE db] SET / RESET (PG `AlterRoleSet` + `AlterSetting`).
    /// `role` 0 is ALL, `guc` None is RESET ALL. A role's cluster-wide settings live on the role and
    /// a database's settings for all roles on the database (as ALTER DATABASE SET writes them).
    /// RESET ALL by anyone but a superuser removes only what `may_reset` allows (PG `GUCArrayReset`).
    pub fn alter_role_setting(
        &mut self,
        role: Oid,
        database: Option<&str>,
        guc: Option<&str>,
        value: Option<&str>,
        may_reset: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let db = self.role_setting_database(role, database)?;
        let superuser = is_super(&self.data, self.current_user());
        // `value` as a parameter: `superuser_config` records only what the setter had the right to set.
        let apply = |config: &mut Vec<String>, value: Option<&str>| {
            let Some(guc) = guc else {
                return config.retain(|e| !superuser && !e.split_once('=').is_some_and(|(guc, _)| may_reset(guc)));
            };
            let matches = |entry: &str| entry.split_once('=').is_some_and(|(n, _)| n.eq_ignore_ascii_case(guc));
            match value {
                Some(v) => {
                    let item = format!("{guc}={v}");
                    match config.iter_mut().find(|e| matches(e.as_str())) {
                        Some(slot) => *slot = item,
                        None => config.push(item),
                    }
                }
                None => config.retain(|e| !matches(e.as_str())),
            }
        };
        let trusted = guc.map_or(Ok(false), |guc| self.may_set_parameter(guc))?;
        let authorized = value.filter(|_| trusted);
        if role != 0 && db == 0 {
            if !self.data.roles.contains_key(&role) {
                let name = attrs(&self.data, role).map(|a| a.name.clone()).unwrap_or_default();
                return Err(builtin_role_error("alter role", &name));
            }
            return self.update_role(role, |r| {
                apply(&mut r.config, value);
                apply(&mut r.superuser_config, authorized);
                Ok(())
            });
        }
        if role == 0 && db != 0 {
            return self.update_database(db, |d| {
                apply(&mut d.config, value);
                apply(&mut d.superuser_config, authorized);
                Ok(())
            });
        }
        let existing = self.data.ext.values().find_map(|o| match o {
            ExtObject::RoleSetting(s) if s.role == role && s.database == db => Some(s.clone()),
            _ => None,
        });
        let mut setting = match existing {
            Some(s) => s,
            None if value.is_none() => return Ok(()),
            None => RoleSetting { oid: self.new_oid()?, role, database: db, config: Vec::new(), superuser_config: Vec::new() },
        };
        apply(&mut setting.config, value);
        apply(&mut setting.superuser_config, authorized);
        if setting.config.is_empty() {
            self.remove(ObjKind::Ext, setting.oid)
        } else {
            self.put_ext(ExtObject::RoleSetting(setting))
        }
    }

    /// Check statement-level DROP ROLE authorization before any name lookup.
    pub(crate) fn check_drop_role_attribute(&self) -> Result<()> {
        if !has_createrole(&self.data, self.current_user()) {
            return Err(errors::permission_denied_to("drop role").with_detail(
                "Only roles with the CREATEROLE attribute and the ADMIN option on the target roles may drop roles.",
            ));
        }
        Ok(())
    }

    /// Whether the current user may set the superuser-context parameter `guc`: as a superuser or by a
    /// grant of SET on it.
    pub(crate) fn may_set_parameter(&mut self, guc: &str) -> Result<bool> {
        let current = self.current_user();
        if is_super(&self.data, current) {
            return Ok(true);
        }
        let snap = self.snapshot()?;
        let graph = RoleGraph::build(&snap, self.env.database())?;
        crate::acl::has_parameter_privilege(&snap, &graph, current, guc, crate::model::acl_mode::SET)
    }

    /// Who may store settings for `role` (0 = every role) in `database` (PG `AlterRoleSet`, before it looks at the
    /// setting itself). Returns the database's OID, 0 for all databases.
    pub fn role_setting_database(&mut self, role: Oid, database: Option<&str>) -> Result<Oid> {
        let cur = self.current_user();
        if role != 0 {
            let target = attrs(&self.data, role).ok_or_else(|| errors::cache_lookup_failed("role", role))?;
            if target.superuser {
                if !is_super(&self.data, cur) {
                    return Err(errors::permission_denied_to("alter role")
                        .with_detail("Only roles with the SUPERUSER attribute may alter roles with the SUPERUSER attribute."));
                }
            } else if (!has_createrole(&self.data, cur) || !is_admin_of_role(&self.data, cur, role)) && role != cur {
                return Err(errors::permission_denied_to("alter role").with_detail(format!(
                    "Only roles with the CREATEROLE attribute and the ADMIN option on role \"{}\" may alter this role.",
                    target.name
                )));
            }
        }
        Ok(match database {
            Some(name) => {
                let snap = self.snapshot()?;
                let db = snap.database_by_name(name).ok_or_else(|| {
                    PgError::new(SqlState(*b"3D000"), format!("database \"{name}\" does not exist"))
                })?;
                if role == 0 && !is_super(&self.data, cur) && !RoleGraph::build(&snap, self.env.database())?
                    .has_privs_of_role(cur, db.owner)?
                {
                    return Err(errors::must_be_owner("database", name));
                }
                db.oid
            }
            None => {
                if role == 0 && !is_super(&self.data, cur) {
                    return Err(errors::permission_denied_to("alter setting")
                        .with_detail("Only roles with the SUPERUSER attribute may alter settings globally."));
                }
                0
            }
        })
    }

    /// DROP ROLE `role` (already resolved): checks in PG order - not the current/session user
    /// (55006), not a builtin role, caller has CREATEROLE + admin (or superuser; dropping a
    /// superuser needs superuser), no owned objects / no ACL grants anywhere (2BP01
    /// `errors::role_cannot_be_dropped`; the role must be the `owner` of nothing: scan relations,
    /// indexes, sequences, types, functions, schemas, databases; also the grantee/grantor in any
    /// ACL). Then removes the role row, all `RoleMembership` rows where it is role or member, its
    /// descriptions, and `Role::config`. Roles that merely HAVE privileges (acl entries) block the
    /// drop with `privileges for <object>` detail lines.
    // CONTRACT
    pub fn drop_role(&mut self, role: Oid) -> Result<()> {
        self.check_drop_role_attribute()?;
        let cur = self.current_user();
        let target = attrs(&self.data, role).ok_or_else(|| errors::cache_lookup_failed("role", role))?;
        if role == cur {
            return Err(errors::cannot_drop_current_user());
        }
        if role == self.env.session_user() {
            return Err(errors::cannot_drop_session_user());
        }
        if target.superuser && !is_super(&self.data, cur) {
            return Err(errors::permission_denied_to("drop role")
                .with_detail("Only roles with the SUPERUSER attribute may drop roles with the SUPERUSER attribute."));
        }
        if !is_admin_of_role(&self.data, cur, role) {
            return Err(errors::permission_denied_to("drop role").with_detail(format!(
                "Only roles with the CREATEROLE attribute and the ADMIN option on role \"{}\" may drop this role.",
                target.name
            )));
        }
        // Pinned (predefined / bootstrap) roles are required by the database system.
        if role < FIRST_NORMAL_OID || !self.data.roles.contains_key(&role) {
            return Err(PgError::new(
                SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
                format!("cannot drop role {} because it is required by the database system", target.name),
            ));
        }

        // Shared dependencies: owned objects and ACL mentions, then grants made BY this role.
        let snap = self.snapshot()?;
        let env = self.env()?;
        let deps = crate::depend::role_dependencies(&snap, role)?;
        // Each line with the OID of its object: PG lists them in that order (`shared_dependency_comparator`).
        let mut lines: Vec<(Oid, String)> = Vec::with_capacity(deps.len());
        let large_objects = self.large_objects_owned_by(&[role])?;
        let granting = self.large_objects_granting(&[role])?;
        for dep in &deps {
            let desc = match crate::describe::describe(&env, &dep.object)? {
                Some(d) => d,
                None => continue,
            };
            lines.push((dep.object.oid, match dep.kind {
                crate::depend::SharedDepKind::Owner => format!("owner of {desc}"),
                crate::depend::SharedDepKind::Acl => format!("privileges for {desc}"),
            }));
        }
        // `SHARED_DEPENDENCY_POLICY`: roles named in a policy's TO list.
        for r in snap.user_relations() {
            for p in &r.policies {
                if p.roles.contains(&role) {
                    lines.push((p.oid, format!("target of policy {} on table {}", p.name, r.name)));
                }
            }
        }
        lines.extend(self.default_acl_role_dependencies(&snap, role));
        for oid in large_objects {
            lines.push((oid, format!("owner of large object {oid}")));
        }
        for oid in granting {
            lines.push((oid, format!("privileges for large object {oid}")));
        }
        for m in self.data.memberships.values().filter(|m| !m.dropped) {
            if m.grantor == role && m.role != role && m.member != role {
                let (member, granted) = (name_of(&self.data, m.member), name_of(&self.data, m.role));
                lines.push((m.oid, format!("privileges for membership of role {member} in role {granted}")));
            }
        }
        lines.sort_by_key(|(oid, _)| *oid);
        let lines: Vec<String> = lines.into_iter().map(|(_, line)| line).collect();
        if !lines.is_empty() {
            return Err(errors::role_cannot_be_dropped(&target.name, &lines));
        }

        let doomed: Vec<Oid> =
            self.data.memberships.values().filter(|m| !m.dropped && (m.role == role || m.member == role)).map(|m| m.oid).collect();
        for oid in doomed {
            self.remove(ObjKind::RoleMembership, oid)?;
        }
        self.clear_descriptions(ObjClass::Role.classid(), role)?;
        let settings: Vec<Oid> = self.data.ext.values().filter_map(|o| match o {
            ExtObject::RoleSetting(s) if s.role == role => Some(s.oid),
            _ => None,
        }).collect();
        for oid in settings {
            self.remove(ObjKind::Ext, oid)?;
        }
        self.remove(ObjKind::Role, role)?;
        self.record_dropped(ObjectAddress::new(ObjClass::Role, role));
        Ok(())
    }

    /// GRANT `spec.role` TO `spec.member` (PG 16+ semantics; rows keyed by (role, member, grantor)):
    /// authorization via `check_role_membership_authorization` (superuser, or admin option on the
    /// role); no self-membership (`role "a" is a member of role "a"` 0LP01); no cycles (0LP01
    /// `errors::circular_membership(role, member)`); granting to a role that already has the
    /// grant from the same grantor updates the options and emits NOTICE `role "m" has already been
    /// granted membership in role "r" by role "g"` (00000? severity NOTICE, SQLSTATE 00000) when
    /// nothing changes. Inserts/updates `RoleMembership{oid, role, member, grantor, admin_option,
    /// inherit_option (default = member's `inherit`), set_option}`. Granting a `pg_` predefined role
    /// is allowed for superusers.
    // CONTRACT
    pub fn grant_role(&mut self, spec: &MembershipSpec) -> Result<()> {
        let cur = self.current_user();
        if attrs(&self.data, spec.role).is_none() {
            return Err(errors::cache_lookup_failed("role", spec.role));
        }
        if attrs(&self.data, spec.member).is_none() {
            return Err(errors::cache_lookup_failed("role", spec.member));
        }
        check_membership_authorization(&self.data, cur, spec.role, true)?;
        // Each option is explicit when `Some`; omitted options keep an existing row's value (PG AddRoleMems).
        let opts = GrantOpts {
            admin: spec.admin_option,
            inherit: spec.inherit_option,
            set: spec.set_option,
        };
        let grantor = normalize_grantor(cur, spec.grantor);
        add_role_mems(self, cur, spec.role, &[spec.member], grantor, opts)
    }

    /// REVOKE role FROM member [GRANTED BY grantor] (`option` = REVOKE ADMIN | INHERIT | SET OPTION
    /// FOR ..., which only clears that option). Missing membership -> WARNING 01000 `role "m" has not been
    /// granted membership in role "r" by role "g"` (not an error). CASCADE/RESTRICT dependent
    /// grants (grants made by `member` through its admin option) follow PG `DelRoleMems`
    /// (RESTRICT -> 2BP01 `dependent privileges exist` HINT `Use CASCADE to revoke them too.`).
    // CONTRACT
    pub fn revoke_role(&mut self, spec: &MembershipSpec, option: Option<MembershipOption>, cascade: bool) -> Result<()> {
        let cur = self.current_user();
        if attrs(&self.data, spec.role).is_none() {
            return Err(errors::cache_lookup_failed("role", spec.role));
        }
        check_membership_authorization(&self.data, cur, spec.role, false)?;
        self.del_role_mems(spec.role, &[spec.member], normalize_grantor(cur, spec.grantor), option, cascade)
    }

    /// PG `DelRoleMems`: every member is planned before any grant is removed.
    fn del_role_mems(
        &mut self,
        role: Oid,
        members: &[Oid],
        grantor: Oid,
        option: Option<MembershipOption>,
        cascade: bool,
    ) -> Result<()> {
        let grantor = check_role_grantor(&self.data, self.current_user(), role, grantor, false)?;
        let rolename = name_of(&self.data, role);

        let mem: Vec<RoleMembership> = memberships(&self.data).into_iter().filter(|e| e.role == role).collect();
        let mut actions = vec![RevokeAction::Noop; mem.len()];
        for &member in members {
            if !plan_single_revoke(&mem, &mut actions, member, grantor, option, cascade)? {
                let w = warning_msg(format!(
                    "role \"{}\" has not been granted membership in role \"{}\" by role \"{}\"",
                    name_of(&self.data, member),
                    rolename,
                    name_of(&self.data, grantor)
                ));
                self.notice(w);
            }
        }

        // Tombstone deleted builtins (including materialized overrides) so defaults never resurrect.
        let builtin = builtin_memberships();
        for (i, a) in actions.iter().enumerate() {
            match a {
                RevokeAction::Noop => {}
                RevokeAction::DeleteGrant => {
                    let oid = mem[i].oid;
                    if builtin.iter().any(|b| b.oid == oid) {
                        self.put(CatalogObject::RoleMembership(RoleMembership { dropped: true, ..mem[i].clone() }))?;
                    } else if self.data.memberships.contains_key(&oid) {
                        self.remove(ObjKind::RoleMembership, oid)?;
                    }
                }
                RevokeAction::RemoveAdmin | RevokeAction::RemoveInherit | RevokeAction::RemoveSet => {
                    let mut m = mem[i].clone();
                    match a {
                        RevokeAction::RemoveInherit => m.inherit_option = false,
                        RevokeAction::RemoveSet => m.set_option = false,
                        _ => m.admin_option = false,
                    }
                    self.put(CatalogObject::RoleMembership(m))?;
                }
            }
        }
        Ok(())
    }
}

