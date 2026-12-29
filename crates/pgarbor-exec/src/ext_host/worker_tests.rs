use super::*;
use std::path::Path;
use std::process::Command;
use std::thread;

use pgarbor_common::{PgError, Result, SqlState};

use crate::ext_host::magic::PgMagicStruct;
use crate::ext_host::protocol::{
    read_frame, write_frame, HookRegistry, HookSnapshot, HostReply, HostRequest, MagicInfo,
    DEFAULT_MAX_FRAME_BYTES,
};

#[test]
fn recursive_call_spi_call_value_and_lifecycle() -> Result<()> {
    let (mut client, mut worker) =
        HostClient::connect_pair(DEFAULT_MAX_FRAME_BYTES, HookRegistry::fail_closed_default())?;
    let handle = thread::spawn(move || -> Result<()> {
        // 1. Load
        let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
        let HostRequest::Load { frame_id, path, .. } = req else {
            return Err(PgError::internal("expected Load"));
        };
        write_frame(
            &mut worker,
            &HostReply::Loaded {
                frame_id,
                library: path,
                magic: MagicInfo::from_magic(&PgMagicStruct::expected()),
                hooks: HookSnapshot::default(),
            },
            DEFAULT_MAX_FRAME_BYTES,
        )?;

        // 2. Outer Call
        let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
        let HostRequest::Call { frame_id: outer_id, .. } = req else {
            return Err(PgError::internal("expected outer Call"));
        };
        write_frame(
            &mut worker,
            &HostReply::Notice {
                frame_id: outer_id,
                sqlstate: "00000".to_string(),
                message: "starting outer".to_string(),
                detail: None,
                hint: None,
            },
            DEFAULT_MAX_FRAME_BYTES,
        )?;
        write_frame(
            &mut worker,
            &HostReply::SpiExecute {
                frame_id: outer_id,
                call_id: 10,
                sql: "SELECT inner_fn()".to_string(),
                read_only: true,
                count: 1,
            },
            DEFAULT_MAX_FRAME_BYTES,
        )?;

        // 3. Re-entrant inner Call while outer SPI is active
        let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
        let HostRequest::Call {
            frame_id: inner_id,
            symbol,
            args,
            ..
        } = req
        else {
            return Err(PgError::internal("expected inner Call"));
        };
        assert_eq!(symbol, "inner_fn");
        let inner_val = args
            .first()
            .and_then(|v| v.as_deref())
            .unwrap_or("0")
            .to_string();
        write_frame(
            &mut worker,
            &HostReply::Value {
                frame_id: inner_id,
                value: Some(format!("inner:{inner_val}")),
            },
            DEFAULT_MAX_FRAME_BYTES,
        )?;

        // 4. Receive SPI result and finish outer Call
        let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
        let HostRequest::Call {
            frame_id: spi_ack_id,
            library,
            args: spi_args,
            fn_id,
            ..
        } = req
        else {
            return Err(PgError::internal("expected SPI result"));
        };
        assert_eq!(spi_ack_id, outer_id);
        assert_eq!(library, "$spi");
        assert_eq!(fn_id, 10);
        let spi_val = spi_args.first().and_then(|v| v.as_deref()).unwrap_or("");
        write_frame(
            &mut worker,
            &HostReply::Value {
                frame_id: outer_id,
                value: Some(format!("outer({spi_val})")),
            },
            DEFAULT_MAX_FRAME_BYTES,
        )?;

        // 5. SetGuc / Invalidate / Shutdown
        for _ in 0..3 {
            let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
            write_frame(
                &mut worker,
                &HostReply::Value {
                    frame_id: req.frame_id(),
                    value: None,
                },
                DEFAULT_MAX_FRAME_BYTES,
            )?;
        }
        Ok(())
    });

    client.load("$libdir/mock.so", "/mock/lib")?;
    let mut notices = Vec::new();
    let result = client.call_with_spi(
        "$libdir/mock.so",
        "outer_fn",
        vec![Some("42".to_string())],
        1,
        &mut |cli, call_id, sql, read_only, count| {
            assert_eq!(call_id, 10);
            assert_eq!(sql, "SELECT inner_fn()");
            assert!(read_only);
            assert_eq!(count, 1);
            let mut inner_notices = Vec::new();
            cli.call_with_spi(
                "$libdir/mock.so",
                "inner_fn",
                vec![Some("7".to_string())],
                2,
                &mut |_c, _id, _s, _ro, _n| Err(PgError::internal("unexpected nested SPI")),
                &mut |st, msg, _, _| inner_notices.push((st.to_string(), msg.to_string())),
            )
        },
        &mut |st, msg, _, _| notices.push((st.to_string(), msg.to_string())),
    )?;
    assert_eq!(result.as_deref(), Some("outer(inner:7)"));
    assert_eq!(notices, vec![("00000".to_string(), "starting outer".to_string())]);
    client.set_guc("work_mem", "16MB", false)?;
    client.invalidate("pg_proc", vec![12345])?;
    client.shutdown()?;
    handle
        .join()
        .map_err(|_| PgError::internal("loopback worker panicked"))??;
    Ok(())
}

