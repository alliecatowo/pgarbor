use super::*;

#[test]
fn parses_postgres_flags_and_show_config() {
    let args: Vec<String> = ["-D", "/pgdata", "-h", "0.0.0.0", "-p", "5433", "-c", "work_mem=64MB", "--hba-file=/etc/pg_hba.conf"]
        .into_iter().map(String::from).collect();
    let PostgresAction::Serve(opts) = parse_postgres_args(&args).expect("parse") else { panic!("expected Serve") };
    assert_eq!(opts.data_dir.as_deref(), Some("/pgdata"));
    assert_eq!(opts.listen_addresses.as_deref(), Some("0.0.0.0"));
    assert_eq!(opts.port, Some(5433));
    assert_eq!(opts.settings, vec![("work_mem".to_string(), "64MB".to_string())]);
    assert_eq!(opts.hba_file.as_deref(), Some("/etc/pg_hba.conf"));
    assert!(!opts.branch_routing && !opts.auto_branch);
    let show: Vec<String> = ["-C", "server_version"].into_iter().map(String::from).collect();
    assert_eq!(parse_postgres_args(&show).expect("show"), PostgresAction::ShowConfig("server_version".into()));
}

#[test]
fn parses_and_wires_branch_routing_and_auto_branch() {
    let sv = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    let PostgresAction::Serve(o1) = parse_postgres_args(&sv(&["--branch-routing"])).expect("flag") else { panic!() };
    assert!(o1.branch_routing && !o1.auto_branch);
    let PostgresAction::Serve(o2) = parse_postgres_args(&sv(&["--auto-branch"])).expect("auto") else { panic!() };
    assert!(o2.branch_routing && o2.auto_branch);
    let PostgresAction::Serve(o3) = parse_postgres_args(&sv(&["-c", "pgarbor.branch_routing=on"])).expect("c routing") else { panic!() };
    assert!(o3.branch_routing && !o3.auto_branch);
    let PostgresAction::Serve(o4) = parse_postgres_args(&sv(&["-c", "pgarbor.auto_branch=true"])).expect("c auto") else { panic!() };
    assert!(o4.branch_routing && o4.auto_branch);
    assert!(parse_postgres_args(&sv(&["-c", "pgarbor.auto_branch=maybe"])).is_err());

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("postgresql.conf"), "pgarbor.auto_branch = on\n").expect("write");
    let loaded = crate::config_file::load_data_dir(dir.path(), None, &[]).expect("load");
    let mut cfg = pgarbor_wire::ServerConfig::loopback("main");
    apply_branch_routing(&mut cfg, &PostgresCliOpts::default(), &loaded).expect("wire conf");
    assert!(cfg.branch_routing && cfg.auto_branch);

    let mut cfg2 = pgarbor_wire::ServerConfig::loopback("main");
    let empty = crate::config_file::load_data_dir(dir.path(), None, &[("pgarbor.auto_branch".into(), "off".into())]).expect("load off");
    apply_branch_routing(&mut cfg2, &PostgresCliOpts::default(), &empty).expect("wire off");
    assert!(!cfg2.branch_routing && !cfg2.auto_branch);

    let mut cfg3 = pgarbor_wire::ServerConfig::loopback("main");
    let loaded_empty = crate::config_file::load_data_dir(tempfile::tempdir().expect("td").path(), None, &[]).expect("load empty");
    apply_branch_routing(&mut cfg3, &o2, &loaded_empty).expect("wire cli");
    assert!(cfg3.branch_routing && cfg3.auto_branch);
}

#[test]
fn splits_initdb_args_with_quotes() {
    let tokens = split_initdb_args("--encoding=UTF8 --locale='en_US.UTF-8' --auth=\"scram-sha-256\"").expect("split");
    assert_eq!(tokens, vec!["--encoding=UTF8", "--locale=en_US.UTF-8", "--auth=scram-sha-256"]);
    assert!(split_initdb_args("--locale='unterminated").is_err());
}

#[test]
fn executes_sql_initdb_d_scripts_in_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scripts = dir.path().join("initdb.d");
    std::fs::create_dir(&scripts).expect("mkdir");
    std::fs::write(scripts.join("01-schema.sql"), "CREATE TABLE init_t(id int PRIMARY KEY);").expect("write");
    std::fs::write(scripts.join("02-data.sql"), "INSERT INTO init_t VALUES (42);").expect("write");

    let db = pgarbor::Database::in_memory().expect("db");
    let mut logs = Vec::new();
    let script_ctx = InitdbScriptCtx {
        initdb_d: &scripts, user: "postgres", database: "postgres",
        host: "127.0.0.1", port: 5432, password: None, data_dir: dir.path(),
    };
    let ran = run_initdb_d_scripts(&db, &script_ctx, &mut |m| logs.push(m.to_string())).expect("run");
    assert_eq!(ran, 2);

    let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
    let out = s.simple_query("SELECT id FROM init_t").expect("select");
    assert_eq!(out[0].result.rows().len(), 1);
}

