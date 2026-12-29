//! C ABI over `pgarbor::ffi` (lease API-15). Header: `include/pgarbor.h`.
//!
//! Conventions:
//! * Handles are `uint64_t`; 0 is never valid. They live in thread-local tables inside the engine, so a
//!   handle must only be used on the thread that created it.
//! * Functions return 0 on success and -1 on failure. On failure the per-thread "last error" is set and
//!   can be read with `pga_errcode`, `pga_errmsg`, `pga_errdetail`, `pga_errhint`. Returned `const char*`
//!   stay valid until the next `pga_*` call on the same thread.
//! * All strings are UTF-8, NUL-terminated. NULL/invalid-UTF-8 inputs yield error 22023/22021.
//! * No panic crosses the boundary.
#![allow(clippy::missing_safety_doc)]

use pgarbor::ffi::{self, FfiError, FfiResult};
use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};

pub const PGA_OPEN_CREATE: u32 = 1;
pub const PGA_OPEN_READONLY: u32 = 2;
pub const PGA_OPEN_MEMORY: u32 = 4;

/// Opaque result set (one entry per statement).
pub struct PgaResult {
    stmts: Vec<Stmt>,
}
struct Stmt {
    tag: CString,
    columns: Vec<CString>,
    type_oids: Vec<u32>,
    rows: Vec<Vec<Option<CString>>>,
}

#[derive(Default)]
struct LastError {
    sqlstate: CString,
    message: CString,
    detail: Option<CString>,
    hint: Option<CString>,
}

thread_local! {
    static LAST_ERROR: RefCell<LastError> = RefCell::new(LastError::default());
    static SCRATCH: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn cstring(s: &str) -> CString {
    // Interior NULs cannot be represented in a C string; replace them.
    CString::new(s.replace('\0', "\u{FFFD}")).unwrap_or_default()
}

fn set_error(e: &FfiError) {
    LAST_ERROR.with(|l| {
        *l.borrow_mut() = LastError {
            sqlstate: cstring(&e.sqlstate),
            message: cstring(&e.message),
            detail: e.detail.as_deref().map(cstring),
            hint: e.hint.as_deref().map(cstring),
        };
    });
}

fn fail(sqlstate: &str, message: &str) -> i32 {
    set_error(&FfiError {
        code: 1,
        sqlstate: sqlstate.to_string(),
        message: message.to_string(),
        detail: None,
        hint: None,
        position: None,
    });
    -1
}

fn run<T>(body: impl FnOnce() -> Result<T, FfiError>) -> Result<T, i32> {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => {
            set_error(&e);
            Err(-1)
        }
        Err(_) => Err(fail("XX000", "internal error (panic in FFI layer)")),
    }
}

unsafe fn str_arg<'a>(p: *const c_char, what: &str) -> Result<&'a str, i32> {
    if p.is_null() {
        return Err(fail("22023", &format!("{what} must not be NULL")));
    }
    match unsafe { CStr::from_ptr(p) }.to_str() {
        Ok(s) => Ok(s),
        Err(_) => Err(fail("22021", &format!("{what} is not valid UTF-8"))),
    }
}

fn convert(results: Vec<FfiResult>) -> PgaResult {
    PgaResult {
        stmts: results
            .into_iter()
            .map(|r| Stmt {
                tag: cstring(&r.tag),
                columns: r.columns.iter().map(|c| cstring(c)).collect(),
                type_oids: r.column_type_oids,
                rows: r.rows.into_iter().map(|row| row.into_iter().map(|v| v.map(|s| cstring(&s))).collect()).collect(),
            })
            .collect(),
    }
}

