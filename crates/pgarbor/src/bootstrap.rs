//! Catalog bootstrap and session connection internals (lease API-05, north-star).
//!
//! * [`bootstrap_branch`]: make `branch` a PostgreSQL-compatible database: attach a throw-away
//!   internal session (`SessionRequest::embedded(branch)`), `begin` an explicit transaction, `begin_statement`,
//!   `pgarbor_catalog::persist::bootstrap(&mut txn.kv("BOOTSTRAP"))` (idempotent: returns false when
//!   already bootstrapped), commit. New branches inherit the catalog by copy-on-write, so only the
//!   initial branch needs this.
//! * [`connect_session`]: everything between "startup packet" and "ReadyForQuery":
//!   1. resolve the branch (`engine.branches().get(&BranchRef::name(..))`; missing/deleted:
//!      3D000-class error with PG-like wording `database "branch" does not exist`? no: use
//!      the branches error unchanged `branch "x" does not exist`);
//!   2. read the catalog of the branch head WITHOUT a session: `engine.branch_head(&id, 5)?` then
//!      `db.catalog_cache.snapshot(&head)`; if the branch is not bootstrapped and the engine is
//!      writable, `bootstrap_branch` first;
//!   3. role: `snapshot.role_by_name(user)` - missing: FATAL 28000 `role "x" does not exist`; not
//!      `can_login`: FATAL 28000 `role "x" is not permitted to log in`; `valid_until` in the past: FATAL
//!      28000 `role "x" password has expired`? (only when a password was used; skip in trust mode);
//!   4. database: `snapshot.database_by_name(name)` - missing: FATAL 3D000 `database "x" does not exist`;
//!      oid != 5: 0A000 (core amendment 02); `allow_conn == false`: FATAL 55000 `database "x" is not
//!      currently accepting connections`, for superusers too; no CONNECT privilege: FATAL 42501;
//!   5. `engine.attach_session(&SessionRequest{branch, database_oid: 5, database_name, user,
//!      application_name, client_addr, client_port, cancel_key_len})`; 53300 FATAL when full;
//!   6. `NotifyHub::register(pid, (branch, database), None)`; GUC table `GucTable::new(role.superuser)`;
//!      stored settings (`name=value` entries of every role, the database, the role, and the role in the
//!      database), then startup assignments (`GucSource::Client`): `application_name`, then each
//!      `startup_gucs` entry in order (errors fail the connection with the SET error as FATAL), then
//!      `session_authorization = user`, `is_superuser = on/off` via `force_value`;
//!   7. PRNG seed from `pgarbor_core::session::random_bytes(8)`;
//!   8. build the `Session` (block `Idle`, no txn, empty stores, `env: None`).
//! * [`lookup_role_auth`]: the catalog `Role` -> `RoleAuth` (`password` field = verifier).
//! * [`Session::ensure_bootstrapped`]: inside a running transaction, bootstrap if
//!   `persist::is_bootstrapped(&kv)` is false and the transaction is writable (used by `refresh_env` for
//!   branches created before bootstrap).
use std::cell::{Cell, RefCell};

use pgarbor_branches::{BranchRef, POSTGRES_DATABASE_OID};
use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::search_path::temp_namespace_oid;
use pgarbor_catalog::{persist, CatalogSnapshot};
use pgarbor_catalog::{Database as CatDatabase, Role as CatRole};
use pgarbor_common::{BranchId, Oid, PgError, Result, Severity, SqlState};
use pgarbor_core::session::random_bytes;
use pgarbor_core::{SessionHandle, SessionRequest, TxnKind, TxnOptions};
use pgarbor_core::txn::DatabaseSource;
use pgarbor_exec::context::{GucAccess, ParameterRights};
use pgarbor_exec::ddl_objects::{pristine_database, TEMPLATE1_DATABASE};
use pgarbor_types::text::encoding::name_of;

use crate::database::Database;
use crate::guc::{GucSource, GucTable};
use crate::notify::ListenState;
use crate::portal::PortalStore;
use crate::prepared::PreparedStore;
use crate::session::Session;
use crate::session_utility::{settable_role, settable_session_user};
use crate::txn_block::BlockState;
use crate::types::{RoleAuth, SessionOptions};

