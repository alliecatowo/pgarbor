//! Replication slot and walsender helpers for [`super::SessionServices`].

use pgarbor_catalog::session::{ReplicationSlotRow, StatReplicationRow};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_core::logical_changes::WalLevel;
use pgarbor_core::logical_slots::{CreateSlotOptions, DEFAULT_OUTPUT_PLUGINS};
use pgarbor_core::Engine;
use pgarbor_exec::context::CreateLogicalSlotRequest;
use pgarbor_exec::EngineServices;

use super::SessionServices;

fn check_replication_privilege(
    svc: &SessionServices<'_>,
    role_oid: Oid,
    is_superuser: bool,
    action: &str,
) -> Result<()> {
    if is_superuser {
        return Ok(());
    }
    let branch = svc.current_branch()?.unwrap_or_default();
    let (_, catalog) = crate::bootstrap::read_catalog(svc.db, &branch)?;
    if catalog.role(role_oid).is_some_and(|r| r.superuser || r.replication) {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::INSUFFICIENT_PRIVILEGE,
        format!("permission denied to {action} replication slot"),
    )
    .with_hint("Must be superuser or have REPLICATION attribute."))
}

fn server_int_guc(svc: &SessionServices<'_>, name: &str, default: i64) -> i64 {
    let entries = svc.db.inner.server.current().entries;
    let Some((_, raw)) = entries.iter().rev().find(|(k, _)| k.eq_ignore_ascii_case(name)) else {
        return default;
    };
    let Some(def) = crate::guc_def::find_def(name) else {
        return default;
    };
    crate::guc_value::parse_int(def, raw).unwrap_or(default)
}

fn max_slot_wal_keep_size_bytes(svc: &SessionServices<'_>) -> i64 {
    let mb = server_int_guc(svc, "max_slot_wal_keep_size", -1);
    if mb < 0 { -1 } else { mb.saturating_mul(1024 * 1024) }
}

fn max_replication_slots_limit(svc: &SessionServices<'_>) -> usize {
    server_int_guc(svc, "max_replication_slots", 10).max(0) as usize
}

fn idle_replication_slot_timeout_secs(svc: &SessionServices<'_>) -> u64 {
    server_int_guc(svc, "idle_replication_slot_timeout", 0).max(0) as u64
}

fn max_wal_senders_limit(svc: &SessionServices<'_>) -> usize {
    server_int_guc(svc, "max_wal_senders", 10).max(0) as usize
}

fn wal_keep_size_bytes(svc: &SessionServices<'_>) -> u64 {
    (server_int_guc(svc, "wal_keep_size", 0).max(0) as u64).saturating_mul(1024 * 1024)
}

fn logical_decoding_work_mem_bytes(svc: &SessionServices<'_>) -> usize {
    (server_int_guc(svc, "logical_decoding_work_mem", 65_536).max(64) as usize).saturating_mul(1024)
}

