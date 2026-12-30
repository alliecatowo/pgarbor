use super::*;

fn expect_err_sqlstate(result: Result<String>, code: &str) -> PgError {
    match result {
        Ok(v) => panic!("expected error {code}, got Ok({v})"),
        Err(e) => {
            assert_eq!(e.sqlstate.code(), code);
            e
        }
    }
}

#[test]
fn createrole_self_grant_lists_set_and_inherit() {
    let g = GucTable::new(true);
    let set = |v: &str| g.set("createrole_self_grant", &[v.to_string()], GucScope::Session);
    assert!(set("Set, inherit").is_ok() && set("").is_ok());
    let detail = |r: Result<String>| r.expect_err("rejected").into_inner().detail.unwrap_or_default();
    assert_eq!(detail(set("set,foo")), "Unrecognized key word: \"foo\".");
    assert_eq!(detail(set(",set")), "List syntax is invalid.");
}

#[test]
fn datestyle_parts_and_defaults() {
    assert_eq!(parse_datestyle("SQL, DMY", "ISO, MDY").expect("valid"), "SQL, DMY");
    assert_eq!(parse_datestyle("SQL", "ISO, MDY").expect("valid"), "SQL, MDY");
    assert_eq!(parse_datestyle("postgres, dmy", "ISO, MDY").expect("valid"), "Postgres, DMY");
    assert_eq!(parse_datestyle("German", "ISO, MDY").expect("valid"), "German, DMY");
    assert_eq!(parse_datestyle("German, MDY", "ISO, DMY").expect("valid"), "German, MDY");
    assert_eq!(parse_datestyle("US", "ISO, DMY").expect("valid"), "ISO, MDY");
    assert_eq!(parse_datestyle("European", "SQL, MDY").expect("valid"), "SQL, DMY");
    assert_eq!(parse_datestyle("DEFAULT", "SQL, DMY").expect("valid"), "ISO, MDY");
    assert_eq!(parse_datestyle("", "SQL, DMY").expect("valid"), "SQL, DMY");
}

#[test]
fn datestyle_errors() {
    let e = expect_err_sqlstate(parse_datestyle("foo", "ISO, MDY").map(|_| String::new()), "22023");
    assert_eq!(e.message, "invalid value for parameter \"DateStyle\": \"foo\"");
    assert_eq!(e.detail.as_deref(), Some("Unrecognized key word: \"foo\"."));
    let c = expect_err_sqlstate(parse_datestyle("iso, sql", "ISO, MDY").map(|_| String::new()), "22023");
    assert_eq!(c.detail.as_deref(), Some("Conflicting \"datestyle\" specifications."));
}

#[test]
fn client_encoding_aliases() {
    assert_eq!(client_encoding_value("UTF-8", encoding::UTF8).expect("alias"), "UTF8");
    assert_eq!(client_encoding_value("unicode", encoding::UTF8).expect("alias"), "UTF8");
    assert_eq!(client_encoding_value("latin1", encoding::UTF8).expect("latin1"), "LATIN1");
    let e = expect_err_sqlstate(client_encoding_value("NO_SUCH_ENCODING", encoding::UTF8).map(|_| String::new()), "22023");
    assert_eq!(e.message, "invalid value for parameter \"client_encoding\": \"NO_SUCH_ENCODING\"");
}

#[test]
fn isolation_names() {
    let def = find_def("transaction_isolation").expect("defined");
    assert_eq!(isolation_value(def, "Serializable").expect("level"), "serializable");
    let e = expect_err_sqlstate(isolation_value(def, "bogus").map(|_| String::new()), "22023");
    assert_eq!(e.hint.as_deref(), Some("Available values: serializable, repeatable read, read committed, read uncommitted."));
}

#[test]
fn application_name_is_cleaned() {
    assert_eq!(clean_ascii("a\u{1}b c"), "a?b c");
    assert_eq!(clean_ascii("é"), "??");
}

