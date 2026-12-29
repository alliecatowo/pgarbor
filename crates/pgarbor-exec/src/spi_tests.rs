use super::*;
use crate::context::{EngineServices, GucAccess, MaskConfig, NoServices, SessionEnv};
use crate::cursors::{self, Direction, Portal, Source};
use crate::memtxn::MemTxn;
use pgarbor_catalog::masking::{MaskPolicy, MaskRegistry, MaskRule};
use pgarbor_catalog::session::SettingRow;
use pgarbor_types::IoConfig;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[derive(Default)]
struct RoleGuc {
    role: RefCell<String>,
    role_oid: Cell<Oid>,
    search_path: RefCell<String>,
    row_security: RefCell<String>,
    session_replication_role: RefCell<String>,
    work_mem: RefCell<String>,
    reset_all_calls: Cell<usize>,
}

impl RoleGuc {
    fn new() -> Self {
        Self {
            role: RefCell::new("none".into()),
            role_oid: Cell::new(0),
            search_path: RefCell::new("\"$user\", public".into()),
            row_security: RefCell::new("on".into()),
            session_replication_role: RefCell::new("origin".into()),
            work_mem: RefCell::new("4MB".into()),
            reset_all_calls: Cell::new(0),
        }
    }
}

impl GucAccess for RoleGuc {
    fn get(&self, name: &str) -> Option<String> {
        match name.to_ascii_lowercase().as_str() {
            "role" => Some(self.role.borrow().clone()),
            "role_oid" => Some(self.role_oid.get().to_string()),
            "search_path" => Some(self.search_path.borrow().clone()),
            "row_security" => Some(self.row_security.borrow().clone()),
            "session_replication_role" => Some(self.session_replication_role.borrow().clone()),
            "work_mem" => Some(self.work_mem.borrow().clone()),
            _ => None,
        }
    }
    fn set(&self, name: &str, value: &str, _is_local: bool) -> Result<String> {
        match name.to_ascii_lowercase().as_str() {
            "search_path" => *self.search_path.borrow_mut() = value.to_string(),
            "row_security" => *self.row_security.borrow_mut() = value.to_string(),
            "session_replication_role" => *self.session_replication_role.borrow_mut() = value.to_string(),
            "work_mem" => *self.work_mem.borrow_mut() = value.to_string(),
            _ => {}
        }
        Ok(value.to_string())
    }
    fn reset_all(&self) -> Result<()> {
        self.reset_all_calls.set(self.reset_all_calls.get() + 1);
        *self.search_path.borrow_mut() = "\"$user\", public".to_string();
        *self.row_security.borrow_mut() = "on".to_string();
        *self.session_replication_role.borrow_mut() = "origin".to_string();
        *self.work_mem.borrow_mut() = "4MB".to_string();
        Ok(())
    }
    fn show_all(&self) -> Result<Vec<(String, String, String)>> {
        Ok(vec![
            ("is_superuser".into(), "stale".into(), "Shows whether the current user is a superuser.".into()),
            ("transaction_deferrable".into(), "off".into(), "Whether to defer a read-only serializable transaction.".into()),
            ("transaction_isolation".into(), "stale".into(), "Sets the current transaction's isolation level.".into()),
            ("transaction_read_only".into(), "stale".into(), "Sets the current transaction's read-only status.".into()),
            ("work_mem".into(), self.work_mem.borrow().clone(), "Sets the maximum memory for query workspaces.".into()),
        ])
    }
    fn set_role(&self, name: &str, role_oid: Oid, _is_superuser: bool, _is_local: bool) -> Result<()> {
        *self.role.borrow_mut() = name.to_string();
        self.role_oid.set(role_oid);
        Ok(())
    }
    fn check_setting(&self, _name: &str, _value: &str) -> Result<()> { Ok(()) }
    fn check_reset(&self, _name: &str) -> Result<()> { Ok(()) }
    fn check_parameter_name(&self, _name: &str) -> Result<()> { Ok(()) }
    fn settings(&self) -> Result<Vec<SettingRow>> { Ok(Vec::new()) }
}

fn setup_mask_ctx<'a>(
    txn: &'a mut MemTxn,
    env: pgarbor_catalog::CatalogEnv,
    guc: &'a RoleGuc,
    services: &'a dyn EngineServices,
    rng: &'a Cell<u128>,
) -> ExecContext<'a> {
    let se = SessionEnv::new(env, IoConfig::default(), guc, services, rng, 0, 0);
    ExecContext::new(txn, se)
}

