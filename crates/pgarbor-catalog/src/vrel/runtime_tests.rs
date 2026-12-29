use super::*;
use crate::env::CatalogEnv;
use crate::search_path::ResolvedSearchPath;
use crate::session::{
    ActivityRow, CursorRow, LockRow, NullSessionInfo, PreparedStatementRow, SessionInfo, SettingRow,
};
use crate::testing;
use crate::vrel::{ScanContext, ScanRequest};

/// A session whose answers are fixed by the test.
#[derive(Default)]
struct FixedSession {
    settings: Vec<SettingRow>,
    activity: Vec<ActivityRow>,
    locks: Vec<LockRow>,
    prepared: Vec<PreparedStatementRow>,
    cursors: Vec<CursorRow>,
    slots: Vec<crate::session::ReplicationSlotRow>,
    stat_replication: Vec<crate::session::StatReplicationRow>,
}

impl SessionInfo for FixedSession {
    fn replication_slots(&self) -> Result<Vec<crate::session::ReplicationSlotRow>> { Ok(self.slots.clone()) }
    fn stat_replication(&self) -> Result<Vec<crate::session::StatReplicationRow>> { Ok(self.stat_replication.clone()) }
    fn settings(&self) -> Result<Vec<SettingRow>> {
        Ok(self.settings.clone())
    }
    fn sequence_state(&self, _oid: Oid) -> Result<Option<crate::session::SequenceStateRow>> {
        Ok(None)
    }
    fn activity(&self) -> Result<Vec<ActivityRow>> {
        Ok(self.activity.clone())
    }
    fn locks(&self) -> Result<Vec<LockRow>> {
        Ok(self.locks.clone())
    }
    fn prepared_statements(&self) -> Result<Vec<PreparedStatementRow>> {
        Ok(self.prepared.clone())
    }
    fn cursors(&self) -> Result<Vec<CursorRow>> {
        Ok(self.cursors.clone())
    }
}

fn setting(name: &str, enumvals: Option<Vec<String>>) -> SettingRow {
    SettingRow {
        name: name.to_string(),
        setting: Some("1".to_string()),
        category: "Test".to_string(),
        short_desc: "short".to_string(),
        context: "user".to_string(),
        vartype: "integer".to_string(),
        source: "default".to_string(),
        enumvals,
        boot_val: Some("1".to_string()),
        reset_val: Some("1".to_string()),
        ..SettingRow::default()
    }
}

fn ctx<'a>(env: &'a CatalogEnv, session: &'a dyn SessionInfo, io: &'a pgarbor_types::IoConfig) -> ScanContext<'a> {
    ScanContext { env, session, io_config: io }
}

#[test]
fn settings_rows_follow_session_order_and_enumvals_shape() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = pgarbor_types::IoConfig::default();
    let session = FixedSession {
        settings: vec![
            setting("log_level", Some(vec!["debug".to_string(), "info".to_string()])),
            setting("work_mem", None),
        ],
        ..FixedSession::default()
    };
    let rows = PgSettings.scan(&ctx(&env, &session, &io), &ScanRequest::all())?;
    assert_eq!(rows.len(), 2);
    assert!(matches!(&rows[0][0], Datum::Text(n) if n == "log_level"));
    assert!(matches!(&rows[1][0], Datum::Text(n) if n == "work_mem"));
    // enumvals (column 11): text[] with two items, or NULL.
    assert!(matches!(&rows[0][11], Datum::Array(a) if a.items.len() == 2));
    assert!(matches!(&rows[1][11], Datum::Null));
    // sourceline (column 15) is NULL when unset.
    assert!(matches!(&rows[0][15], Datum::Null));
    Ok(())
}