#[test]
fn ready_log_line_matches_postgres_convention() {
    assert_eq!(READY_LOG_LINE, "database system is ready to accept connections");
}

#[test]
fn appends_docker_remote_hba_rule_that_parses() {
    let dir = tempfile::tempdir().expect("tempdir");
    let hba = dir.path().join("pg_hba.conf");
    std::fs::write(&hba, crate::hba::default_hba_conf("trust", "scram-sha-256")).expect("write");
    append_remote_hba_rule(&hba, "scram-sha-256").expect("append");
    let text = std::fs::read_to_string(&hba).expect("read");
    assert!(text.contains("host    all             all             all                     scram-sha-256"));
    let rules_count = text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .count();
    assert_eq!(rules_count, 4);
    assert!(pgarbor_wire::hba::Rules::load(&hba).is_ok());
}

#[cfg(unix)]
#[test]
fn sh_initdb_d_script_runs_while_temp_loopback_listener_is_up() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().expect("tempdir");
    let scripts = dir.path().join("initdb.d");
    std::fs::create_dir(&scripts).expect("mkdir");
    let marker = dir.path().join("connected.txt");
    let script = scripts.join("01-check-listen.sh");
    std::fs::write(&script, format!("#!/bin/sh\nset -eu\nprintf '%s:%s' \"$PGHOST\" \"$PGPORT\" > '{}'\n", marker.display())).expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let db = pgarbor::Database::in_memory().expect("db");
    let branch_id = db.engine().branches().get(&pgarbor::BranchRef::name("main")).expect("branch").id;
    let mut logs = Vec::new();
    let script_ctx = InitdbScriptCtx {
        initdb_d: &scripts, user: "postgres", database: "postgres",
        host: "127.0.0.1", port: 0, password: None, data_dir: dir.path(),
    };
    let ran = run_first_start_initdb_d(&db, &script_ctx, "main", branch_id, &mut |m| logs.push(m.to_string())).expect("run");
    assert_eq!(ran, 1);
    let content = std::fs::read_to_string(&marker).expect("marker");
    let (host, port_s) = content.split_once(':').expect("host:port");
    let port: u16 = port_s.parse().expect("port");
    assert_eq!(host, "127.0.0.1");
    assert!(port > 0);
    // Temporary listener must be shut down after init scripts complete.
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
}

#[test]
fn wires_ssl_crl_file_to_optional_tls_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("postgresql.conf"), "ssl_crl_file = 'root.crl'\n").expect("write");
    let loaded = crate::config_file::load_data_dir(dir.path(), None, &[]).expect("load");
    let mut cfg = pgarbor_wire::ServerConfig::loopback("main");
    let err = configure_optional_tls(&mut cfg, &loaded, dir.path()).expect_err("crl without ca");
    assert_ne!(err.sqlstate.as_deref(), Some("0A000"));
    assert!(err.message.contains("ssl_crl_file requires ssl_ca_file"), "got: {}", err.message);
}

#[test]
fn wires_ssl_crl_dir_to_optional_tls_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("postgresql.conf"), "ssl_crl_dir = 'crls'\n").expect("write");
    let loaded = crate::config_file::load_data_dir(dir.path(), None, &[]).expect("load");
    let mut cfg = pgarbor_wire::ServerConfig::loopback("main");
    let err = configure_optional_tls(&mut cfg, &loaded, dir.path()).expect_err("crl_dir without ca");
    assert_ne!(err.sqlstate.as_deref(), Some("0A000"));
    assert!(err.message.contains("ssl_crl_dir requires ssl_ca_file"), "got: {}", err.message);
}