#[derive(Default)]
struct RecordingServices {
    listened: RefCell<Vec<String>>,
    unlistened: RefCell<Vec<Option<String>>>,
    discard_plans_calls: Cell<usize>,
    discard_sequences_calls: Cell<usize>,
}

impl EngineServices for RecordingServices {
    fn listen(&self, channel: &str) -> Result<()> {
        self.listened.borrow_mut().push(channel.to_string());
        Ok(())
    }
    fn unlisten(&self, channel: Option<&str>) -> Result<()> {
        self.unlistened.borrow_mut().push(channel.map(str::to_string));
        Ok(())
    }
    fn discard_plans(&self) -> Result<()> {
        self.discard_plans_calls.set(self.discard_plans_calls.get() + 1);
        Ok(())
    }
    fn discard_sequences(&self) -> Result<()> {
        self.discard_sequences_calls.set(self.discard_sequences_calls.get() + 1);
        Ok(())
    }
}

#[test]
fn transaction_command_in_plpgsql_is_0a000_with_fixed_message() {
    let e = unsupported_transaction_command();
    assert_eq!(e.sqlstate.code(), "0A000");
    assert_eq!(e.message, "unsupported transaction command in PL/pgSQL");
}

#[test]
fn sync_masking_role_tracks_set_role_inside_without_masking() -> Result<()> {
    let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = RoleGuc::new();
    let services = NoServices;
    let rng = Cell::new(1u128);
    let mut txn = MemTxn::new();
    txn.kv = kv;
    let mut cx = setup_mask_ctx(&mut txn, env, &guc, &services, &rng);

    run_text(&mut cx, "CREATE ROLE auditor SUPERUSER; CREATE ROLE viewer SUPERUSER;", &[], &[])?;
    run_text(&mut cx, "CREATE TABLE pii_sync (id int, email text); INSERT INTO pii_sync VALUES (1, 'a@b.com');", &[], &[])?;
    let auditor_oid = cx.se.env.snapshot().role_by_name("auditor").expect("auditor").oid;
    let viewer_oid = cx.se.env.snapshot().role_by_name("viewer").expect("viewer").oid;

    let mut reg = MaskRegistry::new();
    reg.register(
        MaskPolicy::new("public", "pii_sync", "email", MaskRule::Redact)
            .with_exempt_role("auditor"),
    );

    // (a) auditor declares WITH HOLD -> SET ROLE viewer inside without_masking -> FETCH is masked.
    switch_role(&mut cx, "auditor", auditor_oid, false)?;
    cx.stmt.masking = Some(Rc::new(MaskConfig {
        registry: reg.clone(),
        role: "auditor".into(),
        branch: "main".into(),
        salt: b"s".to_vec(),
    }));
    let session = cx.se.services.session_key();
    let txn_id = cx.txn.txn_id();
    let stmts = parse("SELECT email FROM pii_sync")?;
    let bound = bind(&mut cx, &stmts[0], &[], None)?;
    let p = plan(&mut cx, &bound.statement, &[])?.expect("plan");
    let stream = crate::build::open_plan(&p, &mut cx)?;
    let name_a = "c_sync_a";
    cursors::end_loop(session, name_a);
    let mut portal = Portal::new(name_a, p.output.clone(), Source::query(stream, &cx), true, txn_id);
    portal.holdable = true;
    cursors::open(session, portal)?;
    cursors::hold_declared(&mut cx)?;

    // `without_masking` runs `switch_role` to viewer; restored `cx.stmt.masking.role` must become "viewer".
    without_masking(&mut cx, |cx| switch_role(cx, "viewer", viewer_oid, false))?;
    assert_eq!(cx.masking().map(|m| m.role.as_str()), Some("viewer"));
    let (rows, _) = cursors::fetch(&mut cx, name_a, Direction::Forward, 1, true)?;
    assert_eq!(rows, vec![vec![Datum::Text("[REDACTED]".into())]]);
    cursors::close(session, txn_id, name_a)?;

    // (b) auditor -> SET ROLE viewer inside without_masking -> pinned hold records masked_for = Some(("viewer", "main")).
    switch_role(&mut cx, "auditor", auditor_oid, false)?;
    assert_eq!(cx.masking().map(|m| m.role.as_str()), Some("auditor"));
    without_masking(&mut cx, |cx| switch_role(cx, "viewer", viewer_oid, false))?;
    assert_eq!(cx.masking().map(|m| m.role.as_str()), Some("viewer"));
    let stream_b = crate::build::open_plan(&p, &mut cx)?;
    let name_b = "c_sync_b";
    cursors::end_loop(session, name_b);
    let mut portal_b = Portal::new(name_b, p.output.clone(), Source::query(stream_b, &cx), true, txn_id);
    portal_b.pinned = true;
    cursors::open(session, portal_b)?;
    cursors::hold_pinned(&mut cx)?;
    assert!(cursors::is_kept_masked(session, txn_id, name_b)?);
    let (rows_b, _) = cursors::fetch(&mut cx, name_b, Direction::Forward, 1, true)?;
    assert_eq!(rows_b, vec![vec![Datum::Text("[REDACTED]".into())]]);
    cursors::end_loop(session, name_b);

    // (c) viewer -> SET ROLE auditor inside without_masking -> no false 42501 on newly materialized cursor.
    switch_role(&mut cx, "viewer", viewer_oid, false)?;
    assert_eq!(cx.masking().map(|m| m.role.as_str()), Some("viewer"));
    without_masking(&mut cx, |cx| switch_role(cx, "auditor", auditor_oid, false))?;
    assert_eq!(cx.masking().map(|m| m.role.as_str()), Some("auditor"));
    let stream_c = crate::build::open_plan(&p, &mut cx)?;
    let name_c = "c_sync_c";
    cursors::end_loop(session, name_c);
    let mut portal_c = Portal::new(name_c, p.output.clone(), Source::query(stream_c, &cx), true, txn_id);
    portal_c.holdable = true;
    cursors::open(session, portal_c)?;
    cursors::hold_declared(&mut cx)?;
    assert!(!cursors::is_kept_masked(session, txn_id, name_c)?);
    let (rows_c, _) = cursors::fetch(&mut cx, name_c, Direction::Forward, 1, true)?;
    assert_eq!(rows_c, vec![vec![Datum::Text("a@b.com".into())]]);
    cursors::close(session, txn_id, name_c)?;
    Ok(())
}

