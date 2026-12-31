//! Role and session-authorization identity helpers split from `session_utility.rs`.
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::{CatalogEnv, CatalogSnapshot, SearchPath};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_exec::context::{GucAccess, ParameterRights};

use crate::guc::{GucScope, GucTable};
use crate::session::Session;
use crate::types::StatementResult;

use super::{command, on_off, scope_of, single_value};

/// PG `check_role`: the role must exist and `session_user` must be allowed to set it.
pub(crate) fn settable_role(snapshot: &CatalogSnapshot, graph: &RoleGraph, session_user: Oid, name: &str) -> Result<Oid> {
    let role = snapshot.role_by_name(name).ok_or_else(|| no_such_role(name))?.oid;
    if graph.can_set_role(session_user, role)? {
        return Ok(role);
    }
    Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, format!("permission denied to set role \"{name}\"")))
}

/// PG `check_session_authorization`: the target must be the user who connected, or that user a superuser.
pub(crate) fn settable_session_user(
    snapshot: &CatalogSnapshot,
    graph: &RoleGraph,
    authenticated: Oid,
    name: &str,
) -> Result<Oid> {
    let role = snapshot.role_by_name(name).ok_or_else(|| no_such_role(name))?.oid;
    if role == authenticated || graph.is_superuser(authenticated) {
        return Ok(role);
    }
    Err(PgError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied to set session authorization \"{name}\""),
    ))
}

fn no_such_role(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("role \"{name}\" does not exist"))
}

/// `SET ROLE` argument: `none` (exact, as PG `check_role` compares with strcmp) means no role.
pub(super) fn role_arg(values: &[String]) -> Result<Option<String>> {
    let role = single_value("role", values)?;
    if role == "none" {
        Ok(None)
    } else {
        Ok(Some(role))
    }
}

/// The `(session user, role)` OID slots; role `0` = none.
pub(crate) fn identity_slots(guc: &GucTable) -> Result<(Oid, Oid)> {
    let oid = |name: &str| {
        let text = guc.show(name)?;
        text.parse::<Oid>().map_err(|_| PgError::internal(format!("invalid {name} \"{text}\"")))
    };
    Ok((oid("session_authorization_oid")?, oid("role_oid")?))
}

impl Session {
    /// OID of the connection's authenticated role (`SessionOptions::user`).
    fn connection_user_oid(&self, env: &CatalogEnv) -> Result<Oid> {
        match env.snapshot().role_by_name(&self.opts.user) {
            Some(role) => Ok(role.oid),
            None => Err(PgError::new(
                SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
                format!("role \"{}\" does not exist", self.opts.user),
            )),
        }
    }

    /// Rebuild the cached naming context for a new current/session user (`$user` in search_path depends
    /// on the current user). `base` supplies the snapshot.
    fn rebuild_env(&mut self, base: &CatalogEnv, current: Oid, session: Oid) -> Result<()> {
        let path = SearchPath::parse(&self.guc.show("search_path")?)?;
        let env = CatalogEnv::new(base.snapshot().clone(), &path, current)?
            .with_temp_namespace(self.temp_namespace_oid(), &path)?
            .with_session(session, self.database_oid)
            .with_row_security(crate::guc_derive::row_security(&self.guc)?)
            .with_replica_role(crate::guc_derive::replica_role(&self.guc)?)
            .with_io_config(crate::guc_derive::io_config(&self.guc)?)
            .with_check_function_bodies(crate::guc_derive::check_function_bodies(&self.guc)?)
            .with_plpgsql_extra_checks(crate::guc_derive::plpgsql_extra_checks(&self.guc, "plpgsql.extra_errors"), crate::guc_derive::plpgsql_extra_checks(&self.guc, "plpgsql.extra_warnings"))
            .with_icu_validation_level(crate::guc_derive::icu_validation_level(&self.guc)?)
            .with_printer(std::sync::Arc::new(pgarbor_sql::printer::SqlPrinter))
            .with_branch_catalogs(crate::table_at::catalogs(&self.db, &path, current, self.database_oid))
            .with_record_shapes(self.record_shapes.clone())
            // Within a transaction this tells what it has added itself (`check_safe_enum_use`).
            .with_committed(base.committed().cloned());
        GucAccess::set_parameter_rights(&self.guc, ParameterRights::of(&env)?);
        self.env = Some(env);
        Ok(())
    }

    /// Act as the role a statement selected itself (`set_config('role', ..)`, `SET role` in a
    /// function): the OID slots say which.
    pub(crate) fn adopt_role_change(&mut self) -> Result<()> {
        let (session_oid, role_oid) = identity_slots(&self.guc)?;
        let current = if role_oid == 0 { session_oid } else { role_oid };
        if current == self.user_oid && session_oid == self.session_user_oid {
            return Ok(());
        }
        self.session_user_oid = session_oid;
        self.user_oid = current;
        let env = self.refresh_env()?;
        self.rebuild_env(&env, current, session_oid)
    }

    /// Re-derive the identity fields from the transactional OID slots. The GUC stack reverts those
    /// when a transaction or savepoint ends, but `user_oid`, `session_user_oid`, `is_superuser` and
    /// the cached env are plain fields that do not revert, so unwinds call this.
    pub(crate) fn sync_identity(&mut self) -> Result<()> {
        let (session_oid, role_oid) = identity_slots(&self.guc)?;
        let current = if role_oid == 0 { session_oid } else { role_oid };
        // The identity is restored before anything that can fail.
        self.session_user_oid = session_oid;
        self.user_oid = current;
        let refreshed = self.refresh_identity_env(current, session_oid);
        if refreshed.is_err() {
            self.guc.force_value("is_superuser", "off")?;
        }
        refreshed
    }