#[test]
fn dropin_open_settings_do_not_shadow_sighup_or_alter_system_reloads() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("postgresql.conf"),
        "max_locks_per_transaction = 128\npre_auth_delay = 1\npost_auth_delay = 2\n",
    )
    .expect("write conf");
    std::fs::write(
        dir.path().join("postgresql.auto.conf"),
        "post_auth_delay = 3\n",
    )
    .expect("write auto");

    // 1. Without `-c`, reloadable settings are excluded from OpenSpec.settings so ALTER SYSTEM /
    //    SIGHUP reloads are never shadowed by stale postgresql.conf startup pairs.
    let loaded = crate::config_file::load_data_dir(dir.path(), None, &[]).expect("load");
    let open_pairs = open_settings_for_dropin(&loaded, &[]);
    assert!(open_pairs.iter().any(|(k, v)| k == "max_locks_per_transaction" && v == "128"));
    assert!(!open_pairs.iter().any(|(k, _)| k == "pre_auth_delay"));
    assert!(!open_pairs.iter().any(|(k, _)| k == "post_auth_delay"));

    let db_path = dir.path().join("test.pga");
    let db = crate::open::open_database(
        &db_path,
        &crate::open::OpenSpec { create: true, settings: open_pairs, ..crate::open::OpenSpec::existing() },
    )
    .expect("open db");
    let auto_conf = dir.path().join("postgresql.auto.conf");
    pgarbor::guc_system::reload_database_config(&db, Some(&auto_conf)).expect("initial auto load");

    let mut cfg = pgarbor_wire::ServerConfig::loopback("main");
    cfg.main_conf_gucs = main_conf_pairs(&loaded);
    let shared = pgarbor_wire::shared::Shared::new(db.clone(), cfg);
    assert_eq!(shared.server_setting("pre_auth_delay").as_deref(), Some("1"));
    assert_eq!(shared.server_setting("post_auth_delay").as_deref(), Some("3"));
    let show_val = |s: &mut pgarbor::Session, name: &str| -> Option<String> {
        match s.simple_query(&format!("SHOW {name}")).expect("show").first().map(|o| &o.result) {
            Some(pgarbor::StatementResult::Rows { rows, .. }) => match rows.first().and_then(|r| r.first()) {
                Some(pgarbor::Datum::Text(v)) => Some(v.clone()),
                _ => None,
            },
            _ => None,
        }
    };
    let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
    assert_eq!(show_val(&mut s, "pre_auth_delay").as_deref(), Some("1s"));

    // Live ALTER SYSTEM SET overrides postgresql.conf for both server_setting and SQL SHOW.
    s.simple_query("ALTER SYSTEM SET pre_auth_delay = 5").expect("alter set");
    s.simple_query("SELECT pg_reload_conf()").expect("reload");
    assert_eq!(shared.server_setting("pre_auth_delay").as_deref(), Some("5s"));
    assert_eq!(show_val(&mut s, "pre_auth_delay").as_deref(), Some("5s"));

    // Live ALTER SYSTEM RESET falls back to postgresql.conf.
    s.simple_query("ALTER SYSTEM RESET pre_auth_delay").expect("alter reset");
    s.simple_query("SELECT pg_reload_conf()").expect("reload");
    assert_eq!(shared.server_setting("pre_auth_delay").as_deref(), Some("1"));
    assert_eq!(show_val(&mut s, "pre_auth_delay").as_deref(), Some("1s"));

    // Live SIGHUP update of postgresql.conf updates both server_setting and SQL SHOW.
    shared.set_main_conf_settings(vec![("pre_auth_delay".into(), "4".into())]);
    assert_eq!(shared.server_setting("pre_auth_delay").as_deref(), Some("4"));
    assert_eq!(show_val(&mut s, "pre_auth_delay").as_deref(), Some("4s"));
    s.close();
    db.close().expect("close");

    // 2. Explicit `-c` override still wins over both postgresql.conf and ALTER SYSTEM.
    let cli = vec![("pre_auth_delay".into(), "9".into())];
    let loaded_cli = crate::config_file::load_data_dir(dir.path(), None, &cli).expect("load cli");
    let open_cli = open_settings_for_dropin(&loaded_cli, &cli);
    let db_cli_path = dir.path().join("cli.pga");
    let db_cli = crate::open::open_database(
        &db_cli_path,
        &crate::open::OpenSpec { create: true, settings: open_cli, ..crate::open::OpenSpec::existing() },
    )
    .expect("open cli db");
    let mut s2 = db_cli.session("main", pgarbor::SessionOptions::default()).expect("session2");
    s2.simple_query("ALTER SYSTEM SET pre_auth_delay = 2").expect("alter set cli");
    s2.simple_query("SELECT pg_reload_conf()").expect("reload cli");
    s2.close();
    let mut cfg_cli = pgarbor_wire::ServerConfig::loopback("main");
    cfg_cli.main_conf_gucs = main_conf_pairs(&loaded_cli);
    let shared_cli = pgarbor_wire::shared::Shared::new(db_cli.clone(), cfg_cli);
    assert_eq!(shared_cli.server_setting("pre_auth_delay").as_deref(), Some("9"));
    db_cli.close().expect("close cli");
}

#[test]
fn wires_runtime_metrics_audit_and_pool() {
    let dir = tempfile::tempdir().expect("tempdir");
    let audit_path = dir.path().join("audit.jsonl");
    let audit = std::sync::Arc::new(pgarbor_wire::audit_log::AuditLog::open(&audit_path).expect("audit"));
    let pool_cfg = pgarbor_wire::pool::PoolConfig {
        mode: pgarbor_wire::pool::PoolMode::Transaction, max_backends: 2, ..Default::default()
    };
    let mut cfg = pgarbor_wire::ServerConfig::loopback("main");
    let reg = wire_runtime_cfg(&mut cfg, Some(0), Some(audit), Some(&pool_cfg)).expect("wire").expect("reg");
    assert!(cfg.metrics.is_some() && cfg.audit_log.is_some() && cfg.pool.is_some());
    if let Some(ref hook) = cfg.on_commit { hook(1); }
    assert_eq!(reg.commits_total(), 1);
    assert_eq!(cfg.pool.as_ref().expect("pool").config().mode, pgarbor_wire::pool::PoolMode::Transaction);
    let srv = start_front_metrics(Some(0), Some(&reg)).expect("start").expect("srv");
    assert!(srv.local_addr().port() > 0);
    srv.shutdown();
}
