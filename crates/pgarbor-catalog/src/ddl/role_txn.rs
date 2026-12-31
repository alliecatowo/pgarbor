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
}

#[path = "role_txn_drop.rs"]
mod role_txn_drop;