#[test]
fn settings_name_filter_keeps_only_matching_row() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = pgarbor_types::IoConfig::default();
    let session = FixedSession {
        settings: vec![setting("a_one", None), setting("b_two", None)],
        ..FixedSession::default()
    };
    let req = ScanRequest { eq: vec![(0, Datum::Text("b_two".to_string()))] };
    let rows = PgSettings.scan(&ctx(&env, &session, &io), &req)?;
    assert_eq!(rows.len(), 1);
    assert!(matches!(&rows[0][0], Datum::Text(n) if n == "b_two"));
    Ok(())
}

#[test]
fn activity_client_addr_null_and_xid_truncated() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = pgarbor_types::IoConfig::default();
    let session = FixedSession {
        activity: vec![ActivityRow {
            pid: 42,
            application_name: "app".to_string(),
            client_addr: Some("127.0.0.1".to_string()),
            backend_xid: Some((1u64 << 32) | 5),
            backend_xmin: None,
            query: "select 1".to_string(),
            backend_type: "client backend".to_string(),
            ..ActivityRow::default()
        }],
        ..FixedSession::default()
    };
    let rows = PgStatActivity.scan(&ctx(&env, &session, &io), &ScanRequest::all())?;
    assert_eq!(rows.len(), 1);
    // client_addr (column 7) is always NULL.
    assert!(matches!(&rows[0][7], Datum::Null));
    // backend_xid (column 17) is the low 32 bits.
    assert!(matches!(&rows[0][17], Datum::Oid(5)));
    // backend_xmin (column 18) is NULL when invalid.
    assert!(matches!(&rows[0][18], Datum::Null));
    // datid 0 gives NULL datid and datname.
    assert!(matches!(&rows[0][0], Datum::Null));
    assert!(matches!(&rows[0][1], Datum::Null));
    Ok(())
}

#[test]
fn empty_session_gives_no_lock_prepared_or_cursor_rows() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = pgarbor_types::IoConfig::default();
    let session = NullSessionInfo;
    let c = ctx(&env, &session, &io);
    assert!(PgLocks.scan(&c, &ScanRequest::all())?.is_empty());
    assert!(PgPreparedStatements.scan(&c, &ScanRequest::all())?.is_empty());
    assert!(PgCursors.scan(&c, &ScanRequest::all())?.is_empty());
    assert!(PgStatActivity.scan(&c, &ScanRequest::all())?.is_empty());
    Ok(())
}

#[test]
fn prepared_parameter_types_is_regtype_array() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = pgarbor_types::IoConfig::default();
    let session = FixedSession {
        prepared: vec![PreparedStatementRow {
            name: "s1".to_string(),
            statement: "select $1".to_string(),
            parameter_types: vec![23, 25],
            result_types: None,
            from_sql: true,
            ..PreparedStatementRow::default()
        }],
        ..FixedSession::default()
    };
    let rows = PgPreparedStatements.scan(&ctx(&env, &session, &io), &ScanRequest::all())?;
    assert_eq!(rows.len(), 1);
    // parameter_types (column 3): regtype[] with element OID 2206.
    assert!(matches!(&rows[0][3], Datum::Array(a) if a.elem == 2206 && a.items.len() == 2));
    // result_types (column 4) is NULL when the statement has no result set.
    assert!(matches!(&rows[0][4], Datum::Null));
    Ok(())
}

