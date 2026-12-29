//! Integration tests for `pgarbor pull`, `pgarbor bundle`, and `pgarbor top`.
use crate::support;
use pgarbor::{Database, SessionOptions};
use pgarbor_wire::{Server, ServerConfig};
use support::*;

#[test]
fn pull_from_live_server_copies_schema_samples_and_scrubs_pii() {
    let c = Cli::new();
    let source_db = Database::in_memory().expect("in-memory db");
    {
        let mut s = source_db
            .session("main", SessionOptions::default())
            .expect("session");
        for sql in [
            "CREATE TABLE users (
                id integer PRIMARY KEY,
                email text NOT NULL,
                phone text,
                ssn text NOT NULL,
                token text NOT NULL,
                full_name text NOT NULL,
                note text NOT NULL,
                role text NOT NULL
            )",
            "INSERT INTO users VALUES
                (1, 'alice@acme.test', '555-1111', '123-45-6789', 'tok-a', 'Alice Smith', 'private note', 'admin'),
                (2, 'bob@acme.test', NULL, '987-65-4321', 'tok-b', 'Bob Jones', 'another note', 'member'),
                (3, 'carol@acme.test', '555-3333', '555-55-5555', 'tok-c', 'Carol Lee', 'third note', 'viewer')",
            "CREATE TABLE orders (id integer PRIMARY KEY, amount integer)",
            "INSERT INTO orders VALUES (10, 42)",
        ] {
            let out = s.simple_query_raw(sql);
            assert!(out.error.is_none(), "sql failed: {sql}: {:?}", out.error);
        }
        s.close();
    }

    let server = Server::start(source_db, ServerConfig::loopback("main")).expect("start server");
    let addr = server.tcp_addr().expect("tcp addr");
    let url = format!("postgres://postgres@{addr}/postgres?sslmode=disable");

    let mask_file = c.dir.path().join("mask.toml");
    std::fs::write(
        &mask_file,
        r#"
[mask]
"*.email" = "email"
"*.phone" = "phone"
"users.ssn" = "redact"
"users.token" = "hash"
"users.full_name" = "fake_name"
"users.note" = "null"
"users.role" = "keep"
"#,
    )
    .expect("write mask.toml");

    let out_pga = c.dir.path().join("pulled.pga");
    let run1 = c
        .command()
        .env("PGARBOR_MASK_SALT", "wave36-fixed-test-salt")
        .args([
            "--json",
            "pull",
            "--from",
            &url,
            "--out",
            path(&out_pga),
            "--mask",
            path(&mask_file),
            "--sample-rows",
            "2",
            "--table",
            "users",
            "--branch",
            "dev",
        ])
        .output()
        .expect("run pull 1");
    let rep1 = json_ok(run1);
    assert_eq!(rep1["branch"], "dev");
    assert_eq!(rep1["total_rows"], 2);
    assert_eq!(rep1["tables"].as_array().map(|a| a.len()), Some(1));
    assert_eq!(rep1["tables"][0]["table"], "users");
    assert_eq!(rep1["tables"][0]["primary_key"], serde_json::json!(["id"]));
    assert_eq!(rep1["tables"][0]["rows_copied"], 2);

    // Refuses to overwrite without --force.
    let conflict = c.run(&[
        "pull",
        "--from",
        &url,
        "--out",
        path(&out_pga),
        "--table",
        "users",
    ]);
    code(&conflict, 6);

    // Inspect scrubbed rows in the pulled database.
    let pull_rows = |branch: &str, sql: &str| {
        let out = c.run(&["--json", "exec", path(&out_pga), "--branch", branch, "-c", sql]);
        let rep = json_ok(out);
        assert_eq!(rep["ok"], true, "{rep}");
        rep["statements"].as_array().unwrap().last().unwrap()["rows"].clone()
    };
    let rows1 = pull_rows(
        "dev",
        "SELECT id, email, phone, ssn, token, full_name, note, role FROM users ORDER BY id",
    );
    let arr = rows1.as_array().expect("rows array");
    assert_eq!(arr.len(), 2);
    let r1 = &arr[0];
    assert_eq!(r1[0], 1);
    let email1 = r1[1].as_str().expect("masked email");
    assert!(email1.starts_with("user_") && email1.ends_with("@example.invalid"), "{email1}");
    assert_ne!(email1, "alice@acme.test");
    let phone1 = r1[2].as_str().expect("masked phone");
    assert!(phone1.starts_with("+1-555-010-"), "{phone1}");
    assert_eq!(r1[3], "[REDACTED]");
    let hash1 = r1[4].as_str().expect("hash");
    assert_eq!(hash1.len(), 16);
    let name1 = r1[5].as_str().expect("fake name");
    assert!(name1.starts_with("User ") && name1.len() == 11, "{name1}");
    assert!(r1[6].is_null(), "note must be NULL: {r1}");
    assert_eq!(r1[7], "admin");

    // NULL phone remains NULL.
    let r2 = &arr[1];
    assert_eq!(r2[0], 2);
    assert!(r2[2].is_null(), "NULL phone must stay NULL: {r2}");
    assert_eq!(r2[7], "member");

    // Unselected table `orders` was not copied.
    let orders_check = c.run(&[
        "--json",
        "exec",
        path(&out_pga),
        "--branch",
        "dev",
        "-c",
        "SELECT count(*) FROM orders",
    ]);
    sqlstate(orders_check, "42P01");

    // Re-pulling with --force and the same PGARBOR_MASK_SALT produces identical deterministic masked output.
    let run2 = c
        .command()
        .env("PGARBOR_MASK_SALT", "wave36-fixed-test-salt")
        .args([
            "--json",
            "pull",
            "--from",
            &url,
            "--out",
            path(&out_pga),
            "--mask",
            path(&mask_file),
            "--sample-rows",
            "2",
            "--table",
            "users",
            "--branch",
            "dev",
            "--force",
        ])
        .output()
        .expect("run pull 2");
    let _rep2 = json_ok(run2);
    let rows2 = pull_rows(
        "dev",
        "SELECT id, email, phone, ssn, token, full_name, note, role FROM users ORDER BY id",
    );
    assert_eq!(rows1, rows2);

    let _ = server.shutdown();
}

