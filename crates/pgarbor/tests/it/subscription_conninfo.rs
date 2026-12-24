//! `CREATE SUBSCRIPTION` reads a connection URI as libpq does (PostgreSQL 18.7 messages).
use crate::support;
use pgarbor::Database;
use support::{seen, session};

#[test]
fn uris_libpq_accepts_and_rejects() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let mut create = |name: &str, conninfo: &str, connect: bool| {
        seen(&mut s, &format!("CREATE SUBSCRIPTION {name} CONNECTION '{conninfo}' PUBLICATION p WITH (connect={connect})"))
    };
    let accepted = [
        "postgresql://h.invalid/db?ssl=true",
        "postgresql://u:pa?ss@h.invalid/db",
        "postgres://h.invalid/db?application%5Fname=x",
        "postgresql://h/db?requiressl=1",
        "requiressl=1",
        "postgresql://h:abc/db",
        "postgresql://h?x@y",
        "postgresql://",
    ];
    for (i, conninfo) in accepted.iter().enumerate() {
        let got = create(&format!("s{i}"), conninfo, false);
        assert!(!got.contains("invalid"), "{conninfo}: {got}");
    }
    let rejected = [
        ("postgresql://h/db?ssl=false", "invalid URI query parameter: \"ssl\""),
        ("postgresql://h/db?ssl", "missing key/value separator \"=\" in URI query parameter: \"ssl\""),
        ("postgresql://h/db?a=b=c", "extra key/value separator \"=\" in URI query parameter: \"a\""),
        ("postgresql://h/db?host=%zz", "invalid percent-encoded token: \"%zz\""),
        ("postgresql://h/db?host=%00", "forbidden value %00 in percent-encoded value: \"%00\""),
        ("postgresql://u%zz@h/db", "invalid percent-encoded token: \"u%zz\""),
        ("postgresql://[]/db", "IPv6 host address may not be empty in URI: \"postgresql://[]/db\""),
        (
            "postgresql://[a]x/db",
            "unexpected character \"x\" at position 17 in URI (expected \":\" or \"/\"): \"postgresql://[a]x/db\"",
        ),
    ];
    for (conninfo, message) in rejected {
        let got = create("bad", conninfo, false);
        assert!(got.contains(message), "{conninfo}: {got}");
    }
    for (conninfo, message) in [
        ("postgresql://h.invalid:99999/db", "invalid port number: \"99999\""),
        ("postgresql://h.invalid:abc/db", "invalid integer value \"abc\" for connection option \"port\""),
        ("postgresql://h.invalid/db?sslkeylogfile=", "permission denied to set connection option \"sslkeylogfile\""),
    ] {
        let got = create("c", conninfo, true);
        assert!(got.contains(message), "{conninfo}: {got}");
    }
}
