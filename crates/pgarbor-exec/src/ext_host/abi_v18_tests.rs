//! End-to-end tests for RFC 003 Milestone 3 PG 18 ABI and opt-in host gate.

use std::path::Path;
use std::process::Command;
use std::thread;

use pgarbor_common::{PgError, Result, SqlState};

use crate::ext_host::loader::{ext_host_enabled_from, platform_dlsuffix};
use crate::ext_host::protocol::{
    read_frame, write_frame, HookRegistry, HostReply, HostRequest, DEFAULT_MAX_FRAME_BYTES,
};
use crate::ext_host::worker::HostClient;

#[test]
fn spawned_c_host_e2e_abi_v18_and_gate() -> Result<()> {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let host_src_dir = workspace_root.join("tools/pgarbor-pg-host");
    let build_dir = tempfile::Builder::new()
        .prefix("pgh-abi18-")
        .tempdir()
        .map_err(|e| PgError::internal(format!("failed to create build tempdir: {e}")))?;

    let make_status = Command::new("make")
        .arg("-C")
        .arg(&host_src_dir)
        .arg(format!("BUILD_DIR={}", build_dir.path().display()))
        .status()
        .map_err(|e| PgError::internal(format!("failed to run make: {e}")))?;
    assert!(make_status.success(), "make failed with status {make_status}");

    let dlsuffix = platform_dlsuffix();
    let host_bin = build_dir.path().join("pgarbor-pg-host");
    let host_bin_str = host_bin.to_string_lossy().to_string();
    let abi_ext = build_dir.path().join(format!("abi_v18_ext{dlsuffix}"));
    let abi_path = abi_ext.to_string_lossy().to_string();
    let libdir = build_dir.path().to_string_lossy().to_string();

    // Opt-in gate is strictly OFF by default even when the binary exists.
    assert_eq!(ext_host_enabled_from(None, Some(&host_bin_str)), None);
    assert_eq!(ext_host_enabled_from(Some("0"), Some(&host_bin_str)), None);
    let enabled_bin = ext_host_enabled_from(Some("1"), Some(&host_bin_str))
        .ok_or_else(|| PgError::internal("expected ext_host_enabled_from to return Some"))?;
    let expected_bin = std::fs::canonicalize(&host_bin)
        .map_err(|e| PgError::internal(format!("canonicalize failed: {e}")))?;
    assert_eq!(enabled_bin, expected_bin);

    let mut host = HostClient::spawn(
        &enabled_bin,
        DEFAULT_MAX_FRAME_BYTES,
        HookRegistry::fail_closed_default(),
    )?;

    // Load abi_v18_ext (_PG_init registers abi_v18.greeting via DefineCustomStringVariable).
    host.client_mut().load(&abi_path, &libdir)?;

    // 1. Default GUC bootValue + set_guc update.
    let guc_default = host.client_mut().call_with_spi(
        &abi_path,
        "read_guc",
        vec![],
        1,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(guc_default.as_deref(), Some("hello"));
    host.client_mut().set_guc("abi_v18.greeting", "hi")?;

    // 2. Per-call arena + palloc0/repalloc + varlena/text round-trip.
    let rt = host.client_mut().call_with_spi(
        &abi_path,
        "arena_text_roundtrip",
        vec![Some("pg18".to_string())],
        2,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(rt.as_deref(), Some("hi:pg18"));

    // 3. Caught PG_TRY / PG_CATCH + FlushErrorState recovery.
    let recovered = host.client_mut().call_with_spi(
        &abi_path,
        "try_catch_recover",
        vec![Some("oops".to_string())],
        3,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(recovered.as_deref(), Some("recovered:oops"));

    // 4. Overflow-checked multiplication raises catchable ERRCODE_OUT_OF_MEMORY.
    let overflow = host.client_mut().call_with_spi(
        &abi_path,
        "alloc_overflow",
        vec![],
        4,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(overflow.as_deref(), Some("overflow_caught"));

    // 5. PG_RE_THROW propagates cleanly out of nested PG_TRY.
    let Err(rethrow_err) = host.client_mut().call_with_spi(
        &abi_path,
        "rethrow_error",
        vec![Some("inner".to_string())],
        5,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    ) else {
        return Err(PgError::internal("expected rethrown error"));
    };
    assert_eq!(rethrow_err.sqlstate, SqlState::DATA_EXCEPTION);
    assert_eq!(rethrow_err.message, "rethrow:inner");

    // 6. Uncaught ereport(ERROR, ...) propagates cleanly without crashing or poisoning worker.
    verify_abi_v18_errors_and_gucs(&mut host, &abi_path)?;
    // 11. Subsequent call on the SAME worker still succeeds cleanly.
    let after_err = host.client_mut().call_with_spi(
        &abi_path,
        "arena_text_roundtrip",
        vec![Some("still_alive".to_string())],
        14,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(after_err.as_deref(), Some("hi:still_alive"));

    // 12. Clean shutdown.
    let status = host.shutdown()?;
    assert!(status.success(), "host exited with non-zero status: {status}");
    drop(build_dir);
    Ok(())
}

fn verify_abi_v18_errors_and_gucs(
    host: &mut crate::ext_host::worker::SpawnedHost,
    abi_path: &str,
) -> Result<()> {
    let Err(err) = host.client_mut().call_with_spi(
        &abi_path,
        "uncaught_error",
        vec![Some("kaboom".to_string())],
        6,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    ) else {
        return Err(PgError::internal("expected uncaught error"));
    };
    assert_eq!(err.sqlstate, SqlState::DATA_EXCEPTION);
    assert_eq!(err.message, "boom:kaboom");
    assert_eq!(err.detail.as_deref(), Some("detail text"));
    assert_eq!(err.hint.as_deref(), Some("hint text"));

    // 7. Nested error stack preserves active exception across NOTICE/WARNING inside PG_CATCH.
    let mut notices = Vec::new();
    let Err(nested_err) = host.client_mut().call_with_spi(
        &abi_path,
        "nested_error_stack_rethrow",
        vec![],
        7,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |st, msg, _d, _h| notices.push((st.to_string(), msg.to_string())),
    ) else {
        return Err(PgError::internal("expected nested rethrown error"));
    };
    assert_eq!(nested_err.sqlstate, SqlState::DATA_EXCEPTION);
    assert_eq!(nested_err.message, "outer:original");
    assert_eq!(nested_err.detail.as_deref(), Some("outer detail"));
    assert_eq!(nested_err.hint.as_deref(), Some("outer hint"));
    assert_eq!(
        notices,
        vec![
            ("00000".to_string(), "notice inside catch".to_string()),
            ("01000".to_string(), "warning inside catch".to_string()),
        ]
    );

    // 8. PGARBOR_RET_TEXT rejects embedded NUL byte with SQLSTATE 22021.
    let Err(nul_err) = host.client_mut().call_with_spi(
        &abi_path,
        "return_text_with_nul",
        vec![],
        8,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    ) else {
        return Err(PgError::internal("expected 22021 for embedded NUL in returned text"));
    };
    assert_eq!(nul_err.sqlstate, SqlState::CHARACTER_NOT_IN_REPERTOIRE);

    // 9. handle_set_guc enforces GucContext, catches hook errors, and copies palloc'd *newval.
    let Err(su_err) = host.client_mut().set_guc("abi_v18.suset_var", "x") else {
        return Err(PgError::internal("expected 42501 for PGC_SUSET"));
    };
    assert_eq!(su_err.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);

    let Err(pm_err) = host.client_mut().set_guc("abi_v18.postmaster_var", "x") else {
        return Err(PgError::internal("expected 55P02 for PGC_POSTMASTER"));
    };
    assert_eq!(pm_err.sqlstate.code(), "55P02");

    let Err(bad_guc) = host.client_mut().set_guc("abi_v18.checked_var", "bad") else {
        return Err(PgError::internal("expected 22023 when check_hook returns false"));
    };
    assert_eq!(bad_guc.sqlstate, SqlState::INVALID_PARAMETER_VALUE);

    let Err(check_throw) = host.client_mut().set_guc("abi_v18.checked_var", "throw") else {
        return Err(PgError::internal("expected error when check_hook calls ereport(ERROR)"));
    };
    assert_eq!(check_throw.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert_eq!(check_throw.message, "check_hook boom");

    let Err(assign_throw) = host.client_mut().set_guc("abi_v18.checked_var", "assign_throw") else {
        return Err(PgError::internal("expected error when assign_hook calls ereport(ERROR)"));
    };
    assert_eq!(assign_throw.sqlstate, SqlState::INTERNAL_ERROR);
    assert_eq!(assign_throw.message, "assign_hook boom");

    host.client_mut().set_guc("abi_v18.checked_var", "norm")?;
    let checked_val = host.client_mut().call_with_spi(
        &abi_path,
        "read_checked_guc",
        vec![],
        9,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(checked_val.as_deref(), Some("normalized"));

    // 10. Strict integer parsing in PG_GETARG_INT32 / PG_GETARG_INT64.
    let i32_ok = host.client_mut().call_with_spi(
        &abi_path,
        "parse_int32_arg",
        vec![Some("42".to_string())],
        10,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(i32_ok.as_deref(), Some("42"));
    let Err(i32_ovf) = host.client_mut().call_with_spi(
        &abi_path,
        "parse_int32_arg",
        vec![Some("999999999999".to_string())],
        11,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    ) else {
        return Err(PgError::internal("expected int32 overflow error"));
    };
    assert_eq!(i32_ovf.sqlstate.code(), "22003");
    let Err(i32_junk) = host.client_mut().call_with_spi(
        &abi_path,
        "parse_int32_arg",
        vec![Some("42abc".to_string())],
        12,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    ) else {
        return Err(PgError::internal("expected int32 syntax error"));
    };
    assert_eq!(i32_junk.sqlstate.code(), "22P02");
    let Err(i64_ovf) = host.client_mut().call_with_spi(
        &abi_path,
        "parse_int64_arg",
        vec![Some("99999999999999999999999".to_string())],
        13,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    ) else {
        return Err(PgError::internal("expected int64 overflow error"));
    };
    assert_eq!(i64_ovf.sqlstate.code(), "22003");
    Ok(())
}

#[test]
fn host_client_load_error_poisons_client() -> Result<()> {
    let (mut client, mut worker) =
        HostClient::connect_pair(DEFAULT_MAX_FRAME_BYTES, HookRegistry::fail_closed_default())?;
    let handle = thread::spawn(move || -> Result<()> {
        let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
        write_frame(
            &mut worker,
            &HostReply::Error {
                frame_id: req.frame_id(),
                sqlstate: "XX000".to_string(),
                message: "_PG_init failed".to_string(),
                detail: None,
                hint: None,
            },
            DEFAULT_MAX_FRAME_BYTES,
        )
    });

    let Err(err) = client.load("failing_init.so", "/mock/lib") else {
        return Err(PgError::internal("expected load error"));
    };
    assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
    assert_eq!(err.message, "_PG_init failed");

    // Client must be poisoned so subsequent operations fail without hitting the worker.
    assert!(client.load("other.so", "/mock/lib").is_err());
    assert!(client.set_guc("abi_v18.greeting", "x").is_err());
    assert!(client.invalidate("pg_proc", vec![1]).is_err());

    handle
        .join()
        .map_err(|_| PgError::internal("loopback worker panicked"))??;
    Ok(())
}
