use super::*;
use crate::env::CatalogEnv;
use crate::search_path::ResolvedSearchPath;
use crate::session::{NullSessionInfo, SequenceStateRow, SessionInfo};
use crate::testing;
use pgarbor_common::Result;
use pgarbor_types::catalog_data::procs_named;
use pgarbor_types::IoConfig;

#[derive(Default)]
struct TestSession {
    pid: i32,
    settings: Vec<SettingRow>,
    activity: Vec<ActivityRow>,
    stat_replication: Vec<StatReplicationRow>,
}

impl SessionInfo for TestSession {
    fn stat_replication(&self) -> Result<Vec<StatReplicationRow>> {
        Ok(self.stat_replication.clone())
    }
    fn settings(&self) -> Result<Vec<SettingRow>> {
        Ok(self.settings.clone())
    }
    fn sequence_state(&self, _oid: Oid) -> Result<Option<SequenceStateRow>> {
        Ok(None)
    }
    fn activity(&self) -> Result<Vec<ActivityRow>> {
        Ok(self.activity.clone())
    }
    fn backend_pid(&self) -> i32 {
        self.pid
    }
}

fn proc_named(name: &str) -> &'static BuiltinProc {
    procs_named(name).next().expect("builtin proc present in PROCS")
}

fn ctx<'a>(env: &'a CatalogEnv, session: &'a dyn SessionInfo, io: &'a IoConfig) -> CatalogCallCtx<'a> {
    CatalogCallCtx { env, session, io_config: io }
}

#[test]
fn current_user_and_database_come_from_env() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = IoConfig::default();
    let session = TestSession::default();
    let c = ctx(&env, &session, &io);
    let expected = env.snapshot().role_name(env.current_user()).expect("current role exists").to_string();
    let user = call(&c, proc_named("current_user"), &[])?;
    assert!(matches!(&user, Datum::Text(s) if s.as_str() == expected.as_str()));
    let db = call(&c, proc_named("current_database"), &[])?;
    assert!(matches!(&db, Datum::Text(s) if s.as_str() == "postgres"));
    Ok(())
}

#[test]
fn numa_is_not_available_without_libnuma() -> Result<()> {
    // PG pg_numa_available() is false on a build without libnuma (the pinned oracle answers `f`).
    let (_kv, env) = testing::bootstrapped()?;
    let io = IoConfig::default();
    let session = TestSession::default();
    let c = ctx(&env, &session, &io);
    assert!(matches!(call(&c, proc_named("pg_numa_available"), &[])?, Datum::Bool(false)));
    Ok(())
}

#[test]
fn backend_pid_comes_from_session() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = IoConfig::default();
    let session = TestSession { pid: 4242, ..Default::default() };
    let c = ctx(&env, &session, &io);
    let pid = call(&c, proc_named("pg_backend_pid"), &[])?;
    assert!(matches!(pid, Datum::Int4(4242)));
    Ok(())
}

#[test]
fn show_all_settings_has_seventeen_fields() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = IoConfig::default();
    let session = TestSession {
        settings: vec![SettingRow {
            name: "work_mem".to_string(),
            setting: Some("4096".to_string()),
            enumvals: Some(vec!["a".to_string()]),
            sourceline: Some(7),
            pending_restart: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    let c = ctx(&env, &session, &io);
    let rows = call_set(&c, proc_named("pg_show_all_settings"), &[])?;
    assert_eq!(rows.len(), 1);
    match &rows[0] {
        Datum::Record(fields) => {
            assert_eq!(fields.len(), 17);
            assert!(matches!(&fields[0], Datum::Text(s) if s.as_str() == "work_mem"));
            assert!(matches!(fields[15], Datum::Int4(7)));
            assert!(matches!(fields[16], Datum::Bool(true)));
        }
        _ => panic!("pg_show_all_settings must emit records"),
    }
    Ok(())
}

#[test]
fn stat_get_activity_filters_by_pid_and_null_means_all() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = IoConfig::default();
    let session = TestSession {
        activity: vec![
            ActivityRow { pid: 10, query: "select 1".to_string(), ..Default::default() },
            ActivityRow { pid: 20, query: "select 2".to_string(), ..Default::default() },
        ],
        ..Default::default()
    };
    let c = ctx(&env, &session, &io);
    let p = proc_named("pg_stat_get_activity");
    let all = call_set(&c, p, &[Datum::Null])?;
    assert_eq!(all.len(), 2);
    let one = call_set(&c, p, &[Datum::Int4(20)])?;
    assert_eq!(one.len(), 1);
    match &one[0] {
        Datum::Record(fields) => {
            assert_eq!(fields.len(), p.out_columns().len());
            assert!(matches!(fields[1], Datum::Int4(20)));
        }
        _ => panic!("pg_stat_get_activity must emit records"),
    }
    Ok(())
}

#[test]
fn available_extensions_lists_plpgsql() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = IoConfig::default();
    let session = TestSession::default();
    let c = ctx(&env, &session, &io);
    let rows = call_set(&c, proc_named("pg_available_extensions"), &[])?;
    let installable = |name: &str| {
        rows.iter().any(|row| matches!(row, Datum::Record(f) if f[0].as_str() == Some(name)))
    };
    assert!(installable("plpgsql") && installable("citext"));
    assert!(!installable("postgis"));
    Ok(())
}