#[test]
fn merge_session_parent_with_local_child_masks_session_value() {
    let parent = GucSaved {
        name: "x".to_string(),
        value: "1".to_string(),
        source: GucSource::Default,
        level: 1,
        local: false,
        masked: None,
    };
    let child = GucSaved {
        name: "x".to_string(),
        value: "2".to_string(),
        source: GucSource::Session,
        level: 2,
        local: true,
        masked: None,
    };
    let merged = merge_entries(&parent, child);
    assert_eq!(merged.level, 1);
    assert_eq!(merged.value, "1");
    assert!(merged.local);
    assert_eq!(merged.masked, Some(("2".to_string(), GucSource::Session)));
}

#[test]
fn startup_report_has_fifteen_entries_in_order() {
    let table = GucTable::new(true);
    let report = table.startup_report().expect("report");
    assert_eq!(report.len(), STARTUP_REPORT_ORDER.len());
    for (got, want) in report.iter().zip(STARTUP_REPORT_ORDER.iter()) {
        assert_eq!(got.0.to_ascii_lowercase(), want.to_ascii_lowercase());
    }
    let server_version = report.iter().find(|(n, _)| n == "server_version").map(|(_, v)| v.as_str());
    assert_eq!(server_version, Some("18.7"));
}

#[test]
fn is_superuser_reflects_session_user() {
    assert_eq!(GucTable::new(true).show("is_superuser").expect("known"), "on");
    assert_eq!(GucTable::new(false).show("is_superuser").expect("known"), "off");
}

#[test]
fn unknown_parameter_is_42704() {
    let table = GucTable::new(true);
    let e = table.show("foo").expect_err("unknown");
    assert_eq!(e.sqlstate.code(), "42704");
    assert_eq!(e.message, "unrecognized configuration parameter \"foo\"");
}

#[test]
fn command_line_value_is_what_reset_returns_to() {
    let table = GucTable::new(true);
    table.apply_command_line("work_mem", "8MB").expect("command line value");
    assert_eq!(table.show("work_mem").expect("known"), "8MB");
    table.set("work_mem", &["1MB".to_string()], GucScope::Session).expect("set");
    table.reset("work_mem", GucScope::Session).expect("reset");
    assert_eq!(table.show("work_mem").expect("known"), "8MB");
    let rows = table.setting_rows().expect("rows");
    let row = rows.iter().find(|r| r.name == "work_mem").expect("row");
    assert_eq!(row.source, "command line");
    assert!(table.apply_command_line("no_such_parameter", "1").is_err());
}

#[test]
fn show_hooks_match_postgres_display() {
    // Expectations recorded from PostgreSQL 18.6: SHOW and pg_settings.setting.
    let table = GucTable::new(true);
    assert_eq!(table.show("autovacuum_vacuum_cost_delay").expect("known"), "2ms");
    assert_eq!(table.show("data_directory_mode").expect("known"), "0700");
    assert_eq!(table.show("log_file_mode").expect("known"), "0600");
    assert_eq!(table.show("unix_socket_permissions").expect("known"), "0777");
    assert_eq!(table.show("archive_command").expect("known"), "(disabled)");
    let rows = table.setting_rows().expect("rows");
    let setting = |name: &str| rows.iter().find(|r| r.name == name).and_then(|r| r.setting.clone());
    assert_eq!(setting("autovacuum_vacuum_cost_delay").as_deref(), Some("2"));
    assert_eq!(setting("data_directory_mode").as_deref(), Some("0700"));
    assert_eq!(setting("archive_command").as_deref(), Some("(disabled)"));
    let boot = |name: &str| rows.iter().find(|r| r.name == name).and_then(|r| r.boot_val.clone());
    assert_eq!(boot("log_file_mode").as_deref(), Some("384"));
}

#[test]
fn work_mem_boot_value_uses_units_and_placeholders_work() {
    let table = GucTable::new(true);
    assert_eq!(table.show("work_mem").expect("known"), "4MB");
    assert!(table.show("custom.my_guc").is_err());
    table.set("custom.my_guc", &["42".to_string()], GucScope::Session).expect("placeholder set");
    assert_eq!(table.show("custom.my_guc").expect("known now"), "42");
    table.reset("custom.my_guc", GucScope::Session).expect("placeholder reset");
    assert_eq!(table.show("custom.my_guc").expect("still known"), "");
}