#[test]
fn plaintext_client_has_no_ssl_or_gss_details() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = pgarbor_types::IoConfig::default();
    let session = FixedSession {
        activity: vec![ActivityRow { pid: 7, client_port: Some(52345), ..ActivityRow::default() }],
        ..FixedSession::default()
    };
    let c = ctx(&env, &session, &io);
    let ssl = PgStatSsl.scan(&c, &ScanRequest::all())?;
    assert_eq!(ssl.len(), 1);
    assert!(matches!(&ssl[0][0], Datum::Int4(7)));
    assert!(matches!(&ssl[0][1], Datum::Bool(false)));
    assert!(matches!(&ssl[0][2], Datum::Null));
    let gss = PgStatGssapi.scan(&c, &ScanRequest::all())?;
    assert_eq!(gss.len(), 1);
    assert!(matches!(&gss[0][1], Datum::Bool(false)));
    assert!(matches!(&gss[0][2], Datum::Null));
    assert!(matches!(&gss[0][3], Datum::Bool(false)));

    let tls_session = FixedSession {
        activity: vec![ActivityRow {
            pid: 9,
            client_port: Some(54321),
            tls: Some(pgarbor_common::serverstats::TlsStats {
                version: "TLSv1.3",
                cipher: "TLS_AES_256_GCM_SHA384",
                bits: 256,
                client_dn: Some("/CN=alice".to_string()),
                client_serial: Some("42".to_string()),
                issuer_dn: Some("/CN=test-ca".to_string()),
            }),
            ..ActivityRow::default()
        }],
        ..FixedSession::default()
    };
    let tls_rows = PgStatSsl.scan(&ctx(&env, &tls_session, &io), &ScanRequest::all())?;
    assert_eq!(tls_rows.len(), 1);
    assert!(matches!(&tls_rows[0][0], Datum::Int4(9)));
    assert!(matches!(&tls_rows[0][1], Datum::Bool(true)));
    assert!(matches!(&tls_rows[0][2], Datum::Text(v) if v == "TLSv1.3"));
    assert!(matches!(&tls_rows[0][3], Datum::Text(v) if v == "TLS_AES_256_GCM_SHA384"));
    assert!(matches!(&tls_rows[0][4], Datum::Int4(256)));
    assert!(matches!(&tls_rows[0][5], Datum::Text(v) if v == "/CN=alice"));
    assert!(matches!(&tls_rows[0][6], Datum::Numeric(_)));
    assert!(matches!(&tls_rows[0][7], Datum::Text(v) if v == "/CN=test-ca"));
    Ok(())
}

#[test]
fn replication_slots_emits_all_21_columns() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = pgarbor_types::IoConfig::default();
    let session = FixedSession {
        slots: vec![crate::session::ReplicationSlotRow {
            slot_name: "s1".into(), plugin: Some("pgoutput".into()), slot_type: "logical".into(),
            datoid: Some(5), temporary: false, active: true, active_pid: Some(7), xmin: None, catalog_xmin: Some(9),
            restart_lsn: Some(16), confirmed_flush_lsn: Some(32), wal_status: "reserved".into(), safe_wal_size: Some(64),
            two_phase: false, two_phase_at: None, inactive_since: None, conflicting: false, invalidation_reason: None,
            failover: false, synced: false,
        }],
        ..FixedSession::default()
    };
    let rows = PgReplicationSlots.scan(&ctx(&env, &session, &io), &ScanRequest::all())?;
    assert_eq!((rows.len(), rows[0].len()), (1, 21));
    assert!(matches!(&rows[0][0], Datum::Text(n) if n == "s1"));
    assert!(matches!(&rows[0][4], Datum::Text(n) if n == "postgres"));
    assert!(matches!(&rows[0][10], Datum::Int8(16)));
    Ok(())
}

