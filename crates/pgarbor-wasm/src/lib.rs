//! WebAssembly build of PGArbor: an in-memory database (MemVfs) with simple and bound SQL execution.
//!
//! Success: `{"ok":true,"results":[{"columns":[{"name","type_oid"}],"rows":[[..]],"tag":".."}]}`.
//! Failure: `{"ok":false,"error":{"sqlstate":"23505","message":"..","detail":..,"hint":..}}`.
//! The database lives for the lifetime of the module instance (wasm is single threaded, so the
//! engine's thread-local handle tables are process-wide here).
//!
//! OPFS persistence note for browser hosts: Safari does not implement `FileSystemFileHandle.createWritable()`
//! in Window contexts; persist `save_image()` bytes via `createSyncAccessHandle()` inside a Dedicated
//! Worker, and catch `SecurityError` / `NotAllowedError` (e.g. private browsing) to fall back to
//! volatile in-memory storage instead of failing initial load or reporting cleared storage falsely.
use pgarbor::ffi::{self, FLAG_IN_MEMORY, FfiError, Handle};
use std::cell::{Cell, RefCell};
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn console_error(msg: &str);
}

/// Route Rust panics to `console.error` (runs once when the module is instantiated).
#[wasm_bindgen(start)]
pub fn start() {
    std::panic::set_hook(Box::new(|info| console_error(&info.to_string())));
}

thread_local! {
    static DATABASE: Cell<Handle> = const { Cell::new(0) };
    static SESSION: Cell<Handle> = const { Cell::new(0) };
    static CURRENT_BRANCH: RefCell<String> = RefCell::new(String::from("main"));
}

fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn opt(out: &mut String, s: &Option<String>) {
    match s {
        Some(s) => json_str(out, s),
        None => out.push_str("null"),
    }
}

fn error_json(e: &FfiError) -> String {
    let mut o = String::from("{\"ok\":false,\"error\":{\"sqlstate\":");
    json_str(&mut o, &e.sqlstate);
    o.push_str(",\"message\":");
    json_str(&mut o, &e.message);
    o.push_str(",\"detail\":");
    opt(&mut o, &e.detail);
    o.push_str(",\"hint\":");
    opt(&mut o, &e.hint);
    o.push_str("}}");
    o
}

fn simple_error_json(sqlstate: &str, message: &str) -> String {
    error_json(&FfiError {
        code: 1,
        sqlstate: sqlstate.into(),
        message: message.into(),
        detail: None,
        hint: None,
        position: None,
    })
}

fn require_idle(action_msg: &str) -> Result<Handle, String> {
    let s = session().map_err(|e| error_json(&e))?;
    match ffi::txn_status(s) {
        Ok(b'I') => Ok(s),
        Ok(_) => Err(simple_error_json("25001", action_msg)),
        Err(e) => Err(error_json(&e)),
    }
}

fn select_default_branch(names: &[String]) -> Option<String> {
    if names.iter().any(|n| n == "main") {
        Some(String::from("main"))
    } else {
        names.first().cloned()
    }
}

fn session() -> Result<Handle, FfiError> {
    let h = SESSION.with(Cell::get);
    if h != 0 {
        return Ok(h);
    }
    let db = DATABASE.with(Cell::get);
    let db = if db != 0 {
        db
    } else {
        let created = ffi::db_open("memory.pga", FLAG_IN_MEMORY)?;
        DATABASE.set(created);
        created
    };
    let branch = CURRENT_BRANCH.with(|b| b.borrow().clone());
    let s = ffi::session_open(db, &branch, "postgres", "postgres")?;
    SESSION.with(|c| c.set(s));
    Ok(s)
}

/// Initialize a new instance with a trusted complete database, returning its live branches.
#[wasm_bindgen]
pub fn open_image(bytes: Vec<u8>) -> Result<Vec<String>, String> {
    if DATABASE.get() != 0 {
        return Err("Open a database in a fresh instance".into());
    }
    let db = ffi::db_open_image(bytes).map_err(|e| e.message)?;
    match ffi::branch_list(db).and_then(|names| {
        let default_branch = select_default_branch(&names).ok_or_else(|| FfiError {
            code: 1,
            sqlstate: "3D000".into(),
            message: "Database image contains no live branches".into(),
            detail: None,
            hint: None,
            position: None,
        })?;
        ffi::session_open(db, &default_branch, "postgres", "postgres")
            .map(|s| (names, default_branch, s))
    }) {
        Ok((names, default_branch, s)) => {
            DATABASE.set(db);
            SESSION.set(s);
            CURRENT_BRANCH.with(|b| *b.borrow_mut() = default_branch);
            Ok(names)
        }
        Err(e) => {
            let _ = ffi::db_close(db);
            Err(e.message)
        }
    }
}