#[test]
fn bundle_pack_inspect_unpack_verify_corruption_branch_and_oci_manifest() {
    let c = Cli::new();
    c.init();
    c.sql(
        "main",
        "CREATE TABLE items (id integer PRIMARY KEY, name text);
         INSERT INTO items VALUES (1, 'alpha'), (2, 'beta');",
    );
    ok(c.run(&["branch", "create", "seed", "--from", "main", "--db", path(&c.db)]));
    c.sql("seed", "INSERT INTO items VALUES (3, 'gamma');");

    let full_bundle = c.dir.path().join("full.pgabundle");
    let pack = json_ok(c.run(&[
        "--json",
        "bundle",
        "pack",
        path(&c.db),
        "-o",
        path(&full_bundle),
        "--description",
        "full dev seed",
    ]));
    assert_eq!(pack["manifest"]["format_version"], 1);
    assert_eq!(pack["manifest"]["media_type"], "application/vnd.pgarbor.db.v1");
    assert_eq!(pack["manifest"]["description"], "full dev seed");
    assert_eq!(pack["manifest"]["branches"], serde_json::json!(["main", "seed"]));
    assert!(pack["manifest"]["created_unix_ms"].as_u64().unwrap_or(0) > 0);
    assert_eq!(pack["manifest"]["sha256"].as_str().map(|s| s.len()), Some(64));

    // Inspect without extracting (JSON + human).
    let inspect_json = json_ok(c.run(&["--json", "bundle", "inspect", path(&full_bundle)]));
    assert_eq!(inspect_json["digest_valid"], true);
    assert_eq!(inspect_json["manifest"]["sha256"], pack["manifest"]["sha256"]);
    let tables = inspect_json["manifest"]["tables"].as_array().expect("tables");
    assert!(tables.iter().any(|t| t["branch"] == "main" && t["table"] == "items" && t["rows"] == 2), "{tables:?}");
    assert!(tables.iter().any(|t| t["branch"] == "seed" && t["table"] == "items" && t["rows"] == 3), "{tables:?}");

    let inspect_human = ok(c.run(&["bundle", "inspect", path(&full_bundle)]));
    let inspect_text = String::from_utf8_lossy(&inspect_human.stdout);
    assert!(inspect_text.contains("full dev seed"), "{inspect_text}");
    assert!(inspect_text.contains("valid"), "{inspect_text}");

    // Unpack with --verify.
    let unpacked = c.dir.path().join("restored.pga");
    let unpack_rep = json_ok(c.run(&[
        "--json",
        "bundle",
        "unpack",
        path(&full_bundle),
        "-o",
        path(&unpacked),
        "--verify",
    ]));
    assert_eq!(unpack_rep["container_verified"], true);
    assert_eq!(unpack_rep["sha256"], pack["manifest"]["sha256"]);

    // Refuse overwrite without --force.
    let overwrite_err = c.run(&["bundle", "unpack", path(&full_bundle), "-o", path(&unpacked)]);
    code(&overwrite_err, 6);

    // Restored DB has identical data on both branches.
    let main_rows = json_ok(c.run(&[
        "--json",
        "exec",
        path(&unpacked),
        "--branch",
        "main",
        "-c",
        "SELECT count(*) FROM items",
    ]));
    assert_eq!(main_rows["statements"][0]["rows"], serde_json::json!([[2]]));
    let seed_rows = json_ok(c.run(&[
        "--json",
        "exec",
        path(&unpacked),
        "--branch",
        "seed",
        "-c",
        "SELECT count(*) FROM items",
    ]));
    assert_eq!(seed_rows["statements"][0]["rows"], serde_json::json!([[3]]));

    // Corrupt 1 payload byte and confirm unpack fails with exit 3 and leaves no output file.
    let mut raw = std::fs::read(&full_bundle).expect("read bundle");
    let last = raw.len() - 1;
    raw[last] ^= 0x40;
    let tampered = c.dir.path().join("tampered.pgabundle");
    std::fs::write(&tampered, &raw).expect("write tampered");
    let tampered_out = c.dir.path().join("should_not_exist.pga");
    let bad = c.run(&["bundle", "unpack", path(&tampered), "-o", path(&tampered_out)]);
    code(&bad, 3);
    assert!(!tampered_out.exists(), "corrupt unpack must not leave output file");

    // Pack single branch --branch seed.
    let branch_bundle = c.dir.path().join("seed.pgabundle");
    let bpack = json_ok(c.run(&[
        "--json",
        "bundle",
        "pack",
        path(&c.db),
        "--branch",
        "seed",
        "-o",
        path(&branch_bundle),
    ]));
    assert_eq!(bpack["manifest"]["branches"], serde_json::json!(["seed"]));
    assert_eq!(bpack["manifest"]["tables"], serde_json::json!([{"branch": "seed", "table": "items", "rows": 3}]));

    let branch_out = c.dir.path().join("seed-only.pga");
    ok(c.run(&["bundle", "unpack", path(&branch_bundle), "-o", path(&branch_out), "--verify"]));
    let seed_only_rows = json_ok(c.run(&[
        "--json",
        "exec",
        path(&branch_out),
        "--branch",
        "seed",
        "-c",
        "SELECT count(*) FROM items",
    ]));
    assert_eq!(seed_only_rows["statements"][0]["rows"], serde_json::json!([[3]]));

    // Emit OCI manifest JSON + oras helpers.
    let oci = json_ok(c.run(&[
        "--json",
        "bundle",
        "oci-manifest",
        path(&full_bundle),
        "--ref",
        "ghcr.io/acme/app:dev",
    ]));
    assert_eq!(oci["reference"], "ghcr.io/acme/app:dev");
    assert_eq!(oci["manifest"]["schemaVersion"], 2);
    assert_eq!(oci["manifest"]["mediaType"], "application/vnd.oci.image.manifest.v1+json");
    assert_eq!(oci["manifest"]["artifactType"], "application/vnd.pgarbor.db.v1");
    assert_eq!(oci["manifest"]["layers"][0]["mediaType"], "application/vnd.pgarbor.db.v1");
    assert!(oci["manifest"]["layers"][0]["digest"].as_str().unwrap_or("").starts_with("sha256:"));
    assert!(oci["oras_push"].as_str().unwrap_or("").contains("oras push"));
    assert!(oci["oras_pull"].as_str().unwrap_or("").contains("oras pull ghcr.io/acme/app:dev"));

    let oci_human = ok(c.run(&["bundle", "oci-manifest", path(&full_bundle), "--ref", "ghcr.io/acme/app:dev"]));
    let oci_text = String::from_utf8_lossy(&oci_human.stdout);
    assert!(oci_text.contains("\"schemaVersion\": 2"), "{oci_text}");
    assert!(oci_text.contains("oras push"), "{oci_text}");
    assert!(oci_text.contains("oras pull"), "{oci_text}");
}

