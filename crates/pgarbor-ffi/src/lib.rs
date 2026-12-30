//! C ABI over `pgarbor::ffi` (lease API-15). Header: `include/pgarbor.h`.
//!
//! Conventions:
//! * Handles are `uint64_t`; 0 is never valid. They live in thread-local tables inside the engine, so a
//!   handle must only be used on the thread that created it.
//! * Functions return 0 on success and -1 on failure. On failure the per-thread "last error" is set and
//!   can be read with `pga_errcode`, `pga_errmsg`, `pga_errdetail`, `pga_errhint`. Returned `const char*`
//!   stay valid until the next `pga_*` call on the same thread. `LAST_ERROR` is cleared on entry to
//!   every fallible call.
//! * All strings are UTF-8, NUL-terminated. NULL/invalid-UTF-8 inputs yield error 22023/22021.
//! * No panic crosses the C ABI boundary.

use pgarbor::ffi::{self, FfiError, FfiResult};
use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};

pub const PGA_OPEN_CREATE: u32 = 1;
pub const PGA_OPEN_READONLY: u32 = 2;
pub const PGA_OPEN_MEMORY: u32 = 4;

/// Maximum parameter count accepted by `pga_exec_params*` (matches PG wire protocol `int16`/`u16` limit).
const MAX_PARAMS: u32 = 65_535;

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
    CString::new(s.replace('\0', "\u{FFFD}")).unwrap_or_default()
}

fn clear_error() {
    LAST_ERROR.with(|l| *l.borrow_mut() = LastError::default());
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

/// Run a fallible FFI call: clear stale `LAST_ERROR`, catch panics, and map errors to `LAST_ERROR`.
fn run<T>(body: impl FnOnce() -> Result<T, i32>) -> Result<T, i32> {
    match catch_unwind(AssertUnwindSafe(|| {
        clear_error();
        body()
    })) {
        Ok(res) => res,
        Err(_) => Err(fail("XX000", "internal error (panic in FFI layer)")),
    }
}

fn map_ffi<T>(res: Result<T, FfiError>) -> Result<T, i32> {
    res.map_err(|e| {
        set_error(&e);
        -1
    })
}

fn run_i32(body: impl FnOnce() -> Result<i32, i32>) -> i32 {
    run(body).unwrap_or_else(|c| c)
}

fn run_ptr<T>(body: impl FnOnce() -> Result<*mut T, i32>) -> *mut T {
    run(body).unwrap_or(std::ptr::null_mut())
}

fn run_const_ptr<T>(body: impl FnOnce() -> Result<*const T, i32>) -> *const T {
    run(body).unwrap_or(std::ptr::null())
}

fn run_accessor<T: Default>(body: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(body)).unwrap_or_default()
}

/// # Safety
/// If `p` is non-NULL, it must point to a valid NUL-terminated C string readable for `'a`.
unsafe fn str_arg<'a>(p: *const c_char, what: &str) -> Result<&'a str, i32> {
    if p.is_null() {
        return Err(fail("22023", &format!("{what} must not be NULL")));
    }
    // SAFETY: `p` was checked non-NULL above; caller guarantees it points to a valid
    // NUL-terminated C string readable for lifetime `'a`.
    match unsafe { CStr::from_ptr(p) }.to_str() {
        Ok(s) => Ok(s),
        Err(_) => Err(fail("22021", &format!("{what} is not valid UTF-8"))),
    }
}

/// # Safety
/// If `p` is non-NULL, it must point to a valid NUL-terminated C string readable for `'a`.
unsafe fn opt_str_arg<'a>(p: *const c_char, what: &str) -> Result<Option<&'a str>, i32> {
    if p.is_null() {
        Ok(None)
    } else {
        // SAFETY: `p` is non-NULL and caller guarantees it points to a valid NUL-terminated C string for `'a`.
        unsafe { str_arg(p, what) }.map(Some)
    }
}