    /// `is_superuser` and the cached env for the restored identity.
    fn refresh_identity_env(&mut self, current: Oid, session: Oid) -> Result<()> {
        // With no transaction left the cached env still shows the ended one, including catalog
        // changes a rollback discarded, so read the committed catalog instead.
        let env = if self.txn.is_some() {
            self.refresh_env()?
        } else {
            let snapshot = self.committed_catalog()?;
            let path = SearchPath::parse(&self.guc.show("search_path")?)?;
            CatalogEnv::new(snapshot, &path, current)?
                .with_temp_namespace(self.temp_namespace_oid(), &path)?
                .with_session(session, self.database_oid)
                .with_row_security(crate::guc_derive::row_security(&self.guc)?)
            .with_replica_role(crate::guc_derive::replica_role(&self.guc)?)
                .with_io_config(crate::guc_derive::io_config(&self.guc)?)
                .with_check_function_bodies(crate::guc_derive::check_function_bodies(&self.guc)?)
                .with_plpgsql_extra_checks(crate::guc_derive::plpgsql_extra_checks(&self.guc, "plpgsql.extra_errors"), crate::guc_derive::plpgsql_extra_checks(&self.guc, "plpgsql.extra_warnings"))
                .with_icu_validation_level(crate::guc_derive::icu_validation_level(&self.guc)?)
                .with_printer(std::sync::Arc::new(pgarbor_sql::printer::SqlPrinter))
                .with_record_shapes(self.record_shapes.clone())
        };
        let graph = RoleGraph::build(env.snapshot(), env.database())?;
        let is_super = graph.is_superuser(current);
        self.guc.force_value("is_superuser", on_off(is_super))?;
        self.rebuild_env(&env, current, session)
    }

    /// `SET ROLE` / `SET ROLE NONE` core (the caller ran `ensure_txn`). Membership: PG `check_role`
    /// requires `member_can_set_role(session user, role)`.
    pub(super) fn set_role_impl(&mut self, role: Option<&str>, scope: GucScope) -> Result<()> {
        let env = self.refresh_env()?;
        let graph = RoleGraph::build(env.snapshot(), env.database())?;
        let session_user = self.session_user_oid;
        let (target, text) = match role {
            None => (session_user, "none".to_string()),
            Some(name) => (settable_role(env.snapshot(), &graph, session_user, name)?, name.to_string()),
        };
        let is_super = graph.is_superuser(target);
        self.guc.set("role", &[text], scope)?;
        let role_oid = if role.is_some() { target } else { 0 };
        self.guc.set_internal("role_oid", &role_oid.to_string(), scope)?;
        self.guc.force_value("is_superuser", on_off(is_super))?;
        self.user_oid = target;
        self.rebuild_env(&env, target, session_user)
    }

    /// `RESET ROLE` core: back to the role the connection started with (a stored or startup `role` setting).
    pub(super) fn reset_role(&mut self, scope: GucScope) -> Result<()> {
        self.guc.reset_internal("role", scope)?;
        self.guc.reset_internal("role_oid", scope)?;
        self.sync_identity()
    }

    /// `SET SESSION AUTHORIZATION name | DEFAULT` core (the caller ran `ensure_txn`). PG
    /// `check_session_authorization`: the target must be the authenticated user, or the authenticated
    /// user must be a superuser. A name also sets the current role to none, and DEFAULT resets it.
    pub(super) fn set_session_auth_impl(&mut self, user: Option<&str>, scope: GucScope) -> Result<()> {
        let env = self.refresh_env()?;
        let graph = RoleGraph::build(env.snapshot(), env.database())?;
        let authenticated = self.connection_user_oid(&env)?;
        let (target, name) = match user {
            None => (authenticated, self.opts.user.clone()),
            Some(name) => (settable_session_user(env.snapshot(), &graph, authenticated, name)?, name.to_string()),
        };
        let is_super = graph.is_superuser(target);
        self.guc.set("session_authorization", &[name], scope)?;
        self.guc.set_internal("session_authorization_oid", &target.to_string(), scope)?;
        if user.is_none() {
            return self.reset_role(scope);
        }
        self.guc.set("role", &["none".to_string()], scope)?;
        self.guc.set_internal("role_oid", "0", scope)?;
        self.guc.force_value("is_superuser", on_off(is_super))?;
        self.session_user_oid = target;
        self.user_oid = target;
        self.rebuild_env(&env, target, target)
    }

    /// `SET [LOCAL] ROLE name | NONE`. Tag `SET`.
    pub(crate) fn exec_set_role(&mut self, role: Option<&str>, local: bool) -> Result<StatementResult> {
        self.ensure_txn()?;
        let scope = scope_of(local);
        self.set_role_impl(role, scope)?;
        self.warn_local_outside_block(scope);
        Ok(command("SET"))
    }

    /// `SET [LOCAL] SESSION AUTHORIZATION name | DEFAULT`. Tag `SET`.
    pub(crate) fn exec_set_session_authorization(&mut self, user: Option<&str>, local: bool) -> Result<StatementResult> {
        self.ensure_txn()?;
        let scope = scope_of(local);
        self.set_session_auth_impl(user, scope)?;
        self.warn_local_outside_block(scope);
        Ok(command("SET"))
    }
}