/// Save all branches. The copy preserves the original database identity.
#[wasm_bindgen]
pub fn save_image() -> Result<Vec<u8>, String> {
    let s = session().map_err(|e| e.message)?;
    match ffi::txn_status(s) {
        Ok(b'I') => {}
        Ok(_) => return Err("Commit or roll back before saving".into()),
        Err(e) => return Err(e.message),
    }
    ffi::db_image(DATABASE.get()).map_err(|e| e.message)
}

/// Read live branches, parents and named snapshots.
#[wasm_bindgen]
pub fn branch_directory() -> Result<String, String> {
    session().map_err(|e| e.message)?;
    ffi::branch_directory_json(DATABASE.get()).map_err(|e| e.message)
}

/// Name of the branch attached to the active session.
#[wasm_bindgen]
pub fn current_branch() -> String {
    CURRENT_BRANCH.with(|b| b.borrow().clone())
}

fn with_branch_detached<T>(branch: &str, op: impl FnOnce(Handle) -> Result<T, FfiError>) -> Result<T, FfiError> {
    session()?;
    let db = DATABASE.get();
    let active = CURRENT_BRANCH.with(|b| b.borrow().clone());
    let detach = active == branch;
    if detach {
        let old = SESSION.replace(0);
        if old != 0 {
            let _ = ffi::session_close(old);
        }
    }
    let result = op(db);
    if detach {
        if let Ok(s) = ffi::session_open(db, &active, "postgres", "postgres") {
            SESSION.set(s);
        } else if result.is_ok() {
            return Err(FfiError {
                code: 1,
                sqlstate: "08003".into(),
                message: format!("failed to reopen session on branch \"{active}\""),
                detail: None,
                hint: None,
                position: None,
            });
        }
    }
    result
}

/// Compute the schema diff of `branch` against `against` (or its fork point when omitted).
/// Returns `{"ok":true,"diff":{...}}` or the standard error JSON envelope.
#[wasm_bindgen]
pub fn branch_diff(branch: &str, against: Option<String>) -> String {
    match session().and_then(|_| ffi::branch_diff_json(DATABASE.get(), branch, against.as_deref())) {
        Ok(diff) => format!("{{\"ok\":true,\"diff\":{diff}}}"),
        Err(e) => error_json(&e),
    }
}

/// Reset `branch` to match the head of `to_branch`. Requires an idle transaction.
/// If `branch` is the active session's branch, the session is re-attached after reset.
#[wasm_bindgen]
pub fn branch_reset(branch: &str, to_branch: &str) -> String {
    if let Err(err) = require_idle("Commit or roll back before resetting branches") {
        return err;
    }
    match with_branch_detached(branch, |db| ffi::branch_reset(db, branch, to_branch)) {
        Ok(()) => r#"{"ok":true}"#.into(),
        Err(e) => error_json(&e),
    }
}

/// Undo `branch` to `to` (timestamp/LSN, snapshot label, or branch name) or to the prior history
/// point when `to` is omitted, preserving the previous head in a backup branch.
/// Returns `{"ok":true,"backup":"..."}` or the standard error JSON envelope.
#[wasm_bindgen]
pub fn branch_undo(branch: &str, to: Option<String>, undo_backup: Option<String>) -> String {
    if let Err(err) = require_idle("Commit or roll back before undoing branch changes") {
        return err;
    }
    match with_branch_detached(branch, |db| {
        ffi::branch_undo(db, branch, to.as_deref(), undo_backup.as_deref())
    }) {
        Ok(backup) => {
            let mut out = String::from("{\"ok\":true,\"backup\":");
            json_str(&mut out, &backup);
            out.push('}');
            out
        }
        Err(e) => error_json(&e),
    }
}

fn change_snapshot(change: impl FnOnce(Handle) -> Result<(), FfiError>) -> String {
    if let Err(err) = require_idle("Commit or roll back before using snapshots") {
        return err;
    }
    match change(DATABASE.get()) {
        Ok(()) => r#"{"ok":true}"#.into(),
        Err(e) => error_json(&e),
    }
}

