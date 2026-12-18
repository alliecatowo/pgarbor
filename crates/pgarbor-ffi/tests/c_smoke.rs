//! Compiles `smoke.c` with `cc` against the built cdylib and runs it.
use std::path::PathBuf;
use std::process::Command;

#[test]
fn c_smoke() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // Cargo places this integration test and its library artifacts together,
    // even for custom profiles, target triples and --target-dir builds.
    let test = std::env::current_exe().expect("locate c_smoke");
    let libdir = test.parent().expect("locate Cargo test artifacts");
    let library = libdir.join(format!("libpgarbor_ffi.{}", std::env::consts::DLL_EXTENSION));
    assert!(library.is_file(), "missing test cdylib at {library:?}");
    let dir = tempfile::tempdir().expect("tempdir");
    let exe = dir.path().join("smoke");
    let st = Command::new("cc")
        .arg(manifest.join("tests/smoke.c"))
        .arg("-I")
        .arg(manifest.join("../../include"))
        .arg(&library)
        .arg(format!("-Wl,-rpath,{}", libdir.display()))
        .arg("-o")
        .arg(&exe)
        .status()
        .expect("cc");
    assert!(st.success(), "cc failed");
    let out = Command::new(&exe).arg(dir.path().join("c.pga")).output().expect("run");
    println!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success());
}
