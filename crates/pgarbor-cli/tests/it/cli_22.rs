#![cfg(unix)]

use crate::support::*;

#[test]
fn branch_exec_injects_url_and_propagates_child_status() {
    let c = Cli::new();
    c.init();
    let dbs = path(&c.db);
    let exit = |script: &[&str]| {
        let mut args = vec!["branch", "exec", "main", "--db", dbs, "--"];
        args.extend_from_slice(script);
        c.run(&args)
    };

    let saved = c.dir.path().join("url.txt");
    let saved_s = saved.to_string_lossy().into_owned();
    let script = format!("printf '%s' \"$DATABASE_URL\" > '{}'", saved_s.replace('\'', "'\\''"));
    ok(exit(&["sh", "-c", &script]));
    let url = std::fs::read_to_string(&saved).expect("child wrote DATABASE_URL");
    assert!(url.starts_with("postgres://postgres@127.0.0.1:"));
    assert!(url.ends_with("/postgres?sslmode=disable"));
    let port = url.split('@').nth(1).and_then(|s| s.split(':').nth(1)).and_then(|s| s.split('/').next())
        .and_then(|s| s.parse::<u16>().ok()).expect("valid listener URL");
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err(), "owned listener should be closed after child exit");

    code(&exit(&["sh", "-c", "exit 7"]), 7);
    code(&exit(&["sh", "-c", "kill -TERM $$"]), 143);
    code(&exit(&["pgarbor-cli-no-such-command"]), 127);
}

#[test]
fn existing_url_is_refused_unless_force_env_is_set() {
    let c = Cli::new();
    c.init();
    let key = "PGARBOR_CLI22_TEST_URL";
    let exec = |flags: &[&str], script: &str| {
        let mut args = vec!["branch", "exec", "main", "--db", path(&c.db), "--env-name", key];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--", "sh", "-c", script]);
        c.command().env(key, "already-set").args(args).output().unwrap()
    };
    code(&exec(&[], "exit 0"), i32::from(pgarbor_cli::exit::Exit::REFUSED.code()));
    ok(exec(&["--force-env"], "test \"$PGARBOR_CLI22_TEST_URL\" != already-set"));
}