#[test]
fn unsupported_backing_functions_raise_unimplemented() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = IoConfig::default();
    let session = TestSession::default();
    let c = ctx(&env, &session, &io);
    let err = call_set(&c, proc_named("pg_get_aios"), &[]).expect_err("pg_get_aios is unsupported");
    assert!(err.is_unimplemented());
    Ok(())
}

#[test]
fn replication_slots_and_wal_resource_managers_shape() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = IoConfig::default();
    let session = TestSession::default();
    let c = ctx(&env, &session, &io);
    assert!(call_set(&c, proc_named("pg_get_replication_slots"), &[])?.is_empty());
    let rm = call_set(&c, proc_named("pg_get_wal_resource_managers"), &[])?;
    assert_eq!(rm.len(), 22);
    assert!(matches!(&rm[0], Datum::Record(f) if f.len() == 3 && matches!(&f[0], Datum::Int4(0)) && f[1].as_str() == Some("XLOG") && matches!(&f[2], Datum::Bool(true))));
    assert!(matches!(&rm[21], Datum::Record(f) if matches!(&f[0], Datum::Int4(21)) && f[1].as_str() == Some("LogicalMessage")));
    assert!(call_set(&c, proc_named("pg_get_loaded_modules"), &[])?.is_empty());
    let we = call_set(&c, proc_named("pg_get_wait_events"), &[])?;
    assert!(!we.is_empty());
    assert!(we.iter().all(|r| matches!(r, Datum::Record(f) if f.len() == 3 && f.iter().all(|d| d.as_str().is_some()))));
    Ok(())
}

#[test]
fn stat_get_wal_senders_empty_and_populated_12_columns() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = IoConfig::default();
    let p = proc_named("pg_stat_get_wal_senders");
    assert_eq!(p.out_columns().len(), 12);

    let empty = TestSession::default();
    assert!(call_set(&ctx(&env, &empty, &io), p, &[])?.is_empty());

    let populated = TestSession {
        stat_replication: vec![StatReplicationRow {
            pid: 77,
            usesysid: Some(10),
            usename: Some("postgres".into()),
            application_name: "r1".into(),
            client_addr: None,
            client_hostname: None,
            client_port: None,
            backend_start: 10,
            backend_xmin: None,
            state: "streaming".into(),
            sent_lsn: Some(64),
            write_lsn: Some(48),
            flush_lsn: Some(32),
            replay_lsn: Some(16),
            write_lag: Some(100),
            flush_lag: Some(200),
            replay_lag: None,
            sync_priority: 2,
            sync_state: "potential".into(),
            reply_time: Some(500),
        }],
        ..Default::default()
    };
    let rows = call_set(&ctx(&env, &populated, &io), p, &[])?;
    assert_eq!(rows.len(), 1);
    match &rows[0] {
        Datum::Record(f) => {
            assert_eq!(f.len(), 12);
            assert!(matches!(f[0], Datum::Int4(77)));
            assert!(matches!(f[1].as_str(), Some("streaming")));
            assert!(matches!(f[2], Datum::Int8(64)));
            assert!(matches!(f[3], Datum::Int8(48)));
            assert!(matches!(f[4], Datum::Int8(32)));
            assert!(matches!(f[5], Datum::Int8(16)));
            assert!(matches!(f[6], Datum::Interval(iv) if iv.micros == 100));
            assert!(matches!(f[7], Datum::Interval(iv) if iv.micros == 200));
            assert!(matches!(f[8], Datum::Null));
            assert!(matches!(f[9], Datum::Int4(2)));
            assert!(matches!(f[10].as_str(), Some("potential")));
            assert!(matches!(f[11], Datum::TimestampTz(500)));
        }
        _ => panic!("pg_stat_get_wal_senders must emit records"),
    }

    // Without pg_read_all_stats, only pid is visible.
    let stranger = CatalogEnv::with_resolved(env.snapshot().clone(), ResolvedSearchPath::builtin_default(), 4242);
    let redacted = call_set(&ctx(&stranger, &populated, &io), p, &[])?;
    assert_eq!(redacted.len(), 1);
    match &redacted[0] {
        Datum::Record(f) => {
            assert_eq!(f.len(), 12);
            assert!(matches!(f[0], Datum::Int4(77)));
            assert!(f[1..].iter().all(|d| matches!(d, Datum::Null)));
        }
        _ => panic!("pg_stat_get_wal_senders must emit records"),
    }
    Ok(())
}

#[test]
fn wal_summarizer_state_matches_pg_disabled_state() -> Result<()> {
    let (_kv, env) = testing::bootstrapped()?;
    let io = IoConfig::default();
    let session = NullSessionInfo;
    let c = ctx(&env, &session, &io);
    let out = call(&c, proc_named("pg_get_wal_summarizer_state"), &[])?;
    match out {
        Datum::Record(fields) => {
            assert_eq!(fields.len(), 4);
            assert!(matches!(fields[0], Datum::Int8(0)));
            assert!(matches!(fields[1], Datum::Int8(0)));
            assert!(matches!(fields[2], Datum::Int8(0)));
            assert!(matches!(fields[3], Datum::Null));
        }
        other => panic!("expected Record, got {other:?}"),
    }
    Ok(())
}