#[test]
fn show_all_excludes_hidden_and_is_sorted() {
    let rows = GucTable::new(true).show_all().expect("rows");
    assert_eq!(rows.len(), 400);
    assert!(rows.iter().all(|r| r.0 != "is_superuser"));
    assert!(rows.windows(2).all(|w| name_cmp(&w[0].0, &w[1].0) != Ordering::Greater));
}

#[test]
fn take_reported_changes_keeps_last_value_per_name() {
    let table = GucTable::new(true);
    {
        let mut inner = table.inner.borrow_mut();
        inner.reported.push(("a".to_string(), "1".to_string()));
        inner.reported.push(("b".to_string(), "2".to_string()));
        inner.reported.push(("a".to_string(), "3".to_string()));
    }
    assert_eq!(
        table.take_reported_changes(),
        vec![("b".to_string(), "2".to_string()), ("a".to_string(), "3".to_string())]
    );
    assert!(table.take_reported_changes().is_empty());
}

#[test]
fn savepoint_errors_are_3b001() {
    let table = GucTable::new(true);
    table.at_txn_start().expect("begin");
    let e = table.at_release("nope").expect_err("missing");
    assert_eq!(e.sqlstate.code(), "3B001");
    assert_eq!(e.message, "savepoint \"nope\" does not exist");
}

#[test]
fn custom_local_setting_reverts_to_known_empty_placeholder() -> Result<()> {
    let table = GucTable::new(true);
    table.at_txn_start()?;
    table.set("app.Flag", &["x".into()], GucScope::Local)?;
    assert_eq!(table.show("APP.flag")?, "x");
    table.at_txn_end(true)?;
    assert_eq!(table.show("app.flag")?, "");
    Ok(())
}

#[test]
fn custom_settings_follow_savepoint_and_session_scope() -> Result<()> {
    let table = GucTable::new(true);
    table.set("app.key", &["outer".into()], GucScope::Session)?;
    table.at_txn_start()?;
    table.set("App.Key", &["saved".into()], GucScope::Session)?;
    table.at_savepoint("s")?;
    table.reset("app.key", GucScope::Session)?;
    table.at_rollback_to("s")?;
    assert_eq!(table.show("app.key")?, "saved");
    table.set("APP.KEY", &["local".into()], GucScope::Local)?;
    table.at_release("s")?;
    assert_eq!(table.show("app.key")?, "local");
    table.at_txn_end(true)?;
    assert_eq!(table.show("app.key")?, "saved");
    table.at_txn_start()?;
    table.set("app.key", &["discard".into()], GucScope::Session)?;
    table.at_txn_end(false)?;
    assert_eq!(table.show("app.key")?, "saved");
    Ok(())
}

#[test]
fn custom_reset_all_restores_startup_values_and_rolls_back() -> Result<()> {
    let table = GucTable::new(true);
    table.apply_startup("app.mode", "startup", GucSource::Client)?;
    table.set("app.mode", &["session".into()], GucScope::Session)?;
    table.at_txn_start()?;
    table.reset_all()?;
    assert_eq!(table.show("app.mode")?, "startup");
    table.at_txn_end(false)?;
    assert_eq!(table.show("app.mode")?, "session");
    assert_eq!(table.reset("app.mode", GucScope::Session)?, "startup");
    assert!(table.take_reported_changes().is_empty());
    Ok(())
}

#[test]
fn set_show_and_session_abort() {
    let table = GucTable::new(true);
    table.set("work_mem", &["4MB".to_string()], GucScope::Session).expect("set");
    assert_eq!(table.show("work_mem").expect("show"), "4MB");
    table.at_txn_start().expect("begin");
    table.set("work_mem", &["9MB".to_string()], GucScope::Session).expect("set");
    table.at_txn_end(false).expect("abort");
    assert_eq!(table.show("work_mem").expect("show"), "4MB");
}

