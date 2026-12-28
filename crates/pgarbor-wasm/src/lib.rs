//! WebAssembly build of PGArbor: an in-memory database (MemVfs) with simple and bound SQL execution.
//!
//! Success: `{"ok":true,"results":[{"columns":[{"name","type_oid"}],"rows":[[..]],"tag":".."}]}`.
//! Failure: `{"ok":false,"error":{"sqlstate":"23505","message":"..","detail":..,"hint":..}}`.
//! The database lives for the lifetime of the module instance (wasm is single threaded, so the
//! engine's thread-local handle tables are process-wide here).
use pgarbor::ffi::{self, FLAG_IN_MEMORY, FfiError, Handle};
use std::cell::Cell;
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

fn session() -> Result<Handle, FfiError> {
    let h = SESSION.with(Cell::get);
    if h != 0 {
        return Ok(h);
    }
    let db = ffi::db_open("memory.pga", FLAG_IN_MEMORY)?;
    DATABASE.set(db);
    let s = ffi::session_open(db, "main", "postgres", "postgres")?;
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
        ffi::session_open(db, "main", "postgres", "postgres").map(|s| (names, s))
    }) {
        Ok((names, s)) => {
            DATABASE.set(db);
            SESSION.set(s);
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
    if transaction_status() != "I" {
        return Err("Commit or roll back before saving".into());
    }
    ffi::db_image(DATABASE.get()).map_err(|e| e.message)
}

/// Read live branches, parents and named snapshots.
#[wasm_bindgen]
pub fn branch_directory() -> Result<String, String> {
    ffi::branch_directory_json(DATABASE.get()).map_err(|e| e.message)
}

fn change_snapshot(change: impl FnOnce(Handle) -> Result<(), FfiError>) -> String {
    if transaction_status() != "I" {
        return r#"{"ok":false,"error":{"sqlstate":"25001","message":"Commit or roll back before using snapshots"}}"#.into();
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

#[wasm_bindgen]
pub fn fork_snapshot(name: &str, branch: &str, label: &str) -> String {
    change_snapshot(|db| ffi::branch_from_snapshot(db, name, branch, label))
}

/// Fork committed data. The caller chooses when to switch sessions.
#[wasm_bindgen]
pub fn fork_branch(name: &str, from: &str) -> String {
    match session().and_then(|_| ffi::branch_create(DATABASE.get(), name, from)) {
        Ok(()) => r#"{"ok":true}"#.into(),
        Err(e) => error_json(&e),
    }
}

/// A fresh connection discards session settings, so require an idle transaction.
#[wasm_bindgen]
pub fn switch_branch(name: &str) -> String {
    if transaction_status() != "I" {
        return r#"{"ok":false,"error":{"sqlstate":"25001","message":"Commit or roll back before switching branches"}}"#.into();
    }
    match ffi::session_open(DATABASE.get(), name, "postgres", "postgres") {
        Ok(next) => {
            let old = SESSION.replace(next);
            let _ = ffi::session_close(old);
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
}