#[wasm_bindgen]
pub fn create_snapshot(branch: &str, label: &str) -> String {
    change_snapshot(|db| ffi::snapshot_create(db, branch, label))
}

/// Pin the committed root of `branch` under `label` (alias matching `ffi::snapshot_create`).
#[wasm_bindgen]
pub fn snapshot_create(branch: &str, label: &str) -> String {
    create_snapshot(branch, label)
}

#[wasm_bindgen]
pub fn fork_snapshot(name: &str, branch: &str, label: &str) -> String {
    change_snapshot(|db| ffi::branch_from_snapshot(db, name, branch, label))
}

/// Create branch `name` from snapshot `label` on `branch` (alias matching `ffi::branch_from_snapshot`).
#[wasm_bindgen]
pub fn branch_from_snapshot(name: &str, branch: &str, label: &str) -> String {
    fork_snapshot(name, branch, label)
}

/// Fork committed data. The caller chooses when to switch sessions.
#[wasm_bindgen]
pub fn fork_branch(name: &str, from: &str) -> String {
    match session().and_then(|_| ffi::branch_create(DATABASE.get(), name, from)) {
        Ok(()) => r#"{"ok":true}"#.into(),
        Err(e) => error_json(&e),
    }
}

/// Delete branch `name`. Refuses to delete the currently active branch or while in a transaction.
#[wasm_bindgen]
pub fn delete_branch(name: &str) -> String {
    if let Err(err) = require_idle("Commit or roll back before deleting branches") {
        return err;
    }
    let active = CURRENT_BRANCH.with(|b| b.borrow().clone());
    if active == name {
        return simple_error_json("55006", "Switch away from the active branch before deleting it");
    }
    match ffi::branch_delete(DATABASE.get(), name) {
        Ok(()) => r#"{"ok":true}"#.into(),
        Err(e) => error_json(&e),
    }
}

/// Compact the in-memory database container. Requires an idle transaction.
#[wasm_bindgen]
pub fn compact() -> String {
    if let Err(err) = require_idle("Commit or roll back before compacting") {
        return err;
    }
    match ffi::compact(DATABASE.get()) {
        Ok(()) => r#"{"ok":true}"#.into(),
        Err(e) => error_json(&e),
    }
}

/// A fresh connection discards session settings, so require an idle transaction.
#[wasm_bindgen]
pub fn switch_branch(name: &str) -> String {
    if let Err(err) = require_idle("Commit or roll back before switching branches") {
        return err;
    }
    match ffi::session_open(DATABASE.get(), name, "postgres", "postgres") {
        Ok(next) => {
            let old = SESSION.replace(next);
            let _ = ffi::session_close(old);
            CURRENT_BRANCH.with(|b| *b.borrow_mut() = name.to_string());
            r#"{"ok":true}"#.into()
        }
        Err(e) => error_json(&e),
    }
}

/// Run one or more SQL statements and return the JSON document described in the module docs.
pub fn exec_to_json(sql: &str) -> String {
    match session().and_then(|s| ffi::exec_json(s, sql)) {
        Ok(results) => format!("{{\"ok\":true,\"results\":{results}}}"),
        Err(e) => error_json(&e),
    }
}

/// Run SQL against the module's in-memory database; always returns a JSON string.
#[wasm_bindgen]
pub fn exec(sql: &str) -> String {
    exec_to_json(sql)
}

/// Execute one statement with positional text values and SQL NULLs.
#[wasm_bindgen]
pub fn exec_params(sql: &str, params: Vec<JsValue>) -> String {
    let mut bound = Vec::with_capacity(params.len());
    for value in params {
        if value.is_null() {
            bound.push(None);
        } else if let Some(text) = value.as_string().filter(|s| !s.contains('\0')) {
            bound.push(Some(text));
        } else {
            return r#"{"ok":false,"error":{"sqlstate":"22023","message":"expected text without NUL or null","detail":null,"hint":null}}"#.into();
        }
    }
    match session().and_then(|s| ffi::exec_params_json(s, sql, &bound)) {
        Ok(results) => format!("{{\"ok\":true,\"results\":{results}}}"),
        Err(e) => error_json(&e),
    }
}

