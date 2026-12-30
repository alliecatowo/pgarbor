//! Routine config, role/database creation, comments, GRANT/REVOKE, and REFRESH MATERIALIZED VIEW.

use std::ops::Bound;

use pgarbor_catalog::acl::{parameter_acl_name, RoleGraph};
use pgarbor_catalog::ddl::spec::{
    CreateRoleSpec, DefaultPrivilegesSpec, GrantSpec, GrantTarget, MembershipOption, MembershipSpec, SelfGrant,
};
use pgarbor_catalog::{persist, ObjectAddress};
use pgarbor_common::shared_keys::is_shared_key;
use pgarbor_common::{KvRead, MemKv, Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::txn::{DatabaseSource, WriteBatch};
use pgarbor_sql::ir::{BoundCreateDatabase, BoundParameterGrant, ConfigChange};

use crate::context::{ExecContext, ParameterRights};
use crate::ddl_driver::{run_ddl, LatestCatalog};
use crate::ddl_followup::run_followups;
use crate::error::is_catalog_retry;
use crate::result::ExecResult;

use super::ddl_command;

/// PG `check_default_text_search_config` at CREATE FUNCTION (`PGC_S_TEST`): a configuration that does not exist
/// is a NOTICE and the value is stored as written. With `check_function_bodies` on, the SET is validated for real
/// and the statement fails. `Ok(None)`: not this case, the ordinary setting check applies.
fn unknown_text_search_config(cx: &ExecContext, name: &str, values: &[String]) -> Result<Option<String>> {
    let ([value], true) = (values, name.eq_ignore_ascii_case("default_text_search_config")) else { return Ok(None) };
    if cx.se.env.ts_config_setting(value).is_ok() {
        return Ok(None);
    }
    cx.notice(
        PgError::new(SqlState::UNDEFINED_OBJECT, format!("text search configuration \"{value}\" does not exist"))
            .with_severity(Severity::Notice),
    );
    if cx.se.env.check_function_bodies() {
        cx.se.env.ts_config_setting(value)?;
    }
    Ok(Some(format!("default_text_search_config={value}")))
}

/// PG `check_role` and `check_session_authorization` for a setting that is only stored: the role may be made or
/// granted later, so a missing or forbidden one is a notice.
fn notice_unusable_role(cx: &ExecContext, entry: &str) -> Result<()> {
    let Some((name, value)) = entry.split_once('=') else { return Ok(()) };
    if let Some(missing) = cx.se.env.snapshot().missing_setting_object(name, value)? {
        cx.notice(PgError::new(SqlState::UNDEFINED_OBJECT, missing).with_severity(Severity::Notice));
        return Ok(());
    }
    if name == "temp_tablespaces" {
        let snap = cx.se.env.snapshot();
        let names = pgarbor_catalog::search_path::split_identifier_string(value).unwrap_or_default();
        for name in names.iter().filter(|n| !n.is_empty() && snap.tablespace_by_name(n).is_none()) {
            let e = format!("tablespace \"{name}\" does not exist");
            cx.notice(PgError::new(SqlState::UNDEFINED_OBJECT, e).with_severity(Severity::Notice));
        }
        return Ok(());
    }
    let session = name == "session_authorization";
    if !session && (name != "role" || value == "none") {
        return Ok(());
    }
    let snapshot = cx.se.env.snapshot();
    let (code, message) = match snapshot.role_by_name(value) {
        None => (SqlState::UNDEFINED_OBJECT, format!("role \"{value}\" does not exist")),
        Some(target) => {
            let graph = RoleGraph::build(snapshot, cx.se.env.database())?;
            let (allowed, action) = if session {
                let connected = cx.se.guc.connection_value("session_authorization");
                let user = connected.and_then(|n| snapshot.role_by_name(&n)).map_or(0, |r| r.oid);
                (target.oid == user || graph.is_superuser(user), "set session authorization")
            } else {
                (graph.can_set_role(cx.se.env.session_user(), target.oid)?, "set role")
            };
            if allowed {
                return Ok(());
            }
            (SqlState::INSUFFICIENT_PRIVILEGE, format!("permission will be denied to {action} \"{value}\""))
        }
    };
    cx.notice(PgError::new(code, message).with_severity(Severity::Notice));
    Ok(())
}

/// The `proconfig` list after applying the `SET` / `RESET` clauses, in order, to `config` (PG
/// `update_proconfig_value`).
pub(crate) fn routine_config(cx: &ExecContext, mut config: Vec<String>, changes: &[ConfigChange]) -> Result<Vec<String>> {
    fn named(entry: &str, name: &str) -> bool {
        entry.split_once('=').is_some_and(|(n, _)| n.eq_ignore_ascii_case(name))
    }
    fn put(config: &mut Vec<String>, entry: String) {
        let name = entry.split_once('=').map_or(entry.as_str(), |(n, _)| n).to_string();
        match config.iter_mut().find(|c| named(c, &name)) {
            Some(slot) => *slot = entry,
            None => config.push(entry),
        }
    }
    cx.se.guc.set_parameter_rights(ParameterRights::of(&cx.se.env)?);
    for change in changes {
        match change {
            ConfigChange::Set { name, values } => {
                let entry = match unknown_text_search_config(cx, name, values)? {
                    Some(entry) => entry,
                    None => cx.se.guc.routine_setting(name, values)?,
                };
                notice_unusable_role(cx, &entry)?;
                put(&mut config, entry);
            }
            ConfigChange::FromCurrent { name } => {
                // The current value is already in stored form, so it must not be quoted again.
                let Some(value) = cx.se.guc.get(name) else {
                    return Err(PgError::new(
                        SqlState::UNDEFINED_OBJECT,
                        format!("unrecognized configuration parameter \"{name}\""),
                    ));
                };
                let checked = cx.se.guc.routine_setting(name, std::slice::from_ref(&value))?;
                let canonical = checked.split_once('=').map_or(name.as_str(), |(n, _)| n);
                let entry = format!("{canonical}={value}");
                notice_unusable_role(cx, &entry)?;
                put(&mut config, entry);
            }
            ConfigChange::Reset { name } => config.retain(|c| !named(c, name)),
            ConfigChange::ResetAll => config.clear(),
        }
    }
    Ok(config)
}

pub fn exec_create_role(cx: &mut ExecContext, spec: &CreateRoleSpec) -> Result<ExecResult> {
    let mut spec = spec.clone();
    let role_name = spec.name.clone();
    if let Some(p) = &mut spec.password {
        *p = crate::role_password::encrypt_password_for(cx, p, &role_name)?;
    }
    let self_grant = cx.se.guc.get("createrole_self_grant").unwrap_or_default();
    let self_grant = pgarbor_catalog::search_path::split_identifier_string(&self_grant).unwrap_or_default();
    let listed = |word: &str| self_grant.iter().any(|w| w.eq_ignore_ascii_case(word));
    if listed("set") || listed("inherit") {
        spec.self_grant = Some(SelfGrant { inherit: listed("inherit"), set: listed("set") });
    }
    ddl_command(cx, "CREATE ROLE", |ddl| ddl.create_role(&spec))
}

pub fn exec_create_database(cx: &mut ExecContext, d: &BoundCreateDatabase) -> Result<ExecResult> {
    cx.txn.check_writable("CREATE DATABASE")?;
    let new = pgarbor_catalog::ddl::schema::NewDatabase {
        name: &d.name,
        owner: d.owner.as_deref(),
        template: d.template.as_deref(),
        encoding: d.encoding,
        lc_collate: d.lc_collate.as_deref(),
        lc_ctype: d.lc_ctype.as_deref(),
        locale: d.locale.as_deref(),
        is_builtin_locale: d.is_builtin_locale,
        is_icu_locale: d.is_icu_locale,
        icu_rules: d.icu_rules.as_deref(),
        locale_provider: d.locale_provider,
        collation_version: d.collation_version.as_deref(),
        connection_limit: d.connection_limit,
        is_template: d.is_template,
        allow_connections: d.allow_connections,
        tablespace: d.tablespace.as_deref(),
        strategy: d.strategy.as_deref(),
        oid: d.oid,
    };
    // Only a database that leaves the tablespace of its template can clash with relations of the template.
    let template = cx.se.env.snapshot().database_by_name(d.template.as_deref().unwrap_or("template1")).map(|t| t.oid);
    let template = match template.filter(|_| d.tablespace.is_some()) {
        Some(oid) => crate::tablespace::committed_catalog(cx, oid)?,
        None => None,
    };
    let mut made = None;
    let result = ddl_command(cx, "CREATE DATABASE", |ddl| {
        made = Some(ddl.create_database(&new, template.as_ref())?);
        Ok(())
    })?;
    let (oid, template) = made.ok_or_else(|| PgError::internal("CREATE DATABASE made no row"))?;
    let source = match template {
        Some(t) => DatabaseSource::Copy(t),
        None => DatabaseSource::Fresh(pristine_database(oid)?),
    };
    let from_template1 = d.template.as_deref().unwrap_or("template1") == "template1"
        && matches!(source, DatabaseSource::Fresh(_))
        && cx.txn.committed_database(TEMPLATE1_DATABASE)?.is_some();
    let source = if from_template1 { DatabaseSource::Copy(TEMPLATE1_DATABASE) } else { source };
    cx.txn.create_database(oid, source)?;
    Ok(result)
}

/// `template1`, the one built-in database that takes connections. It has no tree until the first one
/// (`pgarbor` makes it then), and from then on new databases are copies of it.
pub const TEMPLATE1_DATABASE: Oid = 1;

/// The local entries of a freshly bootstrapped database (shared catalog rows live elsewhere).
pub fn pristine_database(oid: Oid) -> Result<WriteBatch> {
    let mut kv = MemKv::default();
    persist::bootstrap(&mut kv)?;
    // A stamp no DDL uses, so cached snapshots of other databases are never taken for this one.
    persist::bump_version(&mut kv, (1 << 63) | u64::from(oid))?;
    let mut entries = std::collections::BTreeMap::new();
    for item in kv.scan(Bound::Unbounded, Bound::Unbounded)? {
        let (key, value) = item?;
        if !is_shared_key(&key) {
            entries.insert(key.to_vec(), Some(value.to_vec()));
        }
    }
    Ok(WriteBatch::from_map(entries))
}

pub fn exec_comment(cx: &mut ExecContext, addr: &ObjectAddress, text: Option<&str>) -> Result<ExecResult> {
    if let Some(relation) = crate::rel_locks::owning_relation(cx.se.env.snapshot(), addr) {
        crate::rel_locks::lock_relation(cx, relation, pgarbor_core::locks::LockMode::ShareUpdateExclusive)?;
    }
    let shared_change = if matches!(
        addr.class,
        pgarbor_catalog::model::ObjClass::Role
            | pgarbor_catalog::model::ObjClass::Database
            | pgarbor_catalog::model::ObjClass::Tablespace
    ) {
        let key = pgarbor_catalog::txn::CatalogTxn::description_key_for(addr);
        let existed = key.as_ref().is_some_and(|k| cx.se.env.snapshot().description(k).is_some());
        let clearing = text.is_none_or(str::is_empty);
        match (existed, clearing) {
            (false, false) => Some([1i64, 0, 0]),
            (true, false) => Some([0, 1, 0]),
            (true, true) => Some([0, 0, 1]),
            (false, true) => None,
        }
    } else {
        None
    };
    let out = ddl_command(cx, "COMMENT", |ddl| ddl.comment_on(addr, text))?;
    if let Some([ins, upd, del]) = shared_change {
        let (_, subxact) = cx.txn.writer_id();
        if let Some(stats) = cx.txn.stats() {
            stats.changed(subxact, pgarbor_catalog::builtin::relid::PG_SHDESCRIPTION, ins, upd, del);
        }
    }
    Ok(out)
}

/// PG `ExecGrant_Relation`: when a target relation vanished from `pg_class` while GRANT/REVOKE
/// waited, report `cache lookup failed for relation <oid>` instead of retrying into 42P01.
fn grant_lost_wait(cx: &ExecContext, targets: &[Oid], err: PgError) -> PgError {
    if !is_catalog_retry(&err) || targets.is_empty() {
        return err;
    }
    let latest = match pgarbor_catalog::persist::load_data(&LatestCatalog { txn: &*cx.txn }) {
        Ok(data) => data,
        Err(e) => return e,
    };
    let seen = cx.se.env.snapshot().data();
    for &oid in targets {
        let existed =
            seen.relations.contains_key(&oid) || seen.sequences.contains_key(&oid) || seen.indexes.contains_key(&oid);
        let exists = latest.relations.contains_key(&oid)
            || latest.sequences.contains_key(&oid)
            || latest.indexes.contains_key(&oid);
        if existed && !exists {
            return pgarbor_catalog::errors::cache_lookup_failed("relation", oid);
        }
    }
    err
}

pub fn exec_grant(cx: &mut ExecContext, specs: &[GrantSpec], revoke: bool) -> Result<ExecResult> {
    let tag = if revoke { "REVOKE" } else { "GRANT" };
    let targets: Vec<Oid> = specs
        .iter()
        .filter_map(|spec| match &spec.target {
            pgarbor_catalog::ddl::spec::GrantTarget::Object(address)
                if address.class == pgarbor_catalog::model::ObjClass::Relation =>
            {
                Some(address.oid)
            }
            _ => None,
        })
        .collect();
    for &oid in &targets {
        crate::rel_locks::lock_relation(cx, oid, pgarbor_core::locks::LockMode::AccessShare)
            .map_err(|e| grant_lost_wait(cx, &targets, e))?;
    }
    ddl_command(cx, tag, |ddl| {
        for spec in specs {
            ddl.grant_object_privileges(spec, revoke)?;
        }
        Ok(())
    })
    .map_err(|e| grant_lost_wait(cx, &targets, e))
}

/// `GRANT` / `REVOKE .. ON PARAMETER ..`. Every name of a GRANT is checked before the roles and privileges;
/// a REVOKE ignores parameters without privileges, known or not.
pub fn exec_parameter_grant(cx: &mut ExecContext, grant: &BoundParameterGrant) -> Result<ExecResult> {
    let mut names = Vec::with_capacity(grant.parameters.len());
    for parameter in &grant.parameters {
        let name = parameter_acl_name(parameter);
        if !grant.revoke && cx.se.env.snapshot().parameter_acl(&name).is_none() {
            cx.se.guc.check_parameter_name(parameter)?;
        }
        names.push(name);
    }
    let spec = grant.spec.clone()?;
    ddl_command(cx, if grant.revoke { "REVOKE" } else { "GRANT" }, |ddl| {
        for name in names {
            let target = GrantTarget::Parameter(name);
            ddl.grant_object_privileges(&GrantSpec { target, ..spec.clone() }, grant.revoke)?;
        }
        Ok(())
    })
}

pub fn exec_alter_default_privileges(cx: &mut ExecContext, spec: &DefaultPrivilegesSpec) -> Result<ExecResult> {
    ddl_command(cx, "ALTER DEFAULT PRIVILEGES", |ddl| ddl.alter_default_privileges(spec))
}

pub fn exec_grant_role(cx: &mut ExecContext, specs: &[MembershipSpec]) -> Result<ExecResult> {
    ddl_command(cx, "GRANT ROLE", |ddl| {
        for spec in specs {
            ddl.grant_role(spec)?;
        }
        Ok(())
    })
}

pub fn exec_revoke_role(cx: &mut ExecContext, specs: &[MembershipSpec], option: Option<MembershipOption>, cascade: bool) -> Result<ExecResult> {
    ddl_command(cx, "REVOKE ROLE", |ddl| {
        for spec in specs {
            ddl.revoke_role(spec, option, cascade)?;
        }
        Ok(())
    })
}

/// The locks `REFRESH MATERIALIZED VIEW` holds. PG `RefreshMatViewByOid` takes EXCLUSIVE when
/// CONCURRENTLY (readers continue; the difference is then applied as DML) and ACCESS EXCLUSIVE
/// otherwise, where the heap swap and index rebuild add EXCLUSIVE and SHARE.
fn lock_for_refresh(cx: &mut ExecContext, view: Oid, with_data: bool, concurrently: bool) -> Result<()> {
    use pgarbor_core::locks::LockMode::{AccessExclusive, AccessShare, Exclusive, RowExclusive, Share};
    let indexed = !cx.se.env.snapshot().indexes_of(view).is_empty();
    let modes: &[_] = match (concurrently, with_data && indexed) {
        (true, _) => &[Exclusive, AccessShare, RowExclusive],
        (false, true) => &[AccessExclusive, Exclusive, Share],
        (false, false) => &[AccessExclusive, Exclusive],
    };
    for &mode in modes {
        crate::rel_locks::lock_relation(cx, view, mode)?;
    }
    Ok(())
}

pub fn exec_refresh_matview(cx: &mut ExecContext, view: Oid, with_data: bool, concurrently: bool) -> Result<ExecResult> {
    // MAINTAIN, not ownership, permits a refresh; it is asked for before the lock.
    crate::perm::require_relation_privilege(&cx.se, view, pgarbor_catalog::model::acl_mode::MAINTAIN, &[])?;
    // The new contents are computed with the snapshot taken before any lock wait.
    cx.txn.pin_snapshot();
    lock_for_refresh(cx, view, with_data, concurrently)?;
    // The query's tables too, before the catalog lock that the refresh takes.
    let env = cx.se.env.clone();
    if let Some(query) = env.snapshot().relation(view).and_then(|r| r.view.as_ref()).map(|v| &v.query) {
        crate::rel_locks::lock_queried(cx, &query.depends_on, true)?;
    }
    crate::after::check_not_in_use(cx, cx.se.env.snapshot(), view, "REFRESH MATERIALIZED VIEW")?;
    let folded_usable = if concurrently {
        let owner = env.snapshot().relation(view).map_or_else(|| env.current_user(), |r| r.owner);
        crate::ctas::with_restricted_search_path(cx, owner, true, |cx| {
            crate::ctas::has_usable_matview_index(cx, view)
        })
        .unwrap_or(false)
    } else {
        false
    };
    let (_, outcome) = run_ddl(cx, |ddl| {
        if concurrently {
            // PG (`ExecRefreshMatView`): not-populated is checked first, then the option conflict (42601),
            // then the unique-index requirement (inside `check_refresh_concurrently`).
            if !with_data {
                let snap = ddl.snapshot()?;
                let populated = snap.relation(view).and_then(|r| r.view.as_ref()).map(|v| v.populated).unwrap_or(false);
                if populated {
                    return Err(PgError::new(
                        SqlState::SYNTAX_ERROR,
                        "CONCURRENTLY and WITH NO DATA options cannot be used together",
                    ));
                }
            }
            ddl.check_refresh_concurrently_with(view, |ix| {
                pgarbor_catalog::ddl::view::is_usable_unique_index(ix)
                    || (folded_usable
                        && ix.unique
                        && ix.immediate
                        && ix.valid
                        && !ix.keys.is_empty()
                        && ix.keys.iter().all(|k| matches!(k.column, Some(a) if a > 0)))
            })?;
        }
        ddl.refresh_matview(view, with_data)
    })?;
    let mut built = Vec::new();
    for follow_up in &outcome.follow_ups {
        match follow_up {
            pgarbor_catalog::FollowUp::PopulateMatView { relation } if concurrently => {
                crate::ctas::populate_matview_concurrently(cx, *relation)?;
            }
            pgarbor_catalog::FollowUp::PopulateMatView { relation } => {
                built = crate::ctas::refresh_matview_data(cx, *relation)?;
            }
            other => run_followups(cx, std::slice::from_ref(other), None, &[])?,
        }
    }
    cx.txn.unpin_snapshot();
    // CONCURRENTLY changes rows in place; the plain form swaps in new storage (PG `refresh_by_heap_swap`,
    // also WITH NO DATA), so the view and its indexes get new files.
    if !concurrently {
        let mut files = vec![view];
        files.extend(cx.se.env.snapshot().indexes_of(view).iter().map(|i| i.oid));
        crate::utility::new_filenodes(cx, files)?;
        crate::analyze::sizes::record_refresh(cx, view, &built)?;
    }
    Ok(ExecResult::command("REFRESH MATERIALIZED VIEW"))
}