/// # Safety
/// If `nparams > 0`, `params` must be non-NULL and point to `nparams` readable pointers, each
/// either NULL or a valid NUL-terminated UTF-8 C string.
unsafe fn parse_params(nparams: u32, params: *const *const c_char) -> Result<Vec<Option<String>>, i32> {
    if nparams > MAX_PARAMS {
        return Err(fail("22023", &format!("nparams ({nparams}) exceeds maximum of {MAX_PARAMS}")));
    }
    if nparams > 0 && params.is_null() {
        return Err(fail("22023", "params must not be NULL"));
    }
    let mut ps = Vec::with_capacity(nparams as usize);
    for i in 0..nparams as usize {
        // SAFETY: Caller guarantees `params` has `nparams` valid pointer entries.
        let s = unsafe { opt_str_arg(*params.add(i), "param") }?.map(str::to_owned);
        ps.push(s);
    }
    Ok(ps)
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
    catch_unwind(|| c"18.7".as_ptr()).unwrap_or(std::ptr::null())
}

/// SQLSTATE of the last failed call on this thread (empty string after success).
#[unsafe(no_mangle)]
pub extern "C" fn pga_errcode() -> *const c_char {
    catch_unwind(|| LAST_ERROR.with(|l| l.borrow().sqlstate.as_ptr())).unwrap_or(c"XX000".as_ptr())
}

/// Message of the last failed call on this thread (empty string after success).
#[unsafe(no_mangle)]
pub extern "C" fn pga_errmsg() -> *const c_char {
    catch_unwind(|| LAST_ERROR.with(|l| l.borrow().message.as_ptr())).unwrap_or(std::ptr::null())
}

/// NULL when there is no detail.
#[unsafe(no_mangle)]
pub extern "C" fn pga_errdetail() -> *const c_char {
    catch_unwind(|| LAST_ERROR.with(|l| l.borrow().detail.as_ref().map_or(std::ptr::null(), |d| d.as_ptr())))
        .unwrap_or(std::ptr::null())
}

/// NULL when there is no hint.
#[unsafe(no_mangle)]
pub extern "C" fn pga_errhint() -> *const c_char {
    catch_unwind(|| LAST_ERROR.with(|l| l.borrow().hint.as_ref().map_or(std::ptr::null(), |d| d.as_ptr())))
        .unwrap_or(std::ptr::null())
}

/// Open a database. `flags`: `PGA_OPEN_CREATE | PGA_OPEN_READONLY | PGA_OPEN_MEMORY`.
/// `path` may be NULL when `PGA_OPEN_MEMORY` is set. Writes the handle to `*out`.
///
/// # Safety
/// `out` must be non-NULL, aligned, and writable for one `u64`.
/// If `path` is non-NULL, it must be a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_open(path: *const c_char, flags: u32, out: *mut u64) -> i32 {
    run_i32(|| {
        if out.is_null() {
            return Err(fail("22023", "out must not be NULL"));
        }
        let path = if path.is_null() && (flags & PGA_OPEN_MEMORY) != 0 {
            ""
        } else {
            // SAFETY: Caller guarantees non-NULL `path` points to a valid NUL-terminated C string;
            // `str_arg` handles NULL by returning error 22023.
            unsafe { str_arg(path, "path") }?
        };
        let h = map_ffi(ffi::db_open(path, flags))?;
        // SAFETY: `out` was checked non-NULL above; caller guarantees it is aligned and writable for one `u64`.
        unsafe { *out = h };
        Ok(0)
    })
}

/// Close a database handle previously returned by `pga_open`.
#[unsafe(no_mangle)]
pub extern "C" fn pga_close(db: u64) -> i32 {
    run_i32(|| map_ffi(ffi::db_close(db)).map(|_| 0))
}