#[test]
fn stat_replication_empty_and_populated_20_columns() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = pgarbor_types::IoConfig::default();
    let empty = NullSessionInfo;
    assert!(PgStatReplication.scan(&ctx(&env, &empty, &io), &ScanRequest::all())?.is_empty());

    let session = FixedSession {
        stat_replication: vec![crate::session::StatReplicationRow {
            pid: 101,
            usesysid: Some(10),
            usename: Some("fallback".into()),
            application_name: "standby1".into(),
            client_addr: Some("127.0.0.1".into()),
            client_hostname: Some("replica.local".into()),
            client_port: Some(54330),
            backend_start: 1_000_000,
            backend_xmin: Some((1u64 << 32) | 7),
            state: "streaming".into(),
            sent_lsn: Some(100),
            write_lsn: Some(90),
            flush_lsn: Some(80),
            replay_lsn: None,
            write_lag: Some(500),
            flush_lag: None,
            replay_lag: Some(1500),
            sync_priority: 1,
            sync_state: "sync".into(),
            reply_time: Some(2_000_000),
        }],
        ..FixedSession::default()
    };
    let rows = PgStatReplication.scan(&ctx(&env, &session, &io), &ScanRequest::all())?;
    assert_eq!((rows.len(), rows[0].len()), (1, 20));
    let r = &rows[0];
    assert!(matches!(&r[0], Datum::Int4(101)));
    assert!(matches!(&r[1], Datum::Oid(10)));
    assert!(matches!(&r[2], Datum::Text(n) if n == "postgres"));
    assert!(matches!(&r[3], Datum::Text(n) if n == "standby1"));
    assert!(matches!(&r[4], Datum::Inet(ip) if !ip.v6 && ip.bits == 32 && ip.addr[..4] == [127, 0, 0, 1]));
    assert!(matches!(&r[5], Datum::Text(h) if h == "replica.local"));
    assert!(matches!(&r[6], Datum::Int4(54330)));
    assert!(matches!(&r[7], Datum::TimestampTz(1_000_000)));
    assert!(matches!(&r[8], Datum::Oid(7)));
    assert!(matches!(&r[9], Datum::Text(s) if s == "streaming"));
    assert!(matches!(&r[10], Datum::Int8(100)));
    assert!(matches!(&r[11], Datum::Int8(90)));
    assert!(matches!(&r[12], Datum::Int8(80)));
    assert!(matches!(&r[13], Datum::Null));
    assert!(matches!(&r[14], Datum::Interval(iv) if iv.micros == 500));
    assert!(matches!(&r[15], Datum::Null));
    assert!(matches!(&r[16], Datum::Interval(iv) if iv.micros == 1500));
    assert!(matches!(&r[17], Datum::Int4(1)));
    assert!(matches!(&r[18], Datum::Text(s) if s == "sync"));
    assert!(matches!(&r[19], Datum::TimestampTz(2_000_000)));
    Ok(())
}

#[test]
fn stat_replication_dropped_role_usename_null_and_redacted_for_non_owner() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = pgarbor_types::IoConfig::default();
    let session = FixedSession {
        stat_replication: vec![crate::session::StatReplicationRow {
            pid: 202,
            usesysid: Some(99_999),
            usename: Some("stale_dropped_role".into()),
            application_name: "standby2".into(),
            client_addr: Some("127.0.0.1".into()),
            client_hostname: Some("replica.local".into()),
            client_port: Some(54331),
            backend_start: 1_000_000,
            backend_xmin: Some(7),
            state: "streaming".into(),
            sent_lsn: Some(100),
            write_lsn: Some(90),
            flush_lsn: Some(80),
            replay_lsn: Some(70),
            write_lag: Some(500),
            flush_lag: Some(600),
            replay_lag: Some(700),
            sync_priority: 1,
            sync_state: "sync".into(),
            reply_time: Some(2_000_000),
        }],
        ..FixedSession::default()
    };
    // Dropped role yields NULL usename even for superuser.
    let rows = PgStatReplication.scan(&ctx(&env, &session, &io), &ScanRequest::all())?;
    assert_eq!(rows.len(), 1);
    assert!(matches!(&rows[0][1], Datum::Oid(99_999)));
    assert!(matches!(&rows[0][2], Datum::Null));

    // Unprivileged current_user() sees only pid/usesysid/usename/application_name/backend_xmin.
    let stranger = CatalogEnv::with_resolved(env.snapshot().clone(), ResolvedSearchPath::builtin_default(), 4242);
    let rows = PgStatReplication.scan(&ctx(&stranger, &session, &io), &ScanRequest::all())?;
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert!(matches!(&r[0], Datum::Int4(202)));
    assert!(matches!(&r[3], Datum::Text(n) if n == "standby2"));
    for col in [4, 5, 6, 7, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19] {
        assert!(matches!(&r[col], Datum::Null), "column {col} must be redacted");
    }
    Ok(())
}