#[test]
fn reset_all_and_show_all_inside_spi() -> Result<()> {
    let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = RoleGuc::new();
    let services = NoServices;
    let rng = Cell::new(1u128);
    let mut txn = MemTxn::new();
    txn.kv = kv;
    let mut cx = setup_mask_ctx(&mut txn, env, &guc, &services, &rng);

    run_text(&mut cx, "CREATE SCHEMA alt; CREATE ROLE plain_user LOGIN;", &[], &[])?;
    let plain_oid = cx.se.env.snapshot().role_by_name("plain_user").expect("plain_user").oid;
    let alt_oid = cx.se.env.snapshot().namespace_by_name("alt").expect("alt").oid;

    // Mutate session settings and verify RESET ALL restores defaults and refreshes env flags.
    set_setting(&mut cx, "search_path", "alt", false)?;
    set_setting(&mut cx, "row_security", "off", false)?;
    set_setting(&mut cx, "session_replication_role", "replica", false)?;
    set_setting(&mut cx, "work_mem", "16MB", false)?;
    assert!(cx.se.env.path().explicit.contains(&alt_oid));
    assert!(cx.se.env.path().effective.contains(&alt_oid));
    assert!(!cx.se.env.row_security());
    assert!(cx.se.env.replica_role());

    cx.stmt.snapshot_unused = true;
    let reset_res = run_text(&mut cx, "RESET ALL", &[], &[])?;
    assert_eq!(reset_res.len(), 1);
    assert_eq!(reset_res[0].tag, "RESET");
    assert!(!reset_res[0].returns_rows);
    assert_eq!(guc.reset_all_calls.get(), 1);
    assert!(cx.stmt.snapshot_unused, "RESET ALL must not mark snapshot used");
    assert!(!cx.se.env.path().explicit.contains(&alt_oid));
    assert!(!cx.se.env.path().effective.contains(&alt_oid));
    assert!(cx.se.env.row_security());
    assert!(!cx.se.env.replica_role());
    assert_eq!(guc.get("work_mem").as_deref(), Some("4MB"));
    assert_eq!(guc.get("search_path").as_deref(), Some("\"$user\", public"));

    // SHOW ALL returns 3 text columns and overrides live transaction/superuser entries.
    cx.stmt.snapshot_unused = true;
    let show_res = run_text(&mut cx, "SHOW ALL", &[], &[])?;
    assert_eq!(show_res.len(), 1);
    let r = &show_res[0];
    assert!(cx.stmt.snapshot_unused, "SHOW ALL must not mark snapshot used");
    assert_eq!(r.tag, "SHOW");
    assert!(r.returns_rows);
    assert_eq!(r.processed, 5);
    assert_eq!(r.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["name", "setting", "description"]);
    assert!(r.columns.iter().all(|c| c.type_id == TypeId::TEXT));
    fn setting_of<'a>(res: &'a SpiResult, name: &str) -> Option<&'a str> {
        res.rows
            .iter()
            .find(|row| row[0] == Datum::Text(name.to_string()))
            .and_then(|row| match &row[1] {
                Datum::Text(s) => Some(s.as_str()),
                _ => None,
            })
    }
    assert_eq!(setting_of(r, "is_superuser"), Some("on"));
    assert_eq!(setting_of(r, "transaction_isolation"), Some(cx.txn.isolation().as_pg_str()));
    assert_eq!(setting_of(r, "transaction_read_only"), Some("off"));
    assert_eq!(setting_of(r, "transaction_deferrable"), Some("off"));
    assert_eq!(setting_of(r, "work_mem"), Some("4MB"));

    switch_role(&mut cx, "plain_user", plain_oid, false)?;
    let show_plain = run_text(&mut cx, "SHOW ALL", &[], &[])?;
    assert_eq!(setting_of(&show_plain[0], "is_superuser"), Some("off"));
    Ok(())
}