#[test]
fn load_rejects_hook_diff_fail_closed() -> Result<()> {
    let (mut client, mut worker) =
        HostClient::connect_pair(DEFAULT_MAX_FRAME_BYTES, HookRegistry::fail_closed_default())?;
    let handle = thread::spawn(move || -> Result<()> {
        let req: HostRequest = read_frame(&mut worker, DEFAULT_MAX_FRAME_BYTES)?;
        let mut hooks = HookSnapshot::default();
        hooks.hooks.insert("planner_hook".to_string(), 0xdead_beef);
        write_frame(
            &mut worker,
            &HostReply::Loaded {
                frame_id: req.frame_id(),
                library: "badhook.so".to_string(),
                magic: MagicInfo::from_magic(&PgMagicStruct::expected()),
                hooks,
            },
            DEFAULT_MAX_FRAME_BYTES,
        )
    });

    let Err(err) = client.load("badhook.so", "/mock/lib") else {
        return Err(PgError::internal("expected fail-closed 0A000"));
    };
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert!(err.message.contains("planner_hook"));
    // Poisoned client must reject subsequent operations without talking to the worker.
    assert!(client.load("other.so", "/mock/lib").is_err());
    assert!(client.set_guc("work_mem", "16MB", false).is_err());
    handle
        .join()
        .map_err(|_| PgError::internal("loopback worker panicked"))??;
    Ok(())
}

#[test]
fn spawned_c_host_e2e_sample_bad_magic_and_hook() -> Result<()> {
    use crate::ext_host::loader::platform_dlsuffix;

    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let host_src_dir = workspace_root.join("tools/pgarbor-pg-host");
    let build_dir = tempfile::Builder::new()
        .prefix("pgh-build-")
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
    let sample_ext = build_dir.path().join(format!("sample_ext{dlsuffix}"));
    let bad_magic_ext = build_dir.path().join(format!("bad_magic_ext{dlsuffix}"));
    let hook_ext = build_dir.path().join(format!("hook_ext{dlsuffix}"));
    let libdir = build_dir.path().to_string_lossy().to_string();

    let mut host = HostClient::spawn(
        &host_bin,
        DEFAULT_MAX_FRAME_BYTES,
        HookRegistry::fail_closed_default(),
    )?;

    // 1. Load sample_ext succeeds & passes PG 18.7 magic + hook checks.
    let sample_path = sample_ext.to_string_lossy().to_string();
    host.client_mut().load(&sample_path, &libdir)?;

    // 2. add_ints(["19", "23"]) -> Some("42").
    let sum = host.client_mut().call_with_spi(
        &sample_path,
        "add_ints",
        vec![Some("19".to_string()), Some("23".to_string())],
        1,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(sum.as_deref(), Some("42"));

    // 3. echo_upper(["pgarbor"]) -> Some("PGARBOR").
    let upper = host.client_mut().call_with_spi(
        &sample_path,
        "echo_upper",
        vec![Some("pgarbor".to_string())],
        2,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(upper.as_deref(), Some("PGARBOR"));

    // 4. spi_eval(["SELECT 6 * 7"]) round-trips through call_with_spi -> Some("42").
    let mut seen_sql = Vec::new();
    let spi_res = host.client_mut().call_with_spi(
        &sample_path,
        "spi_eval",
        vec![Some("SELECT 6 * 7".to_string())],
        3,
        &mut |_c, call_id, sql, read_only, count| {
            assert_eq!(call_id, 1);
            assert!(read_only);
            assert_eq!(count, 1);
            seen_sql.push(sql.to_string());
            Ok(Some("42".to_string()))
        },
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(seen_sql, vec!["SELECT 6 * 7".to_string()]);
    assert_eq!(spi_res.as_deref(), Some("42"));

    // 5. bad_magic_ext fails with PG version mismatch (XX000) before _PG_init.
    let bad_magic_path = bad_magic_ext.to_string_lossy().to_string();
    let Err(bad_err) = host.load(&bad_magic_path, &libdir) else {
        return Err(PgError::internal("expected PG version mismatch error"));
    };
    assert_eq!(bad_err.sqlstate, SqlState::INTERNAL_ERROR);
    assert!(
        bad_err.message.contains("version mismatch"),
        "unexpected message: {}",
        bad_err.message
    );
    assert_eq!(
        bad_err.detail.as_deref(),
        Some("Server is version 18, library is version 17.")
    );

    // 6. hook_ext fails closed with 0A000 (EXT-HOOK) and recycles the worker cleanly.
    let hook_path = hook_ext.to_string_lossy().to_string();
    let Err(hook_err) = host.load(&hook_path, &libdir) else {
        return Err(PgError::internal("expected fail-closed EXT-HOOK error"));
    };
    assert_eq!(hook_err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert!(
        hook_err.message.contains("planner_hook"),
        "unexpected message: {}",
        hook_err.message
    );

    // 7. Recycled worker is clean and can load/call sample_ext again without hook poisoning.
    host.load(&sample_path, &libdir)?;
    let sum2 = host.client_mut().call_with_spi(
        &sample_path,
        "add_ints",
        vec![Some("10".to_string()), Some("32".to_string())],
        4,
        &mut |_c, _id, _sql, _ro, _cnt| Err(PgError::internal("unexpected SPI")),
        &mut |_st, _msg, _d, _h| {},
    )?;
    assert_eq!(sum2.as_deref(), Some("42"));

    // 8. shutdown() exits cleanly with status 0.
    let status = host.shutdown()?;
    assert!(status.success(), "host exited with non-zero status: {status}");
    assert_eq!(status.code(), Some(0));

    // Temp build dir is removed cleanly when `build_dir` drops.
    drop(build_dir);
    Ok(())
}
