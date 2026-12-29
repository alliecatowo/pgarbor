use super::*;
use crate::context::{GucAccess, MaskConfig, NoServices, SessionEnv};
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
}

impl GucAccess for RoleGuc {
    fn get(&self, name: &str) -> Option<String> {
        match name.to_ascii_lowercase().as_str() {
            "role" => Some(self.role.borrow().clone()),
            "role_oid" => Some(self.role_oid.get().to_string()),
            "search_path" => Some("\"$user\", public".to_string()),
            _ => None,
        }
    }
    fn set(&self, _name: &str, value: &str, _is_local: bool) -> Result<String> {
        Ok(value.to_string())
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
    services: &'a NoServices,
    rng: &'a Cell<u128>,
) -> ExecContext<'a> {
    let se = SessionEnv::new(env, IoConfig::default(), guc, services, rng, 0, 0);
    ExecContext::new(txn, se)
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
    let guc = RoleGuc { role: RefCell::new("none".into()), role_oid: Cell::new(0) };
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