/// Bootstrap the catalog of `branch` (module docs). Returns true if it did work.
pub(crate) fn bootstrap_branch(db: &Database, branch: &BranchRef) -> Result<bool> {
    let engine = &db.inner.engine;
    // Throw-away internal session; a missing or deleted branch fails here with the branches error.
    let handle = engine.attach_session(&SessionRequest { branch: branch.clone(), ..SessionRequest::embedded("") })?;
    let mut txn = engine.begin(&handle, &TxnOptions { kind: TxnKind::Explicit, ..TxnOptions::default() })?;
    txn.begin_statement()?;
    let created = persist::bootstrap(&mut txn.kv("BOOTSTRAP"))?;
    txn.commit()?;
    Ok(created)
}

/// Give `branch` an empty `template1`, which another connection may be doing at the same time.
fn create_template1(db: &Database, branch: &BranchRef) -> Result<()> {
    let engine = &db.inner.engine;
    let handle = engine.attach_session(&SessionRequest { branch: branch.clone(), ..SessionRequest::embedded("") })?;
    let mut txn = engine.begin(&handle, &TxnOptions { kind: TxnKind::Explicit, ..TxnOptions::default() })?;
    txn.begin_statement()?;
    let source = DatabaseSource::Fresh(pristine_database(TEMPLATE1_DATABASE)?);
    let made = txn.create_database(TEMPLATE1_DATABASE, source).and_then(|()| txn.commit().map(|_| ()));
    match made {
        Err(e) if engine.branch_head(&engine.branches().get(branch)?.id, TEMPLATE1_DATABASE).is_err() => Err(e),
        _ => Ok(()),
    }
}

/// Build a connected session (module docs).
pub(crate) fn connect_session(db: &Database, branch: &BranchRef, opts: SessionOptions) -> Result<Session> {
    connect_client(db, branch, opts, None)
}

pub(crate) fn connect_client(
    db: &Database,
    branch: &BranchRef,
    opts: SessionOptions,
    tls: Option<pgarbor_common::serverstats::TlsStats>,
) -> Result<Session> {
    let (mut session, _branch_id, db_snapshot) = attach(db, branch, opts, Login::Client, tls)?;
    crate::rebuild_keys::rebuild_old_keys(db, &session).map_err(fatal)?;
    if db_snapshot.event_triggers().any(|t| t.event == "login") {
        session.run_login_triggers_in(&db_snapshot).map_err(fatal)?;
    }
    Ok(session)
}

/// A session serving a statement of an already connected one (`pgarbor_table_at`): the role needs
/// no LOGIN and no connection slot.
pub(crate) fn connect_internal(db: &Database, branch: &BranchRef, opts: SessionOptions, expected_role: Oid) -> Result<Session> {
    attach(db, branch, opts, Login::Named(expected_role), None).map(|(s, _, _)| s)
}

/// A session for the engine's own work (`apply_branch`) as the role with this OID, whatever the
/// branch has renamed it to; `opts.user` is ignored. Like [`connect_internal`] otherwise.
pub(crate) fn connect_internal_as(db: &Database, branch: &BranchRef, opts: SessionOptions, role: Oid) -> Result<Session> {
    attach(db, branch, opts, Login::Oid(role), None).map(|(s, _, _)| s)
}

/// The session of an autovacuum worker on a database of a branch.
pub(crate) fn connect_autovacuum(db: &Database, branch: &BranchRef, opts: SessionOptions) -> Result<Session> {
    attach(db, branch, opts, Login::Autovacuum, None).map(|(s, _, _)| s)
}

/// Who [`attach`] connects as.
enum Login {
    /// A client logging in as `opts.user`.
    Client,
    /// An internal session as `opts.user`, which must still be the role with this OID.
    Named(Oid),
    /// An internal session as the role with this OID.
    Oid(Oid),
    /// An autovacuum worker, which runs as the bootstrap superuser.
    Autovacuum,
}