#[test]
fn listen_unlisten_discard_inside_spi() -> Result<()> {
    let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = RoleGuc::new();
    let services = RecordingServices::default();
    let rng = Cell::new(1u128);
    let mut txn = MemTxn::new();
    txn.kv = kv;
    let mut cx = setup_mask_ctx(&mut txn, env, &guc, &services, &rng);

    let res = run_text(&mut cx, "LISTEN ch", &[], &[])?;
    assert_eq!(res[0].tag, "LISTEN");
    assert_eq!(services.listened.borrow().as_slice(), &["ch".to_string()]);

    let res = run_text(&mut cx, "UNLISTEN ch", &[], &[])?;
    assert_eq!(res[0].tag, "UNLISTEN");
    let res = run_text(&mut cx, "UNLISTEN *", &[], &[])?;
    assert_eq!(res[0].tag, "UNLISTEN");
    assert_eq!(
        services.unlistened.borrow().as_slice(),
        &[Some("ch".to_string()), None]
    );

    let res = run_text(&mut cx, "DISCARD PLANS", &[], &[])?;
    assert_eq!(res[0].tag, "DISCARD PLANS");
    assert_eq!(services.discard_plans_calls.get(), 1);

    let res = run_text(&mut cx, "DISCARD SEQUENCES", &[], &[])?;
    assert_eq!(res[0].tag, "DISCARD SEQUENCES");
    assert_eq!(services.discard_sequences_calls.get(), 1);

    let res = run_text(&mut cx, "DISCARD TEMP", &[], &[])?;
    assert_eq!(res[0].tag, "DISCARD TEMP");

    let err = run_text(&mut cx, "DISCARD ALL", &[], &[]).expect_err("DISCARD ALL must fail");
    assert_eq!(err.sqlstate.code(), "25001");
    assert_eq!(err.sqlstate, SqlState::ACTIVE_SQL_TRANSACTION);

    cx.stmt.security_restricted = true;
    for sql in [
        "LISTEN ch",
        "UNLISTEN ch",
        "UNLISTEN *",
        "DISCARD PLANS",
        "DISCARD SEQUENCES",
        "DISCARD TEMP",
        "DISCARD ALL",
    ] {
        let err = run_text(&mut cx, sql, &[], &[]).expect_err("restricted op must fail");
        assert_eq!(err.sqlstate.code(), "42501", "{sql}");
        assert_eq!(err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE, "{sql}");
    }
    assert_eq!(services.listened.borrow().len(), 1);
    assert_eq!(services.unlistened.borrow().len(), 2);
    assert_eq!(services.discard_plans_calls.get(), 1);
    assert_eq!(services.discard_sequences_calls.get(), 1);
    Ok(())
}
