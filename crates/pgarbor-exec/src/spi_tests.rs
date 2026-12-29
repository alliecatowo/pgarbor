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
    session_authorization: RefCell<String>,
    session_authorization_oid: Cell<Oid>,
    conn_session_auth: RefCell<String>,
    conn_session_auth_oid: Cell<Oid>,
    conn_role_oid: Cell<Oid>,
    reset_role: RefCell<String>,
    is_superuser: Cell<bool>,
    last_local: Cell<bool>,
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
            session_authorization: RefCell::new(String::new()),
            session_authorization_oid: Cell::new(0),
            conn_session_auth: RefCell::new(String::new()),
            conn_session_auth_oid: Cell::new(0),
            conn_role_oid: Cell::new(0),
            reset_role: RefCell::new("none".into()),
            is_superuser: Cell::new(true),
            last_local: Cell::new(false),
            search_path: RefCell::new("\"$user\", public".into()),
            row_security: RefCell::new("on".into()),
            session_replication_role: RefCell::new("origin".into()),
            work_mem: RefCell::new("4MB".into()),
            reset_all_calls: Cell::new(0),
        }
    }

    fn set_connection_auth(&self, name: &str, oid: Oid) {
        *self.conn_session_auth.borrow_mut() = name.to_string();
        self.conn_session_auth_oid.set(oid);
        *self.session_authorization.borrow_mut() = name.to_string();
        self.session_authorization_oid.set(oid);
    }
}

