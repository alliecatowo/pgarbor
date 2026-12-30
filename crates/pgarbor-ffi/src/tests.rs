use super::*;

unsafe fn take_owned_string(p: *mut c_char) -> String {
    if p.is_null() {
        // SAFETY: `pga_errmsg()` returns a valid NUL-terminated C string in thread-local `LAST_ERROR`
        // and no other `pga_*` call runs while the borrow lives.
        let msg = unsafe { CStr::from_ptr(pga_errmsg()) }.to_string_lossy();
        panic!("unexpected NULL string: {msg}");
    }
    // SAFETY: `p` is non-NULL; caller guarantees it is an owned, NUL-terminated C string from `pga_*_json`.
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    // SAFETY: `p` was allocated by `CString::into_raw` in this library and has not yet been freed.
    unsafe { pga_string_free(p) };
    s
}

fn errcode() -> String {
    // SAFETY: `pga_errcode()` returns a valid NUL-terminated C string in thread-local `LAST_ERROR`
    // (or static `"XX000"`) and no other `pga_*` call runs during `to_str()`.
    unsafe { CStr::from_ptr(pga_errcode()) }.to_str().unwrap().to_owned()
}

#[test]
fn hostile_null_oversized_nparams_and_last_error_clearing() {
    let mut mem_db: u64 = 0;
    let mut sess: u64 = 0;
    let mut res: *mut PgaResult = std::ptr::null_mut();
    let sql = cstring("SELECT $1");
    let bad_utf8 = [0xffu8, 0xfeu8, 0u8];
    // SAFETY: `sql` and `bad_utf8` are live NUL-terminated byte buffers for the block, `mem_db`/`sess`/`res`
    // are valid writable stack locals, and intentional NULL pointers exercise `pga_*` validation paths.
    unsafe {
        // pga_open(NULL, PGA_OPEN_MEMORY) succeeds; pga_open(NULL, 0) fails with 22023.
        assert_eq!(pga_open(std::ptr::null(), 0, &mut mem_db), -1);
        assert_eq!(errcode(), "22023");
        assert_eq!(pga_open(std::ptr::null(), PGA_OPEN_MEMORY, &mut mem_db), 0);
        // LAST_ERROR must be cleared on success.
        assert_eq!(errcode(), "");

        // Null `out` pointer rejected cleanly.
        assert_eq!(pga_open(std::ptr::null(), PGA_OPEN_MEMORY, std::ptr::null_mut()), -1);
        assert_eq!(errcode(), "22023");

        assert_eq!(pga_session_open(mem_db, std::ptr::null(), std::ptr::null(), std::ptr::null(), &mut sess), 0);
        assert_eq!(errcode(), "");

        // Oversized and negative-as-u32 nparams must fail cleanly without OOM/panic.
        for bad_n in [MAX_PARAMS + 1, 1_000_000_000, (-1i32) as u32] {
            assert_eq!(pga_exec_params(sess, sql.as_ptr(), bad_n, std::ptr::null(), &mut res), -1);
            assert_eq!(errcode(), "22023");
            assert!(res.is_null());
            assert!(pga_exec_params_json(sess, sql.as_ptr(), bad_n, std::ptr::null()).is_null());
            assert_eq!(errcode(), "22023");
        }

        // NULL sql / out pointers fail cleanly.
        assert_eq!(pga_exec(sess, std::ptr::null(), &mut res), -1);
        assert_eq!(errcode(), "22023");
        assert_eq!(pga_exec(sess, sql.as_ptr(), std::ptr::null_mut()), -1);
        assert_eq!(errcode(), "22023");

        // Invalid UTF-8 yields 22021.
        assert_eq!(pga_exec(sess, bad_utf8.as_ptr().cast(), &mut res), -1);
        assert_eq!(errcode(), "22021");

        // Null result accessors are safe and return 0 / NULL.
        assert_eq!(pga_result_nstmts(std::ptr::null()), 0);
        assert_eq!(pga_result_ncols(std::ptr::null(), 0), 0);
        assert_eq!(pga_result_nrows(std::ptr::null(), 0), 0);
        assert_eq!(pga_result_coltype(std::ptr::null(), 0, 0), 0);
        assert!(pga_result_tag(std::ptr::null(), 0).is_null());
        assert!(pga_result_colname(std::ptr::null(), 0, 0).is_null());
        assert!(pga_result_value(std::ptr::null(), 0, 0, 0).is_null());
    }

    // Panic inside run_i32 is caught and translated to XX000.
    assert_eq!(run_i32(|| panic!("boom")), -1);
    assert_eq!(errcode(), "XX000");

    // Subsequent successful call clears LAST_ERROR.
    assert_eq!(pga_session_close(sess), 0);
    assert_eq!(errcode(), "");
    assert_eq!(pga_close(mem_db), 0);
    assert_eq!(errcode(), "");
}