fn attach(
    db: &Database,
    branch: &BranchRef,
    mut opts: SessionOptions,
    login: Login,
    tls: Option<pgarbor_common::serverstats::TlsStats>,
) -> Result<(Session, BranchId, CatalogSnapshot)> {
    let internal = !matches!(login, Login::Client);
    if internal {
        // It acts as the role it names, whatever `role` setting is stored for that role or the database.
        opts.startup_gucs.push(("role".to_string(), "none".to_string()));
    }
    let engine = &db.inner.engine;
    // 1 and 2: branch resolution and catalog snapshot (bootstrapping a writable, fresh branch).
    let (branch_id, snapshot) = read_catalog_of(db, branch, POSTGRES_DATABASE_OID)?;

    // 3: role.
    let fixed = match login {
        Login::Oid(oid) => Some(oid),
        Login::Autovacuum => Some(pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER),
        _ => None,
    };
    if let Some(oid) = fixed {
        let role = snapshot.role(oid);
        opts.user = role.ok_or_else(|| PgError::internal(format!("role {oid} is missing on branch \"{branch}\"")))?.name.clone();
    }
    let resolved = snapshot.role_by_name(&opts.user);
    if matches!(login, Login::Named(expected) if resolved.is_none_or(|r| r.oid != expected)) {
        return Err(PgError::new(
            SqlState::INSUFFICIENT_PRIVILEGE,
            format!("role \"{}\" does not exist on branch \"{branch}\"", opts.user),
        ));
    }
    let role: CatRole = match resolved {
        Some(r) => r.clone(),
        None => {
            return Err(fatal_err(
                SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
                format!("role \"{}\" does not exist", opts.user),
            ))
        }
    };
    if !internal && !role.can_login {
        return Err(fatal_err(
            SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
            format!("role \"{}\" is not permitted to log in", opts.user),
        ));
    }

    // 4: database.
    let database: CatDatabase = match snapshot.database_by_name(&opts.database) {
        Some(d) => d.clone(),
        None => {
            return Err(fatal_err(
                SqlState::INVALID_CATALOG_NAME,
                format!("database \"{}\" does not exist", opts.database),
            ))
        }
    };
    // Of the compiled-in templates only template1 takes connections: its tree is made by the first.
    if database.oid == TEMPLATE1_DATABASE && !engine.is_read_only() && engine.branch_head(&branch_id, database.oid).is_err() {
        create_template1(db, &BranchRef::id(branch_id)).map_err(fatal)?;
    }
    if database.oid != POSTGRES_DATABASE_OID
        && database.oid < pgarbor_common::FIRST_NORMAL_OID
        && engine.branch_head(&branch_id, database.oid).is_err()
    {
        return Err(fatal_err(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("database \"{}\" is not supported: connecting to a built-in template database", database.name),
        ));
    }
    // PG InitPostgres: a database that does not allow connections refuses everyone, superusers
    // included. Only background processes override this (`override_allow_connections`).
    if !database.allow_conn && !internal {
        return Err(fatal_err(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("database \"{}\" is not currently accepting connections", database.name),
        ));
    }
    // PG InitPostgres: CONNECT on the database, which superusers and background processes skip.
    if !internal && !role.superuser {
        pgarbor_catalog::ddl::schema::check_database_connect(&snapshot, database.oid, role.oid).map_err(fatal)?;
    }

    // Connection limits (PG counts existing backends; superusers are exempt).
    // PGArbor: a branch is its own server here, so only its sessions count.
    if !internal && !role.superuser && (role.conn_limit >= 0 || database.conn_limit >= 0) {
        let mut open_sessions = engine.sessions().on_branch(&branch_id, None);
        open_sessions.retain(|s| !s.internal);
        if role.conn_limit >= 0 {
            let open = open_sessions.iter().filter(|s| s.user == role.name).count();
            if open as i64 >= i64::from(role.conn_limit) {
                return Err(fatal_err(
                    SqlState::TOO_MANY_CONNECTIONS,
                    format!("too many connections for role \"{}\"", role.name),
                ));
            }
        }
        if database.conn_limit >= 0 {
            let open = open_sessions.iter().filter(|s| s.database_oid == database.oid).count();
            if open as i64 >= i64::from(database.conn_limit) {
                return Err(fatal_err(
                    SqlState::TOO_MANY_CONNECTIONS,
                    format!("too many connections for database \"{}\"", database.name),
                ));
            }
        }
    }

    let db_snapshot = if database.oid == POSTGRES_DATABASE_OID {
        snapshot.clone()
    } else {
        read_catalog_of(db, &BranchRef::id(branch_id), database.oid).map_err(fatal)?.1
    };

    // 5: register the backend with the engine (53300 when full).
    let request = SessionRequest {
        branch: BranchRef::id(branch_id),
        database_oid: database.oid,
        database_name: database.name.clone(),
        user: opts.user.clone(),
        authenticated_role: role.oid,
        application_name: opts.application_name.clone(),
        client_addr: opts.client_addr.clone(),
        client_port: opts.client_port,
        server_addr: opts.server_addr.clone(),
        server_port: opts.server_port,
        tls,
        cancel_key_len: opts.cancel_key_len,
        internal,
        autovacuum: matches!(login, Login::Autovacuum),
    };
    // Numbers whose temporary objects a dead process left, when they cannot be dropped at once.
    let mut avoid = Vec::new();
    loop {
        let handle = engine.attach_session_avoiding(&request, &avoid).map_err(fatal)?;

        if let (false, Some(autovacuum)) = (internal, &db.autovacuum) {
            autovacuum.start(db);
        }

        // 6: notification mailbox; undone if the rest of the connection setup fails.
        let pid = handle.id().0;
        db.inner.notify.register(pid, (branch_id, database.oid), None);
        let number = handle.shared().number;
        let built = build_session(db, handle, opts.clone(), &snapshot, &role, &database).and_then(|mut session| {
            // PG leaves them for the first temporary object; here the session would see them. It
            // waits for a schema change only when no other number is free.
            let removed = if db_snapshot.namespace(temp_namespace_oid(number)).is_some() {
                session.remove_temp_objects_in(&db_snapshot, avoid.contains(&number))?
            } else {
                true
            };
            Ok((session, removed))
        });
        match built {
            Ok((session, true)) => return Ok((session, branch_id, db_snapshot)),
            Ok((mut session, false)) => {
                let catalog = session.committed_catalog().map_err(fatal)?;
                let limit = i32::try_from(engine.options().max_sessions).unwrap_or(i32::MAX);
                let left = |n: &i32| catalog.namespace(temp_namespace_oid(*n)).is_some();
                avoid = (0..limit).filter(left).chain([number]).collect();
                // Closing must not wait for the lock either: the objects are not this session's.
                session.abandon();
                db.inner.notify.unregister(pid);
            }
            Err(e) => {
                db.inner.notify.unregister(pid);
                return Err(e);
            }
        }
    }
}