/// Open a session on `branch` (NULL = "main") as `user` (NULL = "postgres") on `dbname` (NULL = "postgres").
///
/// # Safety
/// `out` must be non-NULL, aligned, and writable for one `u64`.
/// Any non-NULL string pointer must be a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_session_open(
    db: u64,
    branch: *const c_char,
    user: *const c_char,
    dbname: *const c_char,
    out: *mut u64,
) -> i32 {
    run_i32(|| {
        if out.is_null() {
            return Err(fail("22023", "out must not be NULL"));
        }
        // SAFETY: Caller guarantees any non-NULL pointer among `branch`, `user`, `dbname` points to
        // a valid NUL-terminated C string for the duration of this call.
        let (branch, user, dbname) = unsafe {
            (
                opt_str_arg(branch, "branch")?.unwrap_or("main"),
                opt_str_arg(user, "user")?.unwrap_or("postgres"),
                opt_str_arg(dbname, "dbname")?.unwrap_or("postgres"),
            )
        };
        let h = map_ffi(ffi::session_open(db, branch, user, dbname))?;
        // SAFETY: `out` was checked non-NULL above; caller guarantees it is aligned and writable for one `u64`.
        unsafe { *out = h };
        Ok(0)
    })
}

/// Close a session handle previously returned by `pga_session_open`.
#[unsafe(no_mangle)]
pub extern "C" fn pga_session_close(session: u64) -> i32 {
    run_i32(|| map_ffi(ffi::session_close(session)).map(|_| 0))
}

/// Execute one or more statements (simple-query semantics). Free `*out` with `pga_result_free`.
///
/// # Safety
/// `sql` must be a valid NUL-terminated C string; `out` must be non-NULL, aligned, and writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_exec(session: u64, sql: *const c_char, out: *mut *mut PgaResult) -> i32 {
    run_i32(|| {
        if out.is_null() {
            return Err(fail("22023", "out must not be NULL"));
        }
        // SAFETY: Caller guarantees non-NULL `sql` points to a valid NUL-terminated C string for this call.
        let sql = unsafe { str_arg(sql, "sql") }?;
        let r = map_ffi(ffi::exec(session, sql))?;
        // SAFETY: `out` was checked non-NULL above; caller guarantees it is aligned and writable for one `*mut PgaResult`.
        unsafe { *out = Box::into_raw(Box::new(convert(r))) };
        Ok(0)
    })
}

/// Execute one statement with text parameters (`params[i] == NULL` is SQL NULL).
///
/// # Safety
/// `sql` must be a valid NUL-terminated C string; `out` must be non-NULL, aligned, and writable.
/// If `nparams > 0`, `params` must point to `nparams` readable pointers (NULL or NUL-terminated C strings).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_exec_params(
    session: u64,
    sql: *const c_char,
    nparams: u32,
    params: *const *const c_char,
    out: *mut *mut PgaResult,
) -> i32 {
    run_i32(|| {
        if out.is_null() {
            return Err(fail("22023", "out must not be NULL"));
        }
        // SAFETY: Caller guarantees non-NULL `sql` points to a valid NUL-terminated C string for this call.
        let sql = unsafe { str_arg(sql, "sql") }?;
        // SAFETY: Caller guarantees that if `nparams > 0`, `params` points to `nparams` readable pointers
        // that are each NULL or a valid NUL-terminated C string.
        let ps = unsafe { parse_params(nparams, params) }?;
        let r = map_ffi(ffi::exec_params(session, sql, &ps))?;
        // SAFETY: `out` was checked non-NULL above; caller guarantees it is aligned and writable for one `*mut PgaResult`.
        unsafe { *out = Box::into_raw(Box::new(convert(vec![r]))) };
        Ok(0)
    })
}

/// Execute one statement with text parameters and return JSON (free with `pga_string_free`); NULL on error.
///
/// # Safety
/// `sql` must be a valid NUL-terminated C string.
/// If `nparams > 0`, `params` must point to `nparams` readable pointers (NULL or NUL-terminated C strings).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_exec_params_json(
    session: u64,
    sql: *const c_char,
    nparams: u32,
    params: *const *const c_char,
) -> *mut c_char {
    run_ptr(|| {
        // SAFETY: Caller guarantees non-NULL `sql` points to a valid NUL-terminated C string for this call.
        let sql = unsafe { str_arg(sql, "sql") }?;
        // SAFETY: Caller guarantees that if `nparams > 0`, `params` points to `nparams` readable pointers
        // that are each NULL or a valid NUL-terminated C string.
        let ps = unsafe { parse_params(nparams, params) }?;
        let s = map_ffi(ffi::exec_params_json(session, sql, &ps))?;
        Ok(cstring(&s).into_raw())
    })
}