impl GucAccess for RoleGuc {
    fn get(&self, name: &str) -> Option<String> {
        match name.to_ascii_lowercase().as_str() {
            "role" => Some(self.role.borrow().clone()),
            "role_oid" => Some(self.role_oid.get().to_string()),
            "session_authorization" => Some(self.session_authorization.borrow().clone()),
            "session_authorization_oid" => Some(self.session_authorization_oid.get().to_string()),
            "is_superuser" => Some(if self.is_superuser.get() { "on" } else { "off" }.into()),
            "search_path" => Some(self.search_path.borrow().clone()),
            "row_security" => Some(self.row_security.borrow().clone()),
            "session_replication_role" => Some(self.session_replication_role.borrow().clone()),
            "work_mem" => Some(self.work_mem.borrow().clone()),
            _ => None,
        }
    }
    fn connection_value(&self, name: &str) -> Option<String> {
        match name.to_ascii_lowercase().as_str() {
            "session_authorization" => {
                let s = self.conn_session_auth.borrow();
                (!s.is_empty()).then(|| s.clone())
            }
            "session_authorization_oid" => {
                let oid = self.conn_session_auth_oid.get();
                (oid != 0).then(|| oid.to_string())
            }
            "role_oid" => {
                let oid = self.conn_role_oid.get();
                (oid != 0).then(|| oid.to_string())
            }
            _ => self.get(name),
        }
    }
    fn reset_value(&self, name: &str) -> Option<String> {
        if name.eq_ignore_ascii_case("role") {
            Some(self.reset_role.borrow().clone())
        } else {
            None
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
    fn set_role(&self, name: &str, role_oid: Oid, is_superuser: bool, is_local: bool) -> Result<()> {
        *self.role.borrow_mut() = name.to_string();
        self.role_oid.set(role_oid);
        self.is_superuser.set(is_superuser);
        self.last_local.set(is_local);
        Ok(())
    }
    fn set_session_authorization(
        &self,
        name: &str,
        session_oid: Oid,
        role: &str,
        role_oid: Oid,
        is_superuser: bool,
        is_local: bool,
    ) -> Result<()> {
        *self.session_authorization.borrow_mut() = name.to_string();
        self.session_authorization_oid.set(session_oid);
        *self.role.borrow_mut() = role.to_string();
        self.role_oid.set(role_oid);
        self.is_superuser.set(is_superuser);
        self.last_local.set(is_local);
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

#[test]
fn session_authorization_inside_spi() -> Result<()> {
    let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = RoleGuc::new();
    let services = NoServices;
    let rng = Cell::new(1u128);
    let mut txn = MemTxn::new();
    txn.kv = kv;
    let mut cx = setup_mask_ctx(&mut txn, env, &guc, &services, &rng);

    let login_oid = cx.se.env.session_user();
    let login_name = cx.se.env.snapshot().role(login_oid).expect("login role").name.clone();
    guc.set_connection_auth(&login_name, login_oid);
    run_text(&mut cx, "CREATE ROLE alice LOGIN; CREATE ROLE bob LOGIN;", &[], &[])?;
    let alice_oid = cx.se.env.snapshot().role_by_name("alice").expect("alice").oid;
    let bob_oid = cx.se.env.snapshot().role_by_name("bob").expect("bob").oid;

    // SET SESSION AUTHORIZATION preserves snapshot_unused and resets role to none.
    switch_role(&mut cx, "bob", bob_oid, false)?;
    cx.stmt.snapshot_unused = true;
    let res = run_text(&mut cx, "SET SESSION AUTHORIZATION alice", &[], &[])?;
    assert_eq!(res[0].tag, "SET");
    assert!(cx.stmt.snapshot_unused, "SET SESSION AUTHORIZATION must not mark snapshot used");
    assert!(!guc.last_local.get());
    assert_eq!(guc.get("session_authorization").as_deref(), Some("alice"));
    assert_eq!(guc.get("session_authorization_oid").as_deref(), Some(alice_oid.to_string().as_str()));
    assert_eq!(guc.get("role").as_deref(), Some("none"));
    assert_eq!(guc.get("role_oid").as_deref(), Some("0"));
    assert_eq!(guc.get("is_superuser").as_deref(), Some("off"));
    assert_eq!(cx.se.env.session_user(), alice_oid);
    assert_eq!(cx.se.env.current_user(), alice_oid);

    // SET LOCAL SESSION AUTHORIZATION passes local = true.
    let res = run_text(&mut cx, "SET LOCAL SESSION AUTHORIZATION bob", &[], &[])?;
    assert_eq!(res[0].tag, "SET");
    assert!(guc.last_local.get());
    assert_eq!(guc.get("session_authorization").as_deref(), Some("bob"));
    assert_eq!(cx.se.env.session_user(), bob_oid);

    // RESET SESSION AUTHORIZATION restores the authenticated login role.
    let res = run_text(&mut cx, "RESET SESSION AUTHORIZATION", &[], &[])?;
    assert_eq!(res[0].tag, "SET");
    assert_eq!(guc.get("session_authorization").as_deref(), Some(login_name.as_str()));
    assert_eq!(guc.get("session_authorization_oid").as_deref(), Some(login_oid.to_string().as_str()));
    assert_eq!(guc.get("role").as_deref(), Some("none"));
    assert_eq!(guc.get("is_superuser").as_deref(), Some("on"));
    assert_eq!(cx.se.env.session_user(), login_oid);
    assert_eq!(cx.se.env.current_user(), login_oid);

    // set_config('session_authorization', ...) works and NULL resets.
    let res = run_text(&mut cx, "SELECT set_config('session_authorization', 'alice', true)", &[], &[])?;
    assert_eq!(res[0].rows, vec![vec![Datum::Text("alice".into())]]);
    assert!(guc.last_local.get());
    assert_eq!(cx.se.env.session_user(), alice_oid);
    let _ = run_text(&mut cx, "SELECT set_config('session_authorization', NULL, false)", &[], &[])?;
    assert_eq!(cx.se.env.session_user(), login_oid);
    assert_eq!(guc.get("session_authorization").as_deref(), Some(login_name.as_str()));

    // Unknown role -> 22023.
    let err = run_text(&mut cx, "SET SESSION AUTHORIZATION no_such_role", &[], &[]).expect_err("unknown role");
    assert_eq!(err.sqlstate.code(), "22023");

    // SECURITY DEFINER and security_restricted -> 42501.
    cx.stmt.security_definer_depth = 1;
    for sql in [
        "SET SESSION AUTHORIZATION alice",
        "RESET SESSION AUTHORIZATION",
        "SELECT set_config('session_authorization', 'alice', false)",
    ] {
        let err = run_text(&mut cx, sql, &[], &[]).expect_err("security definer must deny");
        assert_eq!(err.sqlstate.code(), "42501", "{sql}");
    }
    cx.stmt.security_definer_depth = 0;
    cx.stmt.security_restricted = true;
    for sql in [
        "SET SESSION AUTHORIZATION alice",
        "RESET SESSION AUTHORIZATION",
        "SELECT set_config('session_authorization', 'alice', false)",
    ] {
        let err = run_text(&mut cx, sql, &[], &[]).expect_err("security_restricted must deny");
        assert_eq!(err.sqlstate.code(), "42501", "{sql}");
    }
    cx.stmt.security_restricted = false;

    // Non-superuser authenticated user may set to self but not to another role (42501).
    guc.set_connection_auth("alice", alice_oid);
    cx.se.env = cx.se.env.clone().with_session(alice_oid, cx.se.env.database());
    run_text(&mut cx, "SET SESSION AUTHORIZATION alice", &[], &[])?;
    let err = run_text(&mut cx, "SET SESSION AUTHORIZATION bob", &[], &[]).expect_err("non-superuser denied");
    assert_eq!(err.sqlstate.code(), "42501");
    let err = run_text(&mut cx, "SELECT set_config('session_authorization', 'bob', false)", &[], &[])
        .expect_err("non-superuser set_config denied");
    assert_eq!(err.sqlstate.code(), "42501");
    Ok(())
}

#[test]
fn b_p2_3_identity_change_hardening() -> Result<()> {
    let (kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = RoleGuc::new();
    let services = NoServices;
    let rng = Cell::new(1u128);
    let mut txn = MemTxn::new();
    txn.kv = kv;
    let mut cx = setup_mask_ctx(&mut txn, env, &guc, &services, &rng);

    let login_oid = cx.se.env.session_user();
    let login_name = cx.se.env.snapshot().role(login_oid).expect("login role").name.clone();
    guc.set_connection_auth(&login_name, login_oid);
    run_text(&mut cx, "CREATE ROLE alice LOGIN;", &[], &[])?;

    // (a) RESET SESSION AUTHORIZATION with non-"none" startup role and missing/zero role_oid fails closed.
    *guc.reset_role.borrow_mut() = "alice".into();
    guc.conn_role_oid.set(0);
    let err = run_text(&mut cx, "RESET SESSION AUTHORIZATION", &[], &[])
        .expect_err("missing/zero role_oid must fail closed");
    assert_eq!(err.sqlstate.code(), "XX000");
    assert_eq!(guc.get("role").as_deref(), Some("none"));
    *guc.reset_role.borrow_mut() = "none".into();

    // (b) Invalid search_path causes switch_session_authorization to fail without mutating guc.
    *guc.search_path.borrow_mut() = "bad \"unterminated".into();
    let err = run_text(&mut cx, "SET SESSION AUTHORIZATION alice", &[], &[])
        .expect_err("invalid search_path must fail");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(guc.get("session_authorization").as_deref(), Some(login_name.as_str()));
    assert_eq!(guc.get("session_authorization_oid").as_deref(), Some(login_oid.to_string().as_str()));
    assert_eq!(guc.get("role").as_deref(), Some("none"));
    assert_eq!(guc.get("is_superuser").as_deref(), Some("on"));
    *guc.search_path.borrow_mut() = "\"$user\", public".into();

    // (c) SET role/session_authorization FROM CURRENT is rejected in restricted contexts.
    let from_current = |name: &str| {
        BoundStatement::Set(pgarbor_sql::ir::SetStmt {
            scope: pgarbor_sql::ir::SetScope::Session,
            name: name.to_string(),
            value: pgarbor_sql::ir::SetValue::FromCurrent,
        })
    };
    assert!(spi_session::session_statement(&mut cx, &from_current("role"))?.is_some());
    assert!(spi_session::session_statement(&mut cx, &from_current("session_authorization"))?.is_some());
    for (secdef, restricted) in [(1, false), (0, true)] {
        cx.stmt.security_definer_depth = secdef;
        cx.stmt.security_restricted = restricted;
        for name in ["role", "Session_Authorization"] {
            let err = spi_session::session_statement(&mut cx, &from_current(name)).expect_err("FROM CURRENT must fail");
            assert_eq!(err.sqlstate.code(), "42501", "{name}");
            let lower = name.to_ascii_lowercase();
            assert!(err.message.contains(&format!("\"{lower}\"")), "expected lowercase parameter in: {}", err.message);
        }
    }
    Ok(())
}