#[test]
fn c_abi_branch_controls_params_and_compact() {
    let dir = tempfile::tempdir().unwrap();
    let path = cstring(&dir.path().join("ffi.pga").to_string_lossy());
    let mut db: u64 = 0;
    // SAFETY: `path` is a live `CString` and `&mut db` is a valid writable `u64`.
    assert_eq!(unsafe { pga_open(path.as_ptr(), PGA_OPEN_CREATE, &mut db) }, 0);

    let mut sess: u64 = 0;
    // SAFETY: optional string args are NULL and `&mut sess` is a valid writable `u64`.
    assert_eq!(unsafe { pga_session_open(db, std::ptr::null(), std::ptr::null(), std::ptr::null(), &mut sess) }, 0);

    let sql = cstring("SELECT $1::int + 1 AS v, $2::text AS n");
    let p0 = cstring("41");
    let params = [p0.as_ptr(), std::ptr::null()];
    // SAFETY: `sql` and `p0` are live `CString`s, `params` holds 2 readable pointers, and the returned string is owned by `take_owned_string`.
    let json = unsafe { take_owned_string(pga_exec_params_json(sess, sql.as_ptr(), 2, params.as_ptr())) };
    assert!(json.contains("[\"42\",null]"), "json = {json}");
    // SAFETY: `sql` is a live `CString`; NULL `params` with `nparams = 1` is tested for 22023 rejection.
    assert!(unsafe { pga_exec_params_json(sess, sql.as_ptr(), 1, std::ptr::null()) }.is_null());
    assert_eq!(errcode(), "22023");

    let setup = cstring("CREATE TABLE base_t(id int primary key); INSERT INTO base_t VALUES (1)");
    // SAFETY: `setup` is a live `CString` and the returned JSON string is owned by `take_owned_string`.
    let _ = unsafe { take_owned_string(pga_exec_json(sess, setup.as_ptr())) };
    assert_eq!(pga_session_close(sess), 0);

    let main = cstring("main");
    let snap = cstring("s1");
    let feat = cstring("feat");
    let restored = cstring("from-snap");
    // SAFETY: `main` and `snap` are live `CString`s.
    assert_eq!(unsafe { pga_snapshot_create(db, main.as_ptr(), snap.as_ptr()) }, 0);
    // SAFETY: `restored`, `main`, and `snap` are live `CString`s.
    assert_eq!(unsafe { pga_branch_from_snapshot(db, restored.as_ptr(), main.as_ptr(), snap.as_ptr()) }, 0);
    // SAFETY: `feat` and `main` are live `CString`s.
    assert_eq!(unsafe { pga_branch_create(db, feat.as_ptr(), main.as_ptr()) }, 0);

    // SAFETY: `pga_branch_directory_json` returns an owned heap `CString` (or NULL) consumed by `take_owned_string`.
    let dir_json = unsafe { take_owned_string(pga_branch_directory_json(db)) };
    assert!(dir_json.contains("\"label\":\"s1\""), "dir_json = {dir_json}");
    assert!(dir_json.contains("\"name\":\"from-snap\""), "dir_json = {dir_json}");

    let mut fsess: u64 = 0;
    // SAFETY: `feat` is a live `CString`, optional args are NULL, and `&mut fsess` is a valid writable `u64`.
    assert_eq!(unsafe { pga_session_open(db, feat.as_ptr(), std::ptr::null(), std::ptr::null(), &mut fsess) }, 0);
    let ddl = cstring("CREATE TABLE extra_t(x int)");
    // SAFETY: `ddl` is a live `CString` and the returned JSON string is owned by `take_owned_string`.
    let _ = unsafe { take_owned_string(pga_exec_json(fsess, ddl.as_ptr())) };
    assert_eq!(pga_session_close(fsess), 0);

    // SAFETY: `feat` is a live `CString`, `against` is NULL, and the returned JSON string is owned by `take_owned_string`.
    let diff_fork = unsafe { take_owned_string(pga_branch_diff_json(db, feat.as_ptr(), std::ptr::null())) };
    assert!(diff_fork.contains("\"against\":null"), "diff_fork = {diff_fork}");
    assert!(diff_fork.contains("public.extra_t"), "diff_fork = {diff_fork}");

    // SAFETY: `feat` and `main` are live `CString`s and the returned JSON string is owned by `take_owned_string`.
    let diff_main = unsafe { take_owned_string(pga_branch_diff_json(db, feat.as_ptr(), main.as_ptr())) };
    assert!(diff_main.contains("\"against\":\"main\""), "diff_main = {diff_main}");
    assert!(diff_main.contains("public.extra_t"), "diff_main = {diff_main}");

    let backup = cstring("feat-undo-bak");
    // SAFETY: `feat`, `main`, and `backup` are live `CString`s.
    assert_eq!(unsafe { pga_branch_undo(db, feat.as_ptr(), main.as_ptr(), backup.as_ptr()) }, 0);
    // SAFETY: `feat` and `main` are live `CString`s and the returned JSON string is owned by `take_owned_string`.
    let after_undo = unsafe { take_owned_string(pga_branch_diff_json(db, feat.as_ptr(), main.as_ptr())) };
    assert!(after_undo.contains("\"schema\":[]"), "after_undo = {after_undo}");

    // SAFETY: `feat` and `backup` are live `CString`s.
    assert_eq!(unsafe { pga_branch_reset(db, feat.as_ptr(), backup.as_ptr()) }, 0);
    // SAFETY: `feat` and `main` are live `CString`s and the returned JSON string is owned by `take_owned_string`.
    let after_reset = unsafe { take_owned_string(pga_branch_diff_json(db, feat.as_ptr(), main.as_ptr())) };
    assert!(after_reset.contains("public.extra_t"), "after_reset = {after_reset}");

    let auto_feat = cstring("auto-feat");
    // SAFETY: `auto_feat` and `main` are live `CString`s.
    assert_eq!(unsafe { pga_branch_create(db, auto_feat.as_ptr(), main.as_ptr()) }, 0);
    let mut afsess: u64 = 0;
    // SAFETY: `auto_feat` is a live `CString`, optional args are NULL, and `&mut afsess` is a valid writable `u64`.
    assert_eq!(unsafe { pga_session_open(db, auto_feat.as_ptr(), std::ptr::null(), std::ptr::null(), &mut afsess) }, 0);
    let addl = cstring("CREATE TABLE auto_t(y int)");
    // SAFETY: `addl` is a live `CString` and the returned JSON string is owned by `take_owned_string`.
    let _ = unsafe { take_owned_string(pga_exec_json(afsess, addl.as_ptr())) };
    assert_eq!(pga_session_close(afsess), 0);
    // SAFETY: `auto_feat` is a live `CString` and optional args are NULL.
    assert_eq!(unsafe { pga_branch_undo(db, auto_feat.as_ptr(), std::ptr::null(), std::ptr::null()) }, 0);
    // SAFETY: `auto_feat` and `main` are live `CString`s and the returned JSON string is owned by `take_owned_string`.
    let after_auto_undo = unsafe { take_owned_string(pga_branch_diff_json(db, auto_feat.as_ptr(), main.as_ptr())) };
    assert!(after_auto_undo.contains("\"schema\":[]"), "after_auto_undo = {after_auto_undo}");

    // SAFETY: `feat` is a live `CString` and optional args are NULL.
    assert_eq!(unsafe { pga_branch_undo(db, feat.as_ptr(), std::ptr::null(), std::ptr::null()) }, -1);
    assert_eq!(errcode(), "55000");
    assert_eq!(pga_compact(db), 0);
    assert_eq!(errcode(), "");

    // SAFETY: `main` is a live `CString`; NULL `name` is tested for 22023 rejection.
    assert_eq!(unsafe { pga_branch_reset(db, std::ptr::null(), main.as_ptr()) }, -1);
    assert_eq!(errcode(), "22023");
    // SAFETY: `main` is a live `CString`; NULL `label` is tested for 22023 rejection.
    assert_eq!(unsafe { pga_snapshot_create(db, main.as_ptr(), std::ptr::null()) }, -1);
    // SAFETY: NULL `name` and `against` are tested for NULL return on invalid input.
    assert!(unsafe { pga_branch_diff_json(db, std::ptr::null(), std::ptr::null()) }.is_null());

    assert_eq!(pga_close(db), 0);
}