/// Execute and return the results as a JSON document (free with `pga_string_free`); NULL on error.
///
/// # Safety
/// `sql` must be a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_exec_json(session: u64, sql: *const c_char) -> *mut c_char {
    run_ptr(|| {
        // SAFETY: Caller guarantees non-NULL `sql` points to a valid NUL-terminated C string for this call.
        let sql = unsafe { str_arg(sql, "sql") }?;
        let s = map_ffi(ffi::exec_json(session, sql))?;
        Ok(cstring(&s).into_raw())
    })
}

/// Free a string previously returned by a `pga_*_json` function. No-op on NULL.
///
/// # Safety
/// `s` must be NULL or a pointer previously returned by this library and not yet freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_string_free(s: *mut c_char) {
    let _ = catch_unwind(|| {
        if !s.is_null() {
            // SAFETY: `s` is non-NULL; caller guarantees it came from `CString::into_raw` in this
            // library and has not yet been freed.
            drop(unsafe { CString::from_raw(s) });
        }
    });
}

/// Free a result set previously returned by `pga_exec` or `pga_exec_params`. No-op on NULL.
///
/// # Safety
/// `r` must be NULL or a pointer previously returned by this library and not yet freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_free(r: *mut PgaResult) {
    let _ = catch_unwind(|| {
        if !r.is_null() {
            // SAFETY: `r` is non-NULL; caller guarantees it came from `Box::into_raw` in this
            // library and has not yet been freed.
            drop(unsafe { Box::from_raw(r) });
        }
    });
}

fn stmt<'a>(r: *const PgaResult, i: u32) -> Option<&'a Stmt> {
    if r.is_null() {
        None
    } else {
        // SAFETY: Only called by `pga_result_*` functions whose callers guarantee non-NULL `r`
        // points to a live, properly aligned `PgaResult`.
        unsafe { &*r }.stmts.get(i as usize)
    }
}

/// Number of statements in the result (0 for NULL or empty query string).
///
/// # Safety
/// `r` must be NULL or a valid pointer to a live `PgaResult`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_nstmts(r: *const PgaResult) -> u32 {
    run_accessor(|| {
        if r.is_null() {
            0
        } else {
            // SAFETY: `r` is non-NULL; caller guarantees it points to a live, properly aligned `PgaResult`.
            unsafe { &*r }.stmts.len() as u32
        }
    })
}

/// Command tag, e.g. "SELECT 2", "INSERT 0 1". NULL if out of range.
///
/// # Safety
/// `r` must be NULL or a valid pointer to a live `PgaResult`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_tag(r: *const PgaResult, stmt_idx: u32) -> *const c_char {
    run_accessor(|| stmt(r, stmt_idx).map_or(std::ptr::null(), |s| s.tag.as_ptr()))
}

/// Number of columns in statement `stmt_idx` (0 if out of range).
///
/// # Safety
/// `r` must be NULL or a valid pointer to a live `PgaResult`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_ncols(r: *const PgaResult, stmt_idx: u32) -> u32 {
    run_accessor(|| stmt(r, stmt_idx).map_or(0, |s| s.columns.len() as u32))
}

/// Number of rows in statement `stmt_idx` (0 if out of range).
///
/// # Safety
/// `r` must be NULL or a valid pointer to a live `PgaResult`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_nrows(r: *const PgaResult, stmt_idx: u32) -> u32 {
    run_accessor(|| stmt(r, stmt_idx).map_or(0, |s| s.rows.len() as u32))
}

/// Column name at `col` (NULL if out of range).
///
/// # Safety
/// `r` must be NULL or a valid pointer to a live `PgaResult`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_colname(r: *const PgaResult, stmt_idx: u32, col: u32) -> *const c_char {
    run_accessor(|| stmt(r, stmt_idx).and_then(|s| s.columns.get(col as usize)).map_or(std::ptr::null(), |c| c.as_ptr()))
}