pub(super) fn replication_slots(svc: &SessionServices<'_>) -> Result<Vec<ReplicationSlotRow>> {
    let engine: &Engine = svc.db.engine();
    let now_ms = pgarbor_common::time::SystemTime::now()
        .duration_since(pgarbor_common::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let _ = engine
        .logical_slots()
        .invalidate_idle_slots(now_ms, idle_replication_slot_timeout_secs(svc));
    let _keep_floor = wal_keep_size_bytes(svc);
    let _work_mem = logical_decoding_work_mem_bytes(svc);
    let raw_slots = engine.logical_slots().list_slots(Some(svc.shared.branch));
    let rows = pgarbor_exec::ddl_repl::list_replication_slots(
        engine.logical_slots(),
        engine.logical_change_log(),
        max_slot_wal_keep_size_bytes(svc),
        Some(svc.shared.branch),
    );
    Ok(rows
        .into_iter()
        .map(|r| {
            let inactive_since = raw_slots
                .iter()
                .find(|s| s.name == r.slot_name)
                .and_then(|s| s.inactive_since_ms)
                .map(pgarbor_core::logical_changes::unix_ms_to_pg_us);
            ReplicationSlotRow {
                slot_name: r.slot_name,
                plugin: r.plugin,
                slot_type: r.slot_type,
                datoid: r.datoid,
                temporary: r.temporary,
                active: r.active,
                active_pid: r.active_pid,
                xmin: r.xmin,
                catalog_xmin: r.catalog_xmin,
                restart_lsn: r.restart_lsn,
                confirmed_flush_lsn: r.confirmed_flush_lsn,
                wal_status: r.wal_status,
                safe_wal_size: r.safe_wal_size,
                two_phase: r.two_phase,
                two_phase_at: None,
                inactive_since,
                conflicting: r.conflicting,
                invalidation_reason: r.invalidation_reason,
                failover: r.failover,
                synced: r.synced,
            }
        })
        .collect())
}

/// Return raw, unredacted walsender rows for this branch; `pg_stat_replication`
/// (`vrel/runtime.rs`) and `pg_stat_get_wal_senders` (`sysfuncs/session_fns.rs`) apply
/// role-based redaction using the live `current_user()` and transaction catalog snapshot.
pub(super) fn stat_replication(svc: &SessionServices<'_>) -> Result<Vec<StatReplicationRow>> {
    let _max_senders = max_wal_senders_limit(svc);
    let walsenders = svc
        .db
        .engine()
        .walsenders()
        .snapshot_for_branch(svc.shared.branch);
    Ok(walsenders
        .into_iter()
        .map(|w| StatReplicationRow {
            pid: w.pid.0,
            usesysid: w.usesysid,
            usename: w.usename,
            application_name: w.application_name,
            client_addr: w.client_addr,
            client_hostname: w.client_hostname,
            client_port: w.client_port,
            backend_start: w.backend_start,
            backend_xmin: w.backend_xmin,
            state: w.state,
            sent_lsn: w.sent_lsn,
            write_lsn: w.write_lsn,
            flush_lsn: w.flush_lsn,
            replay_lsn: w.replay_lsn,
            write_lag: w.write_lag,
            flush_lag: w.flush_lag,
            replay_lag: w.replay_lag,
            sync_priority: w.sync_priority,
            sync_state: w.sync_state,
            reply_time: w.reply_time,
        })
        .collect())
}

pub(super) fn create_logical_replication_slot(
    svc: &SessionServices<'_>,
    req: &CreateLogicalSlotRequest<'_>,
) -> Result<(String, u64)> {
    check_replication_privilege(svc, req.role_oid, req.is_superuser, "create")?;
    if req.failover {
        return Err(PgError::unimplemented(
            "REPL-FAILOVER",
            "failover logical replication slots are not supported",
        ));
    }
    let wal_level = WalLevel::parse(req.wal_level)?;
    let allowed_plugins = svc
        .db
        .inner
        .server
        .current()
        .entries
        .iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case("output_plugin_libraries"))
        .filter(|(_, v)| !v.trim().is_empty())
        .map(|(_, v)| {
            v.split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|| {
            DEFAULT_OUTPUT_PLUGINS
                .iter()
                .map(|s| (*s).to_owned())
                .collect()
        });
    let opts = CreateSlotOptions {
        name: req.name.to_owned(),
        plugin: req.plugin.to_owned(),
        temporary: req.temporary,
        two_phase: req.two_phase,
        failover: req.failover,
        export_snapshot: false,
        wal_level,
        allowed_plugins,
    };
    let engine = &svc.db.inner.engine;
    let now_ms = pgarbor_common::time::SystemTime::now()
        .duration_since(pgarbor_common::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let _ = engine
        .logical_slots()
        .invalidate_idle_slots(now_ms, idle_replication_slot_timeout_secs(svc));
    let created = engine.logical_slots().create_slot_for_session_with_limit(
        engine,
        svc.shared,
        &opts,
        engine.logical_change_log(),
        Some(std::time::Duration::from_secs(5)),
        Some(max_replication_slots_limit(svc)),
    )?;
    Ok((created.slot.name, created.consistent_point_lsn))
}

pub(super) fn drop_replication_slot(
    svc: &SessionServices<'_>,
    name: &str,
    role_oid: Oid,
    is_superuser: bool,
) -> Result<()> {
    check_replication_privilege(svc, role_oid, is_superuser, "drop")?;
    svc.db
        .engine()
        .logical_slots()
        .drop_slot_on_branch(name, Some(svc.shared.id), Some(svc.shared.branch))
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::types::SessionOptions;
    use pgarbor_core::walsender::WalsenderState;
    use pgarbor_core::SessionId;

    fn make_svc<'a>(
        db: &'a Database,
        shared: &'a std::sync::Arc<pgarbor_core::SessionShared>,
        s: &'a crate::session::Session,
    ) -> SessionServices<'a> {
        SessionServices {
            db,
            shared,
            prepared: &s.prepared,
            listen: &s.listen,
            signatures: &s.signatures,
            database_name: "postgres".to_string(),
            in_block: false,
            read_only: false,
        }
    }

    #[test]
    fn logical_slot_create_list_drop_and_guards() {
        let db = Database::in_memory().expect("in-memory database");
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("CREATE ROLE plain_user LOGIN; CREATE ROLE repl_user LOGIN REPLICATION;")
            .expect("roles");
        let shared = s.handle.shared().clone();
        let svc = make_svc(&db, &shared, &s);

        let req = CreateLogicalSlotRequest {
            name: "s1",
            plugin: "pgoutput",
            temporary: false,
            two_phase: false,
            failover: false,
            role_oid: 10,
            is_superuser: true,
            wal_level: "replica",
        };
        assert_eq!(svc.create_logical_replication_slot(&req).unwrap_err().sqlstate.code(), "55000");

        let mut failover_req = req;
        failover_req.wal_level = "logical";
        failover_req.failover = true;
        let err = svc.create_logical_replication_slot(&failover_req).unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000");

        // Case-insensitive wal_level parsed by WalLevel::parse.
        let mut ok_req = req;
        ok_req.wal_level = "LOGICAL";
        let (slot_name, _lsn) = svc.create_logical_replication_slot(&ok_req).expect("create slot");
        assert_eq!(slot_name, "s1");

        let slots = svc.replication_slots().expect("list slots");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].slot_name, "s1");
        assert_eq!(slots[0].safe_wal_size, None);

        // Non-superuser without REPLICATION is rejected.
        let plain_oid = crate::bootstrap::read_catalog(&db, "main")
            .expect("catalog")
            .1
            .role_by_name("plain_user")
            .expect("plain_user")
            .oid;
        assert_eq!(
            svc.drop_replication_slot("s1", plain_oid, false).unwrap_err().sqlstate.code(),
            "42501"
        );

        // REPLICATION role can drop.
        let repl_oid = crate::bootstrap::read_catalog(&db, "main")
            .expect("catalog")
            .1
            .role_by_name("repl_user")
            .expect("repl_user")
            .oid;
        svc.drop_replication_slot("s1", repl_oid, false).expect("drop slot");
        assert!(svc.replication_slots().expect("list slots").is_empty());
    }

    #[test]
    fn stat_replication_role_visibility() {
        let db = Database::in_memory().expect("in-memory database");
        let mut su = db.session("main", SessionOptions::default()).expect("su session");
        su.simple_query(
            "CREATE ROLE owner_u LOGIN; \
             CREATE ROLE other_u LOGIN; \
             CREATE ROLE stats_u LOGIN; \
             GRANT pg_read_all_stats TO stats_u;",
        )
        .expect("roles");
        let (_, cat) = crate::bootstrap::read_catalog(&db, "main").expect("catalog");
        let owner_oid = cat.role_by_name("owner_u").expect("owner_u").oid;
        let _guard = db.engine().walsenders().register(WalsenderState {
            pid: SessionId(999_001),
            branch: su.handle.shared().branch,
            usesysid: Some(owner_oid),
            usename: Some("owner_u".into()),
            application_name: "sub1".into(),
            client_addr: Some("10.0.0.2".into()),
            client_hostname: Some("replica".into()),
            client_port: Some(5432),
            backend_start: 100,
            backend_xmin: Some(7),
            state: "streaming".into(),
            sent_lsn: Some(10),
            write_lsn: Some(9),
            flush_lsn: Some(8),
            replay_lsn: Some(7),
            write_lag: Some(1),
            flush_lag: Some(2),
            replay_lag: Some(3),
            sync_priority: 1,
            sync_state: "sync".into(),
            reply_time: Some(200),
        });

        // Raw service returns unredacted rows regardless of authenticated_role.
        {
            let mut opts = SessionOptions::default();
            opts.user = "other_u".to_string();
            let s = db.session("main", opts).expect("session");
            let shared = s.handle.shared().clone();
            let svc = make_svc(&db, &shared, &s);
            let rows = svc.stat_replication().expect("stat_replication");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].client_addr.as_deref(), Some("10.0.0.2"));
            assert_eq!(rows[0].state, "streaming");
            assert_eq!(rows[0].sent_lsn, Some(10));
        }

        // Redaction happens in pg_stat_replication using live current_user() (including SET ROLE).
        use crate::types::StatementResult;
        use pgarbor_types::Datum;
        let query_row = |user: &str, prefix: &str| {
            let mut opts = SessionOptions::default();
            opts.user = user.to_string();
            let mut s = db.session("main", opts).expect("session");
            let sql = format!(
                "{prefix}SELECT client_addr::text, state, sent_lsn::text FROM pg_stat_replication"
            );
            let out = s.simple_query(&sql).expect("query pg_stat_replication");
            match &out.last().expect("result").result {
                StatementResult::Rows { rows, .. } => {
                    assert_eq!(rows.len(), 1);
                    rows[0].clone()
                }
                _ => panic!("expected rows"),
            }
        };

        let pg_row = query_row("postgres", "");
        assert_eq!(pg_row[0], Datum::Text("10.0.0.2/32".into()));
        assert_eq!(pg_row[1], Datum::Text("streaming".into()));
        assert_eq!(pg_row[2], Datum::Text("0/A".into()));

        let stats_row = query_row("stats_u", "");
        assert_eq!(stats_row[0], Datum::Text("10.0.0.2/32".into()));
        assert_eq!(stats_row[1], Datum::Text("streaming".into()));

        let owner_row = query_row("owner_u", "");
        assert_eq!(owner_row[0], Datum::Text("10.0.0.2/32".into()));
        assert_eq!(owner_row[1], Datum::Null);
        assert_eq!(owner_row[2], Datum::Null);

        let other_row = query_row("other_u", "");
        assert_eq!(other_row[0], Datum::Null);
        assert_eq!(other_row[1], Datum::Null);
        assert_eq!(other_row[2], Datum::Null);

        // SET ROLE switches live visibility even when authenticated_role is superuser.
        let downgraded = query_row("postgres", "SET ROLE other_u; ");
        assert_eq!(downgraded[0], Datum::Null);
        assert_eq!(downgraded[1], Datum::Null);
        assert_eq!(downgraded[2], Datum::Null);
    }
}