#[test]
fn set_local_reverts_at_commit() {
    let table = GucTable::new(true);
    table.at_txn_start().expect("begin");
    table.set("work_mem", &["8MB".to_string()], GucScope::Local).expect("set local");
    assert_eq!(table.show("work_mem").expect("show"), "8MB");
    table.at_txn_end(true).expect("commit");
    assert_eq!(table.show("work_mem").expect("show"), "4MB");
}

#[test]
fn set_then_set_local_commit_keeps_session_value() {
    let table = GucTable::new(true);
    table.at_txn_start().expect("begin");
    table.set("work_mem", &["2MB".to_string()], GucScope::Session).expect("set");
    table.set("work_mem", &["8MB".to_string()], GucScope::Local).expect("set local");
    table.at_txn_end(true).expect("commit");
    assert_eq!(table.show("work_mem").expect("show"), "2MB");
}

#[test]
fn savepoint_rollback_restores_inner_change() {
    let table = GucTable::new(true);
    table.at_txn_start().expect("begin");
    table.at_savepoint("s").expect("savepoint");
    table.set("work_mem", &["2MB".to_string()], GucScope::Session).expect("set");
    table.at_rollback_to("s").expect("rollback to");
    assert_eq!(table.show("work_mem").expect("show"), "4MB");
    table.at_txn_end(true).expect("commit");
}

#[test]
fn set_errors_match_pg() {
    let table = GucTable::new(true);
    let e = table.set("foo", &["1".to_string()], GucScope::Session).expect_err("unknown");
    assert_eq!(e.sqlstate.code(), "42704");
    let e = table.set("max_connections", &["5".to_string()], GucScope::Session).expect_err("postmaster");
    assert_eq!(e.sqlstate.code(), "55P02");
    assert_eq!(e.message, "parameter \"max_connections\" cannot be changed without restarting the server");
    let e = table.set("server_version", &["x".to_string()], GucScope::Session).expect_err("internal");
    assert_eq!(e.message, "parameter \"server_version\" cannot be changed");
}

#[test]
fn stored_superuser_setting_applies_to_non_superuser() {
    let table = GucTable::new(false);
    assert!(table.apply_stored("log_statement", "all", GucSource::User, true).is_none());
    assert_eq!(table.show("log_statement").expect("known"), "all");
}

#[test]
fn legacy_stored_superuser_setting_is_skipped_with_warning() {
    let table = GucTable::new(false);
    let w = table.apply_stored("log_statement", "all", GucSource::User, false).expect("warning");
    assert_eq!(w.sqlstate.code(), "42501");
    assert_eq!(w.severity, Severity::Warning);
    assert_eq!(table.show("log_statement").expect("known"), "none");
    assert!(table.apply_stored("work_mem", "8MB", GucSource::User, false).is_none());
    assert_eq!(table.show("work_mem").expect("known"), "8MB");
}

#[test]
fn legacy_stored_setting_applies_to_superuser_login() {
    let table = GucTable::new(true);
    assert!(table.apply_stored("log_statement", "all", GucSource::User, false).is_none());
    assert_eq!(table.show("log_statement").expect("known"), "all");
}

#[test]
fn stored_unappliable_setting_is_skipped_with_warning() {
    let table = GucTable::new(false);
    let w = table.apply_stored("no_such_param", "1", GucSource::Database, false).expect("warning");
    assert_eq!(w.sqlstate.code(), "42704");
    assert_eq!(w.severity, Severity::Warning);
    assert_eq!(table.show("is_superuser").expect("known"), "off");
}

#[test]
fn non_superuser_cannot_store_superuser_setting() {
    use pgarbor_exec::GucAccess;
    let table = GucTable::new(false);
    let e = table.check_setting("log_statement", "all").expect_err("permission");
    assert_eq!(e.sqlstate.code(), "42501");
    assert_eq!(e.message, "permission denied to set parameter \"log_statement\"");
    assert!(GucTable::new(true).check_setting("log_statement", "all").is_ok());
}