/// Type OID of a column (0 if out of range).
///
/// # Safety
/// `r` must be NULL or a valid pointer to a live `PgaResult`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_coltype(r: *const PgaResult, stmt_idx: u32, col: u32) -> u32 {
    run_accessor(|| stmt(r, stmt_idx).and_then(|s| s.type_oids.get(col as usize)).copied().unwrap_or(0))
}

/// Text value of a cell; NULL for SQL NULL or out of range.
///
/// # Safety
/// `r` must be NULL or a valid pointer to a live `PgaResult`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_result_value(r: *const PgaResult, stmt_idx: u32, row: u32, col: u32) -> *const c_char {
    run_accessor(|| {
        stmt(r, stmt_idx)
            .and_then(|s| s.rows.get(row as usize))
            .and_then(|row| row.get(col as usize))
            .and_then(|v| v.as_ref())
            .map_or(std::ptr::null(), |c| c.as_ptr())
    })
}

/// Transaction status: 'I' idle, 'T' in transaction, 'E' failed transaction; 0 on error.
#[unsafe(no_mangle)]
pub extern "C" fn pga_txn_status(session: u64) -> i32 {
    run(|| map_ffi(ffi::txn_status(session)).map(|b| b as i32)).unwrap_or(0)
}

/// Cancel an in-flight query on `session`.
#[unsafe(no_mangle)]
pub extern "C" fn pga_cancel(session: u64) -> i32 {
    run_i32(|| map_ffi(ffi::cancel(session)).map(|_| 0))
}

/// Create branch `name` forked from `from`.
///
/// # Safety
/// `name` and `from` must be valid NUL-terminated C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_create(db: u64, name: *const c_char, from: *const c_char) -> i32 {
    run_i32(|| {
        // SAFETY: Caller guarantees non-NULL `name` points to a valid NUL-terminated C string for this call.
        let name = unsafe { str_arg(name, "name") }?;
        // SAFETY: Caller guarantees non-NULL `from` points to a valid NUL-terminated C string for this call.
        let from = unsafe { str_arg(from, "from") }?;
        map_ffi(ffi::branch_create(db, name, from)).map(|_| 0)
    })
}

/// Delete branch `name`.
///
/// # Safety
/// `name` must be a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_delete(db: u64, name: *const c_char) -> i32 {
    run_i32(|| {
        // SAFETY: Caller guarantees non-NULL `name` points to a valid NUL-terminated C string for this call.
        let name = unsafe { str_arg(name, "name") }?;
        map_ffi(ffi::branch_delete(db, name)).map(|_| 0)
    })
}

/// Live branch names, newline-separated, valid until the next `pga_branch_list` call on this thread; NULL on error.
#[unsafe(no_mangle)]
pub extern "C" fn pga_branch_list(db: u64) -> *const c_char {
    run_const_ptr(|| {
        let v = map_ffi(ffi::branch_list(db))?;
        Ok(SCRATCH.with(|s| {
            let c = cstring(&v.join("\n"));
            let mut slot = s.borrow_mut();
            *slot = Some(c);
            slot.as_ref().map_or(std::ptr::null(), |c| c.as_ptr())
        }))
    })
}

/// Live branches and named snapshots as JSON (free with `pga_string_free`); NULL on error.
#[unsafe(no_mangle)]
pub extern "C" fn pga_branch_directory_json(db: u64) -> *mut c_char {
    run_ptr(|| map_ffi(ffi::branch_directory_json(db)).map(|s| cstring(&s).into_raw()))
}

/// Create named snapshot `label` on `branch`.
///
/// # Safety
/// `branch` and `label` must be valid NUL-terminated C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_snapshot_create(db: u64, branch: *const c_char, label: *const c_char) -> i32 {
    run_i32(|| {
        // SAFETY: Caller guarantees non-NULL `branch` points to a valid NUL-terminated C string for this call.
        let branch = unsafe { str_arg(branch, "branch") }?;
        // SAFETY: Caller guarantees non-NULL `label` points to a valid NUL-terminated C string for this call.
        let label = unsafe { str_arg(label, "label") }?;
        map_ffi(ffi::snapshot_create(db, branch, label)).map(|_| 0)
    })
}

