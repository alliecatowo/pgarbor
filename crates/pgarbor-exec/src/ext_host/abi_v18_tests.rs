//! End-to-end tests for RFC 003 Milestone 3 PG 18 ABI and opt-in host gate.

use std::path::Path;
use std::process::Command;

use pgarbor_common::{PgError, Result, SqlState};

use crate::ext_host::loader::{ext_host_enabled_from, platform_dlsuffix};
use crate::ext_host::protocol::{HookRegistry, DEFAULT_MAX_FRAME_BYTES};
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
    assert_eq!(enabled_bin, host_bin);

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

    // 7. Subsequent call on the SAME worker still succeeds cleanly.
    let after_err = host.client_mut().call_with_spi(
        &abi_path,
        "arena_text_roundtrip",
        vec![Some("still_alive".to_string())],
        7,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(after_err.as_deref(), Some("hi:still_alive"));

    // 8. Clean shutdown.
    let status = host.shutdown()?;
    assert!(status.success(), "host exited with non-zero status: {status}");
    drop(build_dir);
    Ok(())
}