/// Startup assignments, PRNG seed and the `Session` value (steps 6-8 of the module docs).
fn build_session(
    db: &Database,
    handle: SessionHandle,
    opts: SessionOptions,
    snapshot: &CatalogSnapshot,
    role: &CatRole,
    database: &CatDatabase,
) -> Result<Session> {
    let guc = GucTable::new(role.superuser);
    let prepared = db.inner.opts.max_prepared_transactions;
    if prepared != 0 {
        guc.set_connection_value("max_prepared_transactions", &prepared.to_string(), GucSource::ConfigurationFile).map_err(fatal)?;
    }
    guc.set_parameter_rights(ParameterRights::of_role(snapshot, database.oid, role.oid).map_err(fatal)?);
    let collation = database.collation_version_warning().map_err(fatal)?;
    let server_settings = db.inner.server.current();
    if !server_settings.entries.is_empty() {
        guc.reload_file_settings(&[], &server_settings.entries).map_err(fatal)?;
    }
    for (name, value) in &db.inner.opts.settings {
        guc.apply_command_line(name, value).map_err(fatal)?;
    }
    let mut notices = apply_startup_gucs(&guc, &opts, snapshot, role, database).map_err(fatal)?;
    notices.splice(0..0, collation);
    let user_oid = apply_login_role(&guc, snapshot, role, database).map_err(fatal)?;
    let sync_commit_str = guc.show("synchronous_commit").map_err(fatal)?;
    let sync_commit = pgarbor_core::durability::SynchronousCommit::parse(&sync_commit_str).map_err(fatal)?;
    db.inner.engine.set_session_synchronous_commit(handle.id(), sync_commit);
    let commit_delay = crate::guc_derive::int_setting(&guc, "commit_delay").unwrap_or(0).clamp(0, 100_000) as u32;
    let commit_siblings = crate::guc_derive::int_setting(&guc, "commit_siblings").unwrap_or(5).clamp(0, 1_000) as u32;
    db.inner.engine.set_session_commit_tuning(
        handle.id(),
        pgarbor_core::group_commit::CommitTuning { delay_us: commit_delay, siblings: commit_siblings },
    );
    handle.shared().interrupts.set_lock_wait_logger(Some(db.lock_wait_logger()));
    handle.shared().interrupts.set_log_lock_waits(crate::guc_derive::log_lock_waits(&guc).unwrap_or(false));
    handle.shared().interrupts.set_log_lock_failures(guc.show("log_lock_failures").ok().and_then(|v| crate::guc_value::parse_bool(&v).ok().flatten()).unwrap_or(false));
    let seed = rng_seed()?;
    let session = Session {
        kept_members: Default::default(),
        db: db.clone(),
        handle,
        opts,
        user_oid,
        session_user_oid: role.oid,
        database_oid: database.oid,
        txn: None,
        block: BlockState::Idle,
        guc,
        server_settings,
        env: None,
        record_shapes: Default::default(),
        reads_role_oids: false,
        prepared: PreparedStore::default(),
        portals: PortalStore::default(),
        declaring: None,
        rule_results: None,
        rng: Cell::new(pgarbor_types::prng::seeded(seed)),
        log_rng: Cell::new(seed ^ 0x9e37_79b9_7f4a_7c15),
        stmt_log_cache: Cell::new((0, crate::stmt_log::StmtLogConfig::default())),
        txn_sampled: Cell::new(false),
        pending_notices: notices,
        listen: RefCell::new(ListenState::default()),
        signatures: RefCell::default(),
        error_since_sync: false,
        pipelining: false,
        closed: false,
        copy_channel: None,
        row_sink: None,
        rows_left: false,
        notice_sink: None,
        deferred: Default::default(),
        mid_statement_commit: false,
        notices_sent: 0,
        copied: false,
    };
    Ok(session)
}