#[test]
fn stored_settings_reject_parameters_fixed_at_connection_start() {
    use pgarbor_exec::GucAccess;
    let table = GucTable::new(true);
    for name in ["max_connections", "server_version", "ignore_system_indexes"] {
        let e = table.check_setting(name, "1").expect_err(name);
        assert_eq!(e.sqlstate.code(), "55P02");
        assert_eq!(table.check_reset(name).expect_err(name).sqlstate.code(), "55P02");
    }
    assert_eq!(GucTable::new(false).check_reset("log_statement").expect_err("permission").sqlstate.code(), "42501");
    assert_eq!(table.check_reset("no_such").expect_err("unknown").sqlstate.code(), "42704");
}

#[test]
fn application_name_reports_cleaned_value() {
    let table = GucTable::new(true);
    table.set("application_name", &["x y".to_string()], GucScope::Session).expect("set");
    assert_eq!(table.take_reported_changes(), vec![("application_name".to_string(), "x y".to_string())]);
}

#[test]
fn default_with_oids_accepts_only_off() {
    let table = GucTable::new(true);
    table.set("default_with_oids", &["off".to_string()], GucScope::Session).expect("off is accepted");
    let err = table.set("default_with_oids", &["on".to_string()], GucScope::Session).expect_err("on is refused");
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert_eq!(err.message, "tables declared WITH OIDS are not supported");
}

#[test]
fn generation_and_has_placeholders_track_mutations() {
    let table = GucTable::new(true);
    let g0 = table.generation();
    assert!(g0 >= 1);
    assert!(!table.has_placeholders());
    table.set("work_mem", &["16MB".to_string()], GucScope::Session).expect("set work_mem");
    let g1 = table.generation();
    assert!(g1 > g0);
    assert!(!table.has_placeholders());
    table.set("app.tenant", &["acme".to_string()], GucScope::Session).expect("set placeholder");
    let g2 = table.generation();
    assert!(g2 > g1);
    assert!(table.has_placeholders());
    table.reset("app.tenant", GucScope::Session).expect("reset placeholder");
    assert!(table.generation() > g2);
    assert!(table.has_placeholders());
}

#[test]
fn cached_codec_and_case_insensitive_lookup_stay_exact() {
    let table = GucTable::new(true);
    let initial = table.text_codec().expect("initial codec");
    assert_eq!(initial.client, encoding::encoding_id("UTF8").expect("utf8"));
    assert_eq!(initial.server, encoding::encoding_id("UTF8").expect("utf8"));
    table.set("client_encoding", &["LATIN1".to_string()], GucScope::Session).expect("set latin1");
    let updated = table.text_codec().expect("updated codec");
    assert_eq!(updated.client, encoding::encoding_id("LATIN1").expect("latin1"));
    assert_eq!(updated.server, initial.server);
    assert_eq!(table.show("DateStyle").expect("DateStyle"), table.show("datestyle").expect("datestyle"));
    assert_eq!(table.show("CLIENT_ENCODING").expect("CLIENT_ENCODING"), "LATIN1");
}

#[test]
fn reset_all_resets_suset_for_non_superuser_and_preserves_no_reset_all() {
    let table = GucTable::new(true);
    table.set("log_min_messages", &["debug1".to_string()], GucScope::Session).expect("set suset");
    table.set_internal("session_authorization", "app_auth", GucScope::Session).expect("set session_auth");
    table.set_internal("role", "app_role", GucScope::Session).expect("set role");
    table.force_value("is_superuser", "off").expect("drop superuser");
    let denied = table
        .set("log_min_messages", &["info".to_string()], GucScope::Session)
        .expect_err("non-superuser must not be allowed to set log_min_messages");
    assert_eq!(denied.sqlstate, pgarbor_common::SqlState::INSUFFICIENT_PRIVILEGE);
    table.reset_all().expect("reset all");
    assert_eq!(table.show("log_min_messages").expect("log_min_messages"), "warning");
    assert_eq!(table.show("role").expect("role"), "app_role");
    assert_eq!(table.show("session_authorization").expect("session_authorization"), "app_auth");
    assert_eq!(table.show("is_superuser").expect("is_superuser"), "off");
}