/// Fork a new branch `name` from snapshot `label` on `branch`.
///
/// # Safety
/// `name`, `branch`, and `label` must be valid NUL-terminated C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_from_snapshot(
    db: u64,
    name: *const c_char,
    branch: *const c_char,
    label: *const c_char,
) -> i32 {
    run_i32(|| {
        // SAFETY: Caller guarantees non-NULL `name` points to a valid NUL-terminated C string for this call.
        let name = unsafe { str_arg(name, "name") }?;
        // SAFETY: Caller guarantees non-NULL `branch` points to a valid NUL-terminated C string for this call.
        let branch = unsafe { str_arg(branch, "branch") }?;
        // SAFETY: Caller guarantees non-NULL `label` points to a valid NUL-terminated C string for this call.
        let label = unsafe { str_arg(label, "label") }?;
        map_ffi(ffi::branch_from_snapshot(db, name, branch, label)).map(|_| 0)
    })
}

/// Schema diff of `name` against `against_or_null` (NULL = fork point) as JSON (free with `pga_string_free`); NULL on error.
///
/// # Safety
/// `name` must be a valid NUL-terminated C string; `against_or_null` must be NULL or a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_diff_json(
    db: u64,
    name: *const c_char,
    against_or_null: *const c_char,
) -> *mut c_char {
    run_ptr(|| {
        // SAFETY: Caller guarantees non-NULL `name` points to a valid NUL-terminated C string for this call.
        let name = unsafe { str_arg(name, "name") }?;
        // SAFETY: Caller guarantees `against_or_null` is NULL or a valid NUL-terminated C string for this call.
        let against = unsafe { opt_str_arg(against_or_null, "against") }?;
        map_ffi(ffi::branch_diff_json(db, name, against)).map(|s| cstring(&s).into_raw())
    })
}

/// Reset branch `name` to match the head of `to_branch`.
///
/// # Safety
/// `name` and `to_branch` must be valid NUL-terminated C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_reset(db: u64, name: *const c_char, to_branch: *const c_char) -> i32 {
    run_i32(|| {
        // SAFETY: Caller guarantees non-NULL `name` points to a valid NUL-terminated C string for this call.
        let name = unsafe { str_arg(name, "name") }?;
        // SAFETY: Caller guarantees non-NULL `to_branch` points to a valid NUL-terminated C string for this call.
        let to_branch = unsafe { str_arg(to_branch, "to_branch") }?;
        map_ffi(ffi::branch_reset(db, name, to_branch)).map(|_| 0)
    })
}

/// Rewind branch `name` to `to_or_null` (NULL = latest prior history point), saving the old head
/// as `undo_backup_or_null` (NULL = generated name).
///
/// # Safety
/// `name` must be a valid NUL-terminated C string; optional pointers must be NULL or valid NUL-terminated C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pga_branch_undo(
    db: u64,
    name: *const c_char,
    to_or_null: *const c_char,
    undo_backup_or_null: *const c_char,
) -> i32 {
    run_i32(|| {
        // SAFETY: Caller guarantees non-NULL `name` points to a valid NUL-terminated C string for this call.
        let name = unsafe { str_arg(name, "name") }?;
        // SAFETY: Caller guarantees `to_or_null` is NULL or a valid NUL-terminated C string for this call.
        let to = unsafe { opt_str_arg(to_or_null, "to") }?;
        // SAFETY: Caller guarantees `undo_backup_or_null` is NULL or a valid NUL-terminated C string for this call.
        let undo_backup = unsafe { opt_str_arg(undo_backup_or_null, "undo_backup") }?;
        map_ffi(ffi::branch_undo(db, name, to, undo_backup)).map(|_| 0)
    })
}

/// Compact the database container in place.
#[unsafe(no_mangle)]
pub extern "C" fn pga_compact(db: u64) -> i32 {
    run_i32(|| map_ffi(ffi::compact(db)).map(|_| 0))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