#[test]
fn top_renders_plain_colored_json_and_live_serve_badge() {
    let c = Cli::new();
    c.init();
    ok(c.run(&["branch", "protect", "main", "--db", path(&c.db)]));
    ok(c.run(&["branch", "create", "feat", "--from", "main", "--db", path(&c.db)]));

    // Plain --once output has no ANSI escape codes.
    let plain = ok(c.run(&["top", path(&c.db), "--once"]));
    let text = String::from_utf8_lossy(&plain.stdout);
    assert!(!text.contains("\x1b["), "{text:?}");
    assert!(text.contains("pgarbor top"), "{text}");
    assert!(text.contains("format v"), "{text}");
    assert!(text.contains("serve: stopped"), "{text}");
    assert!(text.contains("main * [protected]"), "{text}");
    assert!(text.contains("`-- feat"), "{text}");
    assert!(text.contains("health: ok"), "{text}");

    // Write a live serve.json referencing our own alive PID with branch_routing enabled.
    let info_path = c.dir.path().join("test.pga.serve.json");
    let canonical = std::fs::canonicalize(&c.db).expect("canonicalize db");
    let info = serde_json::json!({
        "format": "pgarbor-serve/1",
        "pid": std::process::id(),
        "db_path": canonical.to_string_lossy(),
        "db_uuid": "test-uuid",
        "started_unix_ms": 1,
        "listeners": [{
            "branch": "main",
            "branch_id": null,
            "host": "127.0.0.1",
            "port": 5439,
            "socket_dir": null,
            "on_demand": false
        }],
        "control": null,
        "branch_routing": true,
        "auto_branch": false
    });
    std::fs::write(&info_path, serde_json::to_vec(&info).expect("json")).expect("write serve.json");

    // --color always emits ANSI codes and displays live PID + branch_routing badge.
    let colored = ok(c.run(&["--color", "always", "top", path(&c.db), "--once"]));
    let ctext = String::from_utf8_lossy(&colored.stdout);
    assert!(ctext.contains("\x1b["), "{ctext:?}");
    assert!(ctext.contains(&format!("pid {}", std::process::id())), "{ctext}");
    assert!(ctext.contains("[branch_routing]"), "{ctext}");
    assert!(ctext.contains("[served]"), "{ctext}");

    // --json emits structured snapshot.
    let json = json_ok(c.run(&["--json", "top", path(&c.db), "--once"]));
    assert_eq!(json["health"], "ok");
    assert_eq!(json["held_by"]["pid"], std::process::id());
    assert_eq!(json["held_by"]["branch_routing"], true);
    assert_eq!(json["active_branches"], 2);
    assert_eq!(json["default_branch"], "main");
    assert!(json["format_version"].as_u64().is_some());
    assert!(json["page_size"].as_u64().is_some());
    assert!(json["commit_seq"].as_u64().is_some());

    // Error cases.
    let missing = c.dir.path().join("missing.pga");
    code(&c.run(&["top", path(&missing), "--once"]), 5);
    code(&c.run(&["top", path(&c.db), "--interval-ms", "0", "--once"]), 64);
}