/// A `role` given by startup options or stored settings takes effect like `SET ROLE`, and is what RESET ROLE
/// returns to. `apply_startup_gucs` checked it. Returns the current user.
fn apply_login_role(guc: &GucTable, snapshot: &CatalogSnapshot, role: &CatRole, database: &CatDatabase) -> Result<Oid> {
    let wanted = guc.show("role")?;
    if wanted == "none" {
        return Ok(role.oid);
    }
    let graph = RoleGraph::build(snapshot, database.oid)?;
    let target = settable_role(snapshot, &graph, role.oid, &wanted)?;
    guc.set_connection_value("role_oid", &target.to_string(), GucSource::Override)?;
    guc.force_value("is_superuser", if graph.is_superuser(target) { "on" } else { "off" })?;
    Ok(target)
}

/// Startup GUC assignments from lowest to highest priority: stored settings (PG `process_settings`: every role,
/// the database, the role, the role in the database), `application_name`, `startup_gucs`, then
/// `session_authorization` and `is_superuser` forced from the validated role. A stored setting that
/// cannot be applied is skipped with a WARNING notice (returned), never a failed connection.
fn apply_startup_gucs(
    guc: &GucTable,
    opts: &SessionOptions,
    snapshot: &CatalogSnapshot,
    role: &CatRole,
    database: &CatDatabase,
) -> Result<Vec<PgError>> {
    let mut role_graph: Option<RoleGraph> = None;
    // The user who connected outranks a stored or requested `session_authorization`, which is only checked.
    let mut check = |name: &str, value: &str| -> Result<()> {
        if name.eq_ignore_ascii_case("session_authorization") {
            let graph = match &role_graph {
                Some(g) => g,
                None => role_graph.insert(RoleGraph::build(snapshot, database.oid)?),
            };
            settable_session_user(snapshot, graph, role.oid, value)?;
        } else if name.eq_ignore_ascii_case("role") && value != "none" {
            let graph = match &role_graph {
                Some(g) => g,
                None => role_graph.insert(RoleGraph::build(snapshot, database.oid)?),
            };
            settable_role(snapshot, graph, role.oid, value)?;
        }
        Ok(())
    };
    let mut global_settings = Vec::new();
    let mut db_user_settings = Vec::new();
    for s in snapshot.role_settings() {
        if s.role == 0 && s.database == 0 {
            global_settings.extend(s.config.iter().map(|e| (e, s.superuser_config.contains(e))));
        } else if s.role == role.oid && s.database == database.oid {
            db_user_settings.extend(s.config.iter().map(|e| (e, s.superuser_config.contains(e))));
        }
    }
    let levels = [
        (GucSource::Global, global_settings),
        (GucSource::Database, database.config.iter().map(|e| (e, database.superuser_config.contains(e))).collect()),
        (GucSource::User, role.config.iter().map(|e| (e, role.superuser_config.contains(e))).collect()),
        (GucSource::DatabaseUser, db_user_settings),
    ];
    let encoding = name_of(database.encoding);
    guc.set_connection_value("server_encoding", encoding, GucSource::Override)?;
    if opts.converts_text {
        guc.set_connection_value("client_encoding", encoding, GucSource::Default)?;
    }
    // Server-start settings are the weakest of these (PG `PGC_S_ARGV`): what ALTER ROLE and ALTER
    // DATABASE store overrides them, and RESET returns to whichever is left on top.
    for (name, value) in &opts.command_line_gucs {
        guc.apply_command_line(name, value)?;
    }
    let mut warnings = Vec::new();
    for (source, entries) in levels {
        let mut of_level = Vec::new();
        for (entry, authorized) in entries {
            let (name, value) = split_setting(entry)?;
            match check(name, value) {
                Ok(()) => of_level.extend(guc.apply_stored(name, value, source, authorized)),
                Err(e) => of_level.push(e.with_severity(Severity::Warning)),
            }
        }
        // PG reads the strongest level first, so its warnings come first.
        warnings.splice(0..0, of_level);
    }
    // What the client asked for outranks the stored settings (PG `GucSource` order), so it goes on
    // top and becomes the value RESET returns to.
    if !opts.application_name.is_empty() {
        guc.apply_startup("application_name", &opts.application_name, GucSource::Client)?;
    }
    for (name, value) in &opts.startup_gucs {
        check(name, value)?;
        guc.apply_startup(name, value, GucSource::Client)?;
    }
    guc.set_connection_value("session_authorization", &opts.user, GucSource::Override)?;
    guc.set_connection_value("session_authorization_oid", &role.oid.to_string(), GucSource::Override)?;
    guc.force_value("is_superuser", if role.superuser { "on" } else { "off" })?;
    Ok(warnings)
}

