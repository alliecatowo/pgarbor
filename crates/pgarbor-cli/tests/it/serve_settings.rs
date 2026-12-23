//! `serve -c name=value` against the dedicated options it overrides.

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Child, Stdio};

use crate::support::*;
use pgarbor_wire::client::WireClient;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(c: &Cli, extra: &[&str]) -> (Server, SocketAddr) {
    let mut child = c
        .command()
        .args(["serve", path(&c.db), "--port", "0", "--auth", "trust"])
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pgarbor serve");
    let stdout = child.stdout.take().expect("serve stdout");
    let server = Server(child);
    let line = BufReader::new(stdout)
        .lines()
        .map_while(std::result::Result::ok)
        .find(|l| l.starts_with("pgarbor: listening on "))
        .expect("serve exited early");
    let addr = line["pgarbor: listening on ".len()..].parse().expect("listen address");
    (server, addr)
}

fn connect(addr: SocketAddr) -> pgarbor_common::Result<WireClient> {
    WireClient::connect_tcp(addr, "postgres", "postgres", None)
}

fn one(client: &mut WireClient, sql: &str) -> String {
    let resp = client.simple_query(sql).expect("query");
    assert!(resp.error.is_none(), "{sql}: {:?}", resp.error);
    String::from_utf8(resp.results[0].rows[0][0].clone().expect("value")).expect("UTF-8")
}

#[test]
fn command_line_settings_override_the_dedicated_options() {
    let c = Cli::new();
    c.init();
    let (_server, addr) = serve(&c, &["-c", "max_connections=1", "-c", "max_prepared_transactions=3"]);
    let mut first = connect(addr).expect("first session");
    assert_eq!(one(&mut first, "SHOW max_connections"), "1");
    assert_eq!(one(&mut first, "SHOW max_prepared_transactions"), "3");
    for sql in ["BEGIN", "PREPARE TRANSACTION 'x'", "COMMIT PREPARED 'x'"] {
        let resp = first.simple_query(sql).expect("query");
        assert!(resp.error.is_none(), "{sql}: {:?}", resp.error);
    }
    assert!(connect(addr).is_err(), "the session limit is 1");
}
