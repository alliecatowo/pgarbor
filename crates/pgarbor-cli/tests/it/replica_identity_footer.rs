//! psql's `\d+` footer "Replica Identity" names the table's identity the way PostgreSQL 18.7's
//! psql does: FULL and NOTHING are shown, the default and index identities are hidden.

use crate::support::*;
use std::io::Write;
use std::process::Stdio;

/// The stdout of `pgarbor shell` for `script` piped in on a fresh database.
fn shell_stdout(script: &str) -> String {
    let c = Cli::new();
    c.init();
    let mut command = c.command();
    command.arg("shell").arg(path(&c.db));
    command.env_remove("PGARBOR_EXTRAS").env_remove("NO_COLOR").env_remove("TERM");
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn replica_identity_footer_names_full_and_nothing_only() {
    let out = shell_stdout(
        "CREATE TABLE ri (id int not null, k int);\n\
         CREATE UNIQUE INDEX ri_k ON ri (id);\n\
         \\d+ ri\n\
         ALTER TABLE ri REPLICA IDENTITY NOTHING;\n\
         \\d+ ri\n\
         ALTER TABLE ri REPLICA IDENTITY FULL;\n\
         \\d+ ri\n\
         ALTER TABLE ri REPLICA IDENTITY USING INDEX ri_k;\n\
         \\d+ ri\n",
    );
    let lines: Vec<&str> = out.lines().filter(|line| line.starts_with("Replica Identity")).collect();
    assert_eq!(lines, ["Replica Identity: NOTHING", "Replica Identity: FULL"], "{out}");
}