/// Split a stored `name=value` setting at the first `=`.
fn split_setting(entry: &str) -> Result<(&str, &str)> {
    match entry.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name, value)),
        _ => Err(PgError::corruption(format!("malformed stored setting \"{entry}\""))),
    }
}

/// Seed for the session PRNG from OS-seeded bytes; never zero.
fn rng_seed() -> Result<u64> {
    let bytes = random_bytes(8)?;
    let mut seed: u64 = 0;
    for (i, b) in bytes.iter().take(8).enumerate() {
        seed |= u64::from(*b) << (8 * i);
    }
    Ok(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
}

fn fatal(e: PgError) -> PgError {
    e.with_severity(Severity::Fatal)
}

fn fatal_err(code: SqlState, message: String) -> PgError {
    PgError::new(code, message).with_severity(Severity::Fatal)
}

/// Resolve `branch` and return its id with the catalog snapshot of its head. A branch whose catalog is
/// not bootstrapped is bootstrapped first when the engine is writable; read-only engines fail with
/// XX001 `database is not initialized`.
pub(crate) fn read_catalog(db: &Database, branch: &str) -> Result<(BranchId, CatalogSnapshot)> {
    read_catalog_in(db, branch, POSTGRES_DATABASE_OID)
}

pub(crate) fn read_catalog_in(db: &Database, branch: &str, database: Oid) -> Result<(BranchId, CatalogSnapshot)> {
    read_catalog_of(db, &BranchRef::name(branch), database)
}

pub(crate) fn read_catalog_of(db: &Database, branch: &BranchRef, database: Oid) -> Result<(BranchId, CatalogSnapshot)> {
    let engine = &db.inner.engine;
    let rec = engine.branches().get(branch)?;
    let id = rec.id;
    let head = engine.branch_head(&id, database)?;
    let snapshot = db.inner.catalog_cache.snapshot(&head)?;
    if snapshot.version() != pgarbor_catalog::CatalogVersion::ZERO || persist::is_bootstrapped(&head.tree)? {
        return Ok((id, snapshot));
    }
    if engine.is_read_only() || database != POSTGRES_DATABASE_OID {
        return Err(fatal_err(SqlState(*b"XX001"), "database is not initialized".to_string()));
    }
    bootstrap_branch(db, &BranchRef::id(id))?;
    let head = engine.branch_head(&id, database)?;
    let snapshot = db.inner.catalog_cache.snapshot(&head)?;
    Ok((id, snapshot))
}

/// Credentials lookup (module docs).
pub(crate) fn lookup_role_auth(db: &Database, branch: &BranchRef, user: &str) -> Result<Option<RoleAuth>> {
    let (_, snapshot) = read_catalog_of(db, branch, POSTGRES_DATABASE_OID)?;
    Ok(snapshot.role_by_name(user).map(|r| RoleAuth {
        name: r.name.clone(),
        oid: r.oid,
        can_login: r.can_login,
        superuser: r.superuser,
        password_verifier: r.password.clone(),
        valid_until: r.valid_until,
        conn_limit: r.conn_limit,
    }))
}

impl Session {
    /// Bootstrap the catalog inside the running transaction when needed (module docs).
    pub(crate) fn ensure_bootstrapped(&mut self) -> Result<()> {
        let txn = match self.txn.as_mut() {
            Some(t) => t,
            None => return Err(PgError::internal("catalog bootstrap requested outside a transaction")),
        };
        let bootstrapped = {
            let kv = txn.kv("BOOTSTRAP");
            persist::is_bootstrapped(&kv)?
        };
        if bootstrapped || txn.is_read_only() {
            return Ok(());
        }
        persist::bootstrap(&mut txn.kv("BOOTSTRAP"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_settings_split_on_first_equals() {
        let (name, value) = split_setting("search_path=a=b").expect("split");
        assert_eq!(name, "search_path");
        assert_eq!(value, "a=b");
        assert!(split_setting("novalue").is_err());
        assert!(split_setting("=x").is_err());
    }

    #[test]
    fn fatal_errors_have_fatal_severity() {
        let e = fatal_err(SqlState::INVALID_AUTHORIZATION_SPECIFICATION, "role \"x\" does not exist".to_string());
        assert_eq!(e.severity, Severity::Fatal);
        assert_eq!(e.sqlstate.code(), "28000");
        assert_eq!(e.message, "role \"x\" does not exist");
    }

    #[test]
    fn rng_seed_is_never_zero() {
        for _ in 0..16 {
            assert_ne!(rng_seed().expect("seed"), 0);
        }
    }

    #[test]
    fn in_memory_database_is_already_bootstrapped() {
        let db = Database::in_memory().expect("in-memory database");
        assert!(!bootstrap_branch(&db, &BranchRef::name("main")).expect("bootstrap"));
    }

    #[test]
    fn internal_attachment_checks_role_oid_in_its_catalog_snapshot() {
        let db = Database::in_memory().expect("database");
        let mut admin = connect_session(&db, &BranchRef::name("main"), SessionOptions::default()).expect("admin");
        admin.simple_query("CREATE ROLE reader").expect("create role");
        let (_, old) = read_catalog(&db, "main").expect("catalog");
        let expected = old.role_by_name("reader").expect("role").oid;
        admin.simple_query("DROP ROLE reader; CREATE ROLE reader").expect("replace role");
        let options = SessionOptions { user: "reader".into(), ..SessionOptions::default() };
        let error = match connect_internal(&db, &BranchRef::name("main"), options.clone(), expected) {
            Ok(_) => panic!("must refuse replacement role"),
            Err(error) => error,
        };
        assert_eq!(error.sqlstate.code(), "42501");
        let (_, current) = read_catalog(&db, "main").expect("catalog");
        let current = current.role_by_name("reader").expect("role").oid;
        assert_ne!(current, expected);
        assert!(connect_internal(&db, &BranchRef::name("main"), options, current).is_ok());
    }

    #[test]
    fn connect_resolves_role_and_database() {
        let db = Database::in_memory().expect("in-memory database");
        let unknown = SessionOptions { user: "x".to_string(), ..SessionOptions::default() };
        match connect_session(&db, &BranchRef::name("main"), unknown) {
            Ok(_) => panic!("unknown role must not connect"),
            Err(e) => {
                assert_eq!(e.sqlstate.code(), "28000");
                assert_eq!(e.message, "role \"x\" does not exist");
            }
        }
        let no_db = SessionOptions { database: "nope".to_string(), ..SessionOptions::default() };
        match connect_session(&db, &BranchRef::name("main"), no_db) {
            Ok(_) => panic!("unknown database must not connect"),
            Err(e) => assert_eq!(e.sqlstate.code(), "3D000"),
        }
        let named = SessionOptions { application_name: "tests".to_string(), ..SessionOptions::default() };
        let s = connect_session(&db, &BranchRef::name("main"), named).expect("connect as postgres");
        assert_eq!(s.setting("application_name").expect("show"), "tests");
    }

    #[test]
    fn conn_limit_and_lazy_role_graph_validation_preserved() {
        let db = Database::in_memory().expect("in-memory database");
        let mut admin = connect_session(&db, &BranchRef::name("main"), SessionOptions::default()).expect("admin");
        admin.simple_query("CREATE ROLE limited LOGIN CONNECTION LIMIT 1").expect("create role");
        admin.simple_query("CREATE ROLE other_role").expect("create other role");

        let opts = SessionOptions { user: "limited".into(), ..SessionOptions::default() };
        let s1 = connect_session(&db, &BranchRef::name("main"), opts.clone()).expect("first limited session");
        let err = match connect_session(&db, &BranchRef::name("main"), opts) {
            Ok(_) => panic!("second connection must be rejected"),
            Err(e) => e,
        };
        assert_eq!(err.sqlstate.code(), "53300");
        drop(s1);

        // Lazy RoleGraph still rejects unauthorized startup `role`.
        let bad_role = SessionOptions {
            user: "limited".into(),
            startup_gucs: vec![("role".into(), "other_role".into())],
            ..SessionOptions::default()
        };
        let err = match connect_session(&db, &BranchRef::name("main"), bad_role) {
            Ok(_) => panic!("unauthorized startup role must fail"),
            Err(e) => e,
        };
        assert_eq!(err.sqlstate.code(), "42501");
    }

    #[test]
    fn login_event_trigger_fires_in_non_postgres_database() {
        let db = Database::in_memory().expect("in-memory database");
        let mut admin = connect_session(&db, &BranchRef::name("main"), SessionOptions::default()).expect("admin");
        admin.simple_query("CREATE DATABASE login_evt_db").expect("create db");
        drop(admin);

        let opts = SessionOptions { database: "login_evt_db".into(), ..SessionOptions::default() };
        let mut s = connect_session(&db, &BranchRef::name("main"), opts.clone()).expect("connect login_evt_db");
        s.simple_query("CREATE TABLE login_log(who text)").expect("create table");
        s.simple_query(
            "CREATE FUNCTION on_login_trig_fn() RETURNS event_trigger AS $$ \
             BEGIN INSERT INTO login_log (who) VALUES (SESSION_USER); END; \
             $$ LANGUAGE plpgsql",
        )
        .expect("create fn");
        s.simple_query("CREATE EVENT TRIGGER on_login_trig ON login EXECUTE FUNCTION on_login_trig_fn()")
            .expect("create event trigger");
        drop(s);

        let mut s2 = connect_session(&db, &BranchRef::name("main"), opts).expect("reconnect login_evt_db");
        let out = s2.simple_query("SELECT count(*) FROM login_log").expect("count login_log");
        assert_eq!(format!("{:?}", out[0].result.rows()), "[[Int8(1)]]");
    }
}