/// PostgreSQL ReadyForQuery status of the demo session. Returns I (idle),
/// T (transaction), E (failed transaction), or ? if the engine is unavailable.
#[wasm_bindgen]
pub fn transaction_status() -> String {
    char::from(session().and_then(ffi::txn_status).unwrap_or(b'?')).to_string()
}

/// Engine version reported by PGArbor (PostgreSQL compatibility target).
#[wasm_bindgen]
pub fn version() -> String {
    ffi::version().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_batch_requires_rollback() {
        assert_eq!(transaction_status(), "I");
        exec_to_json("BEGIN");
        assert_eq!(transaction_status(), "T");
        assert!(exec_to_json("SELECT 1/0").contains("22012"));
        assert_eq!(transaction_status(), "E");
        exec_to_json("ROLLBACK");
        assert_eq!(transaction_status(), "I");
        assert!(exec_to_json("BEGIN; SELECT 1/0").contains("22012"));
        assert_eq!(transaction_status(), "E");
        exec_to_json("ROLLBACK");
        assert_eq!(transaction_status(), "I");
    }

    #[test]
    fn native_roundtrip() {
        assert!(exec_to_json("SELECT 1").contains("\"ok\":true"));
        exec_to_json("CREATE TABLE t(id int primary key)");
        assert!(exec_to_json("INSERT INTO t VALUES (1)").contains("INSERT 0 1"));
        assert!(exec_to_json("INSERT INTO t VALUES (1)").contains("23505"));
    }

    #[test]
    fn branch_diff_reset_undo_and_snapshots() {
        assert_eq!(current_branch(), "main");
        assert!(snapshot_create("main", "wasm_snap_base").contains("\"ok\":true"));
        assert!(fork_branch("wasm_feat", "main").contains("\"ok\":true"));
        assert!(switch_branch("wasm_feat").contains("\"ok\":true"));
        assert_eq!(current_branch(), "wasm_feat");
        assert!(exec_to_json("CREATE TABLE wasm_diff_t(id int primary key)").contains("\"ok\":true"));
        assert!(exec_to_json("INSERT INTO wasm_diff_t VALUES (7)").contains("INSERT 0 1"));

        let diff = branch_diff("wasm_feat", Some("main".into()));
        assert!(diff.contains("\"ok\":true"), "diff = {diff}");
        assert!(diff.contains("wasm_diff_t"), "diff = {diff}");

        let undo = branch_undo("wasm_feat", Some("main".into()), Some("wasm_feat_bak".into()));
        assert!(undo.contains("\"backup\":\"wasm_feat_bak\""), "undo = {undo}");
        assert!(exec_to_json("SELECT * FROM wasm_diff_t").contains("\"ok\":false"));

        assert!(branch_reset("wasm_feat", "wasm_feat_bak").contains("\"ok\":true"));
        assert!(exec_to_json("SELECT count(*) FROM wasm_diff_t").contains("\"1\""));

        assert!(branch_from_snapshot("wasm_from_snap", "main", "wasm_snap_base").contains("\"ok\":true"));
        assert!(switch_branch("wasm_from_snap").contains("\"ok\":true"));
        assert_eq!(current_branch(), "wasm_from_snap");
        assert!(exec_to_json("SELECT * FROM wasm_diff_t").contains("\"ok\":false"));

        let del_active = delete_branch("wasm_from_snap");
        assert!(del_active.contains("\"detail\":null") && del_active.contains("\"hint\":null"), "del_active = {del_active}");
        assert!(switch_branch("main").contains("\"ok\":true"));
        assert!(delete_branch("wasm_from_snap").contains("\"ok\":true"));
        assert!(compact().contains("\"ok\":true"));

        exec_to_json("BEGIN");
        let snap_err = create_snapshot("main", "blocked");
        assert!(snap_err.contains("\"detail\":null") && snap_err.contains("\"hint\":null"), "snap_err = {snap_err}");
        let sw_err = switch_branch("wasm_feat");
        assert!(sw_err.contains("\"detail\":null") && sw_err.contains("\"hint\":null"), "sw_err = {sw_err}");
        exec_to_json("ROLLBACK");
    }

    #[test]
    fn select_default_branch_prefers_main_or_first() {
        assert_eq!(select_default_branch(&[]), None);
        assert_eq!(select_default_branch(&["trunk".into(), "dev".into()]), Some("trunk".into()));
        assert_eq!(select_default_branch(&["trunk".into(), "main".into()]), Some("main".into()));
    }
}