/// Engine version string, e.g. "18.7". Static.
#[unsafe(no_mangle)]
pub extern "C" fn pga_version() -> *const c_char {
    c"18.7".as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn pga_errcode() -> *const c_char {
    LAST_ERROR.with(|l| l.borrow().sqlstate.as_ptr())
}
#[unsafe(no_mangle)]
pub extern "C" fn pga_errmsg() -> *const c_char {
    LAST_ERROR.with(|l| l.borrow().message.as_ptr())
}
/// NULL when there is no detail.
#[unsafe(no_mangle)]
pub extern "C" fn pga_errdetail() -> *const c_char {
    LAST_ERROR.with(|l| l.borrow().detail.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()))
}
/// NULL when there is no hint.
#[unsafe(no_mangle)]
pub extern "C" fn pga_errhint() -> *const c_char {
    LAST_ERROR.with(|l| l.borrow().hint.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()))
}

/// Open a database. `flags`: PGA_OPEN_CREATE | PGA_OPEN_READONLY | PGA_OPEN_MEMORY. Writes the handle to `*out`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_open(path: *const c_char, flags: u32, out: *mut u64) -> i32 {
    if out.is_null() {
        return fail("22023", "out must not be NULL");
    }
    let path = match unsafe { str_arg(path, "path") } {
        Ok(p) => p,
        Err(c) => return c,
    };
    match run(|| ffi::db_open(path, flags)) {
        Ok(h) => {
            unsafe { *out = h };
            0
        }
        Err(c) => c,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pga_close(db: u64) -> i32 {
    run(|| ffi::db_close(db)).map_or_else(|c| c, |_| 0)
}

/// Open a session on `branch` (NULL = "main") as `user` (NULL = "postgres") on database name `dbname`
/// (NULL = "postgres").
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_session_open(
    db: u64,
    branch: *const c_char,
    user: *const c_char,
    dbname: *const c_char,
    out: *mut u64,
) -> i32 {
    if out.is_null() {
        return fail("22023", "out must not be NULL");
    }
    let mut vals = [("main", branch, "branch"), ("postgres", user, "user"), ("postgres", dbname, "dbname")].map(|(d, p, w)| {
        if p.is_null() { Ok(d) } else { unsafe { str_arg(p, w) } }
    });
    let mut s = [""; 3];
    for (i, v) in vals.iter_mut().enumerate() {
        match v {
            Ok(x) => s[i] = x,
            Err(c) => return *c,
        }
    }
    match run(|| ffi::session_open(db, s[0], s[1], s[2])) {
        Ok(h) => {
            unsafe { *out = h };
            0
        }
        Err(c) => c,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn pga_session_close(session: u64) -> i32 {
    run(|| ffi::session_close(session)).map_or_else(|c| c, |_| 0)
}

/// Execute one or more statements (simple-query semantics). On success `*out` is a result to be released
/// with `pga_result_free`. On error nothing is written and the last error is set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_exec(session: u64, sql: *const c_char, out: *mut *mut PgaResult) -> i32 {
    if out.is_null() {
        return fail("22023", "out must not be NULL");
    }
    let sql = match unsafe { str_arg(sql, "sql") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    match run(|| ffi::exec(session, sql)) {
        Ok(r) => {
            unsafe { *out = Box::into_raw(Box::new(convert(r))) };
            0
        }
        Err(c) => c,
    }
}

/// Execute one statement with text parameters (`params[i] == NULL` is SQL NULL).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_exec_params(
    session: u64,
    sql: *const c_char,
    nparams: u32,
    params: *const *const c_char,
    out: *mut *mut PgaResult,
) -> i32 {
    if out.is_null() || (nparams > 0 && params.is_null()) {
        return fail("22023", "out/params must not be NULL");
    }
    let sql = match unsafe { str_arg(sql, "sql") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    let mut ps: Vec<Option<String>> = Vec::with_capacity(nparams as usize);
    for i in 0..nparams as usize {
        let p = unsafe { *params.add(i) };
        if p.is_null() {
            ps.push(None);
        } else {
            match unsafe { str_arg(p, "param") } {
                Ok(s) => ps.push(Some(s.to_string())),
                Err(c) => return c,
            }
        }
    }
    match run(|| ffi::exec_params(session, sql, &ps)) {
        Ok(r) => {
            unsafe { *out = Box::into_raw(Box::new(convert(vec![r]))) };
            0
        }
        Err(c) => c,
    }
}

/// Execute one statement with text parameters (`params[i] == NULL` is SQL NULL) and return the
/// result in the same JSON array format as `pga_exec_json` (free with `pga_string_free`); NULL on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_exec_params_json(
    session: u64,
    sql: *const c_char,
    nparams: u32,
    params: *const *const c_char,
) -> *mut c_char {
    if nparams > 0 && params.is_null() {
        fail("22023", "params must not be NULL");
        return std::ptr::null_mut();
    }
    let sql = match unsafe { str_arg(sql, "sql") } {
        Ok(s) => s,
        Err(_) => return std::ptr::null_mut(),
    };
    let mut ps: Vec<Option<String>> = Vec::with_capacity(nparams as usize);
    for i in 0..nparams as usize {
        let p = unsafe { *params.add(i) };
        if p.is_null() {
            ps.push(None);
        } else {
            match unsafe { str_arg(p, "param") } {
                Ok(s) => ps.push(Some(s.to_string())),
                Err(_) => return std::ptr::null_mut(),
            }
        }
    }
    match run(|| ffi::exec_params_json(session, sql, &ps)) {
        Ok(s) => cstring(&s).into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Execute and return the results as a JSON document (free with `pga_string_free`); NULL on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_exec_json(session: u64, sql: *const c_char) -> *mut c_char {
    let sql = match unsafe { str_arg(sql, "sql") } {
        Ok(s) => s,
        Err(_) => return std::ptr::null_mut(),
    };
    match run(|| ffi::exec_json(session, sql)) {
        Ok(s) => cstring(&s).into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_string_free(s: *mut c_char) {
    if !s.is_null() {
        drop(unsafe { CString::from_raw(s) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_free(r: *mut PgaResult) {
    if !r.is_null() {
        drop(unsafe { Box::from_raw(r) });
    }
}

fn stmt<'a>(r: *const PgaResult, i: u32) -> Option<&'a Stmt> {
    if r.is_null() {
        return None;
    }
    unsafe { &*r }.stmts.get(i as usize)
}

/// Number of statements in the result (0 for an empty query string).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_nstmts(r: *const PgaResult) -> u32 {
    if r.is_null() { 0 } else { unsafe { &*r }.stmts.len() as u32 }
}
/// Command tag, e.g. "SELECT 2", "INSERT 0 1". NULL if out of range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_tag(r: *const PgaResult, stmt_idx: u32) -> *const c_char {
    stmt(r, stmt_idx).map_or(std::ptr::null(), |s| s.tag.as_ptr())
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_ncols(r: *const PgaResult, stmt_idx: u32) -> u32 {
    stmt(r, stmt_idx).map_or(0, |s| s.columns.len() as u32)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_nrows(r: *const PgaResult, stmt_idx: u32) -> u32 {
    stmt(r, stmt_idx).map_or(0, |s| s.rows.len() as u32)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_colname(r: *const PgaResult, stmt_idx: u32, col: u32) -> *const c_char {
    stmt(r, stmt_idx).and_then(|s| s.columns.get(col as usize)).map_or(std::ptr::null(), |c| c.as_ptr())
}
/// Type OID of a column (0 if out of range).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_coltype(r: *const PgaResult, stmt_idx: u32, col: u32) -> u32 {
    stmt(r, stmt_idx).and_then(|s| s.type_oids.get(col as usize)).copied().unwrap_or(0)
}
/// Text value of a cell; NULL for SQL NULL or out of range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_value(r: *const PgaResult, stmt_idx: u32, row: u32, col: u32) -> *const c_char {
    stmt(r, stmt_idx)
        .and_then(|s| s.rows.get(row as usize))
        .and_then(|row| row.get(col as usize))
        .and_then(|v| v.as_ref())
        .map_or(std::ptr::null(), |c| c.as_ptr())
}

/// Transaction status: 'I' idle, 'T' in transaction, 'E' failed transaction; 0 on error.
#[unsafe(no_mangle)]
pub extern "C" fn pga_txn_status(session: u64) -> i32 {
    run(|| ffi::txn_status(session)).map_or(0, |b| b as i32)
}

#[unsafe(no_mangle)]
pub extern "C" fn pga_cancel(session: u64) -> i32 {
    run(|| ffi::cancel(session)).map_or_else(|c| c, |_| 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_create(db: u64, name: *const c_char, from: *const c_char) -> i32 {
    let name = match unsafe { str_arg(name, "name") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    let from = match unsafe { str_arg(from, "from") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    run(|| ffi::branch_create(db, name, from)).map_or_else(|c| c, |_| 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_delete(db: u64, name: *const c_char) -> i32 {
    let name = match unsafe { str_arg(name, "name") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    run(|| ffi::branch_delete(db, name)).map_or_else(|c| c, |_| 0)
}

/// Live branch names, newline-separated, valid until the next `pga_branch_list` call on this thread;
/// NULL on error.
#[unsafe(no_mangle)]
pub extern "C" fn pga_branch_list(db: u64) -> *const c_char {
    match run(|| ffi::branch_list(db)) {
        Ok(v) => SCRATCH.with(|s| {
            let c = cstring(&v.join("\n"));
            let mut slot = s.borrow_mut();
            *slot = Some(c);
            slot.as_ref().map_or(std::ptr::null(), |c| c.as_ptr())
        }),
        Err(_) => std::ptr::null(),
    }
}

/// Live branches and named snapshots as JSON (free with `pga_string_free`); NULL on error.
#[unsafe(no_mangle)]
pub extern "C" fn pga_branch_directory_json(db: u64) -> *mut c_char {
    match run(|| ffi::branch_directory_json(db)) {
        Ok(s) => cstring(&s).into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Create named snapshot `label` on `branch`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_snapshot_create(db: u64, branch: *const c_char, label: *const c_char) -> i32 {
    let branch = match unsafe { str_arg(branch, "branch") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    let label = match unsafe { str_arg(label, "label") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    run(|| ffi::snapshot_create(db, branch, label)).map_or_else(|c| c, |_| 0)
}

/// Fork a new branch `name` from snapshot `label` on `branch`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_from_snapshot(
    db: u64,
    name: *const c_char,
    branch: *const c_char,
    label: *const c_char,
) -> i32 {
    let name = match unsafe { str_arg(name, "name") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    let branch = match unsafe { str_arg(branch, "branch") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    let label = match unsafe { str_arg(label, "label") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    run(|| ffi::branch_from_snapshot(db, name, branch, label)).map_or_else(|c| c, |_| 0)
}

/// Schema diff of `name` against `against_or_null` (NULL = fork point) as JSON (free with
/// `pga_string_free`); NULL on error.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_diff_json(
    db: u64,
    name: *const c_char,
    against_or_null: *const c_char,
) -> *mut c_char {
    let name = match unsafe { str_arg(name, "name") } {
        Ok(s) => s,
        Err(_) => return std::ptr::null_mut(),
    };
    let against = if against_or_null.is_null() {
        None
    } else {
        match unsafe { str_arg(against_or_null, "against") } {
            Ok(s) => Some(s),
            Err(_) => return std::ptr::null_mut(),
        }
    };
    match run(|| ffi::branch_diff_json(db, name, against)) {
        Ok(s) => cstring(&s).into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Reset branch `name` to match the head of `to_branch`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_reset(db: u64, name: *const c_char, to_branch: *const c_char) -> i32 {
    let name = match unsafe { str_arg(name, "name") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    let to_branch = match unsafe { str_arg(to_branch, "to_branch") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    run(|| ffi::branch_reset(db, name, to_branch)).map_or_else(|c| c, |_| 0)
}

/// Rewind branch `name` to `to_or_null` (NULL = latest prior history point), saving the old head
/// as `undo_backup_or_null` (NULL = generated name).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_undo(
    db: u64,
    name: *const c_char,
    to_or_null: *const c_char,
    undo_backup_or_null: *const c_char,
) -> i32 {
    let name = match unsafe { str_arg(name, "name") } {
        Ok(s) => s,
        Err(c) => return c,
    };
    let to = if to_or_null.is_null() {
        None
    } else {
        match unsafe { str_arg(to_or_null, "to") } {
            Ok(s) => Some(s),
            Err(c) => return c,
        }
    };
    let undo_backup = if undo_backup_or_null.is_null() {
        None
    } else {
        match unsafe { str_arg(undo_backup_or_null, "undo_backup") } {
            Ok(s) => Some(s),
            Err(c) => return c,
        }
    };
    run(|| ffi::branch_undo(db, name, to, undo_backup)).map_or_else(|c| c, |_| 0)
}

/// Compact the database container in place.
#[unsafe(no_mangle)]
pub extern "C" fn pga_compact(db: u64) -> i32 {
    run(|| ffi::compact(db)).map_or_else(|c| c, |_| 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn take_owned_string(p: *mut c_char) -> String {
        assert!(!p.is_null(), "unexpected NULL string: {}", unsafe {
            CStr::from_ptr(pga_errmsg()).to_string_lossy()
        });
        let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
        unsafe { pga_string_free(p) };
        s
    }

    #[test]
    fn c_abi_branch_controls_params_and_compact() {
        let dir = tempfile::tempdir().unwrap();
        let path = cstring(&dir.path().join("ffi.pga").to_string_lossy());
        let mut db: u64 = 0;
        assert_eq!(unsafe { pga_open(path.as_ptr(), PGA_OPEN_CREATE, &mut db) }, 0);

        let mut sess: u64 = 0;
        assert_eq!(unsafe { pga_session_open(db, std::ptr::null(), std::ptr::null(), std::ptr::null(), &mut sess) }, 0);

        // pga_exec_params_json with text parameter and NULL.
        let sql = cstring("SELECT $1::int + 1 AS v, $2::text AS n");
        let p0 = cstring("41");
        let params = [p0.as_ptr(), std::ptr::null()];
        let json = unsafe { take_owned_string(pga_exec_params_json(sess, sql.as_ptr(), 2, params.as_ptr())) };
        assert!(json.contains("[\"42\",null]"), "json = {json}");
        // NULL params pointer with nparams > 0 fails cleanly with 22023.
        assert!(unsafe { pga_exec_params_json(sess, sql.as_ptr(), 1, std::ptr::null()) }.is_null());
        assert_eq!(unsafe { CStr::from_ptr(pga_errcode()) }.to_str().unwrap(), "22023");

        let setup = cstring("CREATE TABLE base_t(id int primary key); INSERT INTO base_t VALUES (1)");
        let _ = unsafe { take_owned_string(pga_exec_json(sess, setup.as_ptr())) };
        assert_eq!(pga_session_close(sess), 0);

        // Snapshot + branch from snapshot + directory JSON.
        let main = cstring("main");
        let snap = cstring("s1");
        let feat = cstring("feat");
        let restored = cstring("from-snap");
        assert_eq!(unsafe { pga_snapshot_create(db, main.as_ptr(), snap.as_ptr()) }, 0);
        assert_eq!(unsafe { pga_branch_from_snapshot(db, restored.as_ptr(), main.as_ptr(), snap.as_ptr()) }, 0);
        assert_eq!(unsafe { pga_branch_create(db, feat.as_ptr(), main.as_ptr()) }, 0);

        let dir_json = unsafe { take_owned_string(pga_branch_directory_json(db)) };
        assert!(dir_json.contains("\"label\":\"s1\""), "dir_json = {dir_json}");
        assert!(dir_json.contains("\"name\":\"from-snap\""), "dir_json = {dir_json}");

        // Modify feat and diff against main and fork point.
        let mut fsess: u64 = 0;
        assert_eq!(unsafe { pga_session_open(db, feat.as_ptr(), std::ptr::null(), std::ptr::null(), &mut fsess) }, 0);
        let ddl = cstring("CREATE TABLE extra_t(x int)");
        let _ = unsafe { take_owned_string(pga_exec_json(fsess, ddl.as_ptr())) };
        assert_eq!(pga_session_close(fsess), 0);

        let diff_fork = unsafe { take_owned_string(pga_branch_diff_json(db, feat.as_ptr(), std::ptr::null())) };
        assert!(diff_fork.contains("\"against\":null"), "diff_fork = {diff_fork}");
        assert!(diff_fork.contains("public.extra_t"), "diff_fork = {diff_fork}");

        let diff_main = unsafe { take_owned_string(pga_branch_diff_json(db, feat.as_ptr(), main.as_ptr())) };
        assert!(diff_main.contains("\"against\":\"main\""), "diff_main = {diff_main}");
        assert!(diff_main.contains("public.extra_t"), "diff_main = {diff_main}");

        // Undo feat back to main with explicit backup, then reset feat back to backup.
        let backup = cstring("feat-undo-bak");
        assert_eq!(unsafe { pga_branch_undo(db, feat.as_ptr(), main.as_ptr(), backup.as_ptr()) }, 0);
        let after_undo = unsafe { take_owned_string(pga_branch_diff_json(db, feat.as_ptr(), main.as_ptr())) };
        assert!(after_undo.contains("\"schema\":[]"), "after_undo = {after_undo}");

        assert_eq!(unsafe { pga_branch_reset(db, feat.as_ptr(), backup.as_ptr()) }, 0);
        let after_reset = unsafe { take_owned_string(pga_branch_diff_json(db, feat.as_ptr(), main.as_ptr())) };
        assert!(after_reset.contains("public.extra_t"), "after_reset = {after_reset}");

        // Auto-generated backup name (reverts auto-feat to its fork point).
        let auto_feat = cstring("auto-feat");
        assert_eq!(unsafe { pga_branch_create(db, auto_feat.as_ptr(), main.as_ptr()) }, 0);
        let mut afsess: u64 = 0;
        assert_eq!(unsafe { pga_session_open(db, auto_feat.as_ptr(), std::ptr::null(), std::ptr::null(), &mut afsess) }, 0);
        let addl = cstring("CREATE TABLE auto_t(y int)");
        let _ = unsafe { take_owned_string(pga_exec_json(afsess, addl.as_ptr())) };
        assert_eq!(pga_session_close(afsess), 0);
        assert_eq!(
            unsafe { pga_branch_undo(db, auto_feat.as_ptr(), std::ptr::null(), std::ptr::null()) },
            0,
            "undo failed: {} {}",
            unsafe { CStr::from_ptr(pga_errcode()).to_string_lossy() },
            unsafe { CStr::from_ptr(pga_errmsg()).to_string_lossy() }
        );
        let after_auto_undo = unsafe { take_owned_string(pga_branch_diff_json(db, auto_feat.as_ptr(), main.as_ptr())) };
        assert!(after_auto_undo.contains("\"schema\":[]"), "after_auto_undo = {after_auto_undo}");

        // After reset to feat-undo-bak, feat has no prior history left, so auto-undo reports 55000.
        assert_eq!(unsafe { pga_branch_undo(db, feat.as_ptr(), std::ptr::null(), std::ptr::null()) }, -1);
        assert_eq!(unsafe { CStr::from_ptr(pga_errcode()) }.to_str().unwrap(), "55000");
        assert_eq!(pga_compact(db), 0);

        // NULL safety checks.
        assert_eq!(unsafe { pga_branch_reset(db, std::ptr::null(), main.as_ptr()) }, -1);
        assert_eq!(unsafe { CStr::from_ptr(pga_errcode()) }.to_str().unwrap(), "22023");
        assert_eq!(unsafe { pga_snapshot_create(db, main.as_ptr(), std::ptr::null()) }, -1);
        assert!(unsafe { pga_branch_diff_json(db, std::ptr::null(), std::ptr::null()) }.is_null());

        assert_eq!(pga_close(db), 0);
    }
}
