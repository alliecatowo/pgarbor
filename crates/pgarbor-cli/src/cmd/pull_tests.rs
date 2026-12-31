//! Unit tests for `pgarbor pull` URL parsing, TLS options, redaction, and masking.
use super::*;

#[test]
fn parses_postgres_urls() {
    let u = SourceUrl::parse("postgres://alice:s%40cret@db.example.com:5439/app?sslmode=disable")
        .expect("parse url");
    assert_eq!(u.user, "alice");
    assert_eq!(u.password.as_deref(), Some("s@cret"));
    assert_eq!(u.host, "db.example.com");
    assert_eq!(u.port, 5439);
    assert_eq!(u.database, "app");
    assert_eq!(u.redacted(), "postgres://alice@db.example.com:5439/app");

    let v6 = SourceUrl::parse("postgresql://[::1]:5433/mydb").expect("ipv6");
    assert_eq!(v6.user, "postgres");
    assert_eq!(v6.password, None);
    assert_eq!(v6.host, "::1");
    assert_eq!(v6.port, 5433);
    assert_eq!(v6.database, "mydb");

    let bare = SourceUrl::parse("postgres://127.0.0.1").expect("defaults");
    assert_eq!(bare.port, 5432);
    assert_eq!(bare.database, "postgres");

    let unix = SourceUrl::parse("postgres://pg@/dev?host=/var/run/pg&port=5434").expect("unix");
    assert_eq!(unix.unix_dir, Some(PathBuf::from("/var/run/pg")));
    assert_eq!(unix.port, 5434);
    assert_eq!(unix.database, "dev");

    assert!(SourceUrl::parse("mysql://127.0.0.1/db").is_err());
    assert!(SourceUrl::parse("postgres://127.0.0.1:notaport/db").is_err());
    assert!(SourceUrl::parse("postgres:///db").is_err());
    assert!(SourceUrl::parse("postgres://u%ZZ@127.0.0.1/db").is_err());
}

#[test]
fn password_redacted_in_debug_and_percent_decode_errors() {
    let ok = SourceUrl::parse("postgres://alice:top_secret_pw@127.0.0.1/app").expect("parse ok");
    let dbg = format!("{ok:?}");
    assert!(!dbg.contains("top_secret_pw"), "Debug leaked password: {dbg}");
    assert!(dbg.contains("<redacted>"), "Debug missing redaction marker: {dbg}");

    let err = SourceUrl::parse("postgres://alice:my%secret@127.0.0.1/app")
        .expect_err("invalid percent-encoding in password must fail");
    assert_eq!(err.exit, Exit::USAGE);
    let msg = err.to_string();
    assert!(!msg.contains("my%secret"), "error leaked password: {msg}");
    assert!(!msg.contains("secret"), "error leaked password fragment: {msg}");

    let bad_utf8 = SourceUrl::parse("postgres://alice:%ffsecret@127.0.0.1/app")
        .expect_err("invalid utf8 in password must fail");
    assert_eq!(bad_utf8.exit, Exit::USAGE);
    assert!(!bad_utf8.to_string().contains("secret"));
}

#[test]
fn parses_mask_rules_with_wildcards_and_errors() {
    let rules = MaskRules::parse(
        r#"
        [mask]
        "users.email" = "redact"
        "*.email" = "email"
        "*.phone" = "phone"
        "public.accounts.ssn" = "hash"
        "users.note" = "null"
        "users.name" = "fake_name"
        "users.role" = "keep"
        "#,
    )
    .expect("parse rules");
    assert_eq!(rules.rule_for("users", "email"), MaskRule::Redact);
    assert_eq!(rules.rule_for("admins", "email"), MaskRule::Email);
    assert_eq!(rules.rule_for("users", "phone"), MaskRule::Phone);
    assert_eq!(rules.rule_for("accounts", "ssn"), MaskRule::Hash);
    assert_eq!(rules.rule_for("users", "note"), MaskRule::Null);
    assert_eq!(rules.rule_for("users", "name"), MaskRule::FakeName);
    assert_eq!(rules.rule_for("users", "role"), MaskRule::Keep);
    assert_eq!(rules.rule_for("users", "id"), MaskRule::Keep);
    // Case-insensitive lookup.
    assert_eq!(rules.rule_for("USERS", "EMAIL"), MaskRule::Redact);

    // Dotted bare keys also parse cleanly.
    let dotted = MaskRules::parse("[mask]\nusers.email = \"email\"\n").expect("dotted");
    assert_eq!(dotted.rule_for("users", "email"), MaskRule::Email);

    assert!(MaskRules::parse("[mask]\n\"users.email\" = \"bogus\"\n").is_err());
    assert!(MaskRules::parse("[other]\n\"users.email\" = \"email\"\n").is_err());
    assert!(MaskRules::parse("[mask]\n\"badselector\" = \"email\"\n").is_err());
    assert!(MaskRules::parse("[mask]\n\"users.email\" = 123\n").is_err());
}

#[test]
fn masking_is_deterministic_and_matches_formats() {
    let salt = b"test-salt-1";
    let other_salt = b"test-salt-2";
    let e1 = apply_mask(MaskRule::Email, "users", "email", Some("alice@corp.com"), salt).unwrap();
    let e2 = apply_mask(MaskRule::Email, "users", "email", Some("alice@corp.com"), salt).unwrap();
    let e3 = apply_mask(MaskRule::Email, "users", "email", Some("bob@corp.com"), salt).unwrap();
    assert_eq!(e1, e2); assert_ne!(e1, e3);
    assert_ne!(e1, apply_mask(MaskRule::Email, "users", "email", Some("alice@corp.com"), other_salt).unwrap());
    assert!(e1.starts_with("user_") && e1.ends_with("@example.invalid"));
    assert_eq!(e1.len(), "user_".len() + 8 + "@example.invalid".len());

    let p = apply_mask(MaskRule::Phone, "users", "phone", Some("555-1234"), salt).unwrap();
    assert_eq!(p, apply_mask(MaskRule::Phone, "users", "phone", Some("555-1234"), salt).unwrap());
    assert!(p.starts_with("+1-555-010-") && p.len() == "+1-555-010-0000".len());

    assert_eq!(apply_mask(MaskRule::Redact, "users", "ssn", Some("123-45-6789"), salt).as_deref(), Some("[REDACTED]"));

    let h = apply_mask(MaskRule::Hash, "users", "secret", Some("tok"), salt).unwrap();
    assert_eq!(h.len(), 16);
    assert!(h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

    assert_eq!(apply_mask(MaskRule::Null, "users", "x", Some("val"), salt), None);
    assert_eq!(apply_mask(MaskRule::Email, "users", "email", None, salt), None);

    let n = apply_mask(MaskRule::FakeName, "users", "name", Some("Alice"), salt).unwrap();
    assert!(n.starts_with("User ") && n.len() == "User ".len() + 6);

    assert_eq!(apply_mask(MaskRule::Keep, "users", "role", Some("admin"), salt).as_deref(), Some("admin"));
    assert_ne!(digest_cell("a.b", "c", "v", salt), digest_cell("a", "b.c", "v", salt));
    assert_ne!(digest_cell("t", "c\0x", "y", salt), digest_cell("t", "c", "x\0y", salt));
}

#[test]
fn url_strips_fragment_before_query_and_parses_tls_sslmode() {
    let u = SourceUrl::parse("postgres://alice@127.0.0.1/app?port=5434&sslmode=disable#section")
        .expect("fragment stripped before query");
    assert_eq!(u.port, 5434);
    assert_eq!(u.database, "app");
    assert_eq!(u.sslmode, SslMode::Disable);
    assert_eq!(u.sslrootcert, None);

    let def = SourceUrl::parse("postgres://alice@127.0.0.1/app").expect("default sslmode");
    assert_eq!(def.sslmode, SslMode::Prefer);

    for (raw, expected) in [
        ("prefer", SslMode::Prefer),
        ("require", SslMode::Require),
        ("verify-ca", SslMode::VerifyCa),
        ("verify-full", SslMode::VerifyFull),
        ("VERIFY-FULL", SslMode::VerifyFull),
    ] {
        let parsed = SourceUrl::parse(&format!(
            "postgres://alice:pw@127.0.0.1/app?sslmode={raw}&sslrootcert=%2Fetc%2Fca.pem#frag"
        ))
        .expect("valid sslmode");
        assert_eq!(parsed.sslmode, expected, "raw={raw}");
        assert_eq!(parsed.sslrootcert, Some(PathBuf::from("/etc/ca.pem")));
        assert!(!parsed.redacted().contains("pw"));
    }

    for bad in ["allow", "bogus", ""] {
        let err = SourceUrl::parse(&format!("postgres://alice@127.0.0.1/app?sslmode={bad}#frag"))
            .expect_err("invalid sslmode must fail");
        assert_eq!(err.exit, Exit::USAGE, "bad={bad}");
    }

    let empty_ca = SourceUrl::parse("postgres://alice@127.0.0.1/app?sslrootcert=")
        .expect_err("empty sslrootcert must fail");
    assert_eq!(empty_ca.exit, Exit::USAGE);

    let unix_req = SourceUrl::parse("postgres://pg@/dev?host=/var/run/pg&sslmode=require").expect("parse unix");
    let Err(err) = unix_req.connect() else {
        panic!("unix tls must be rejected");
    };
    assert_eq!(err.exit, Exit::USAGE);
}

#[test]
fn hmac_sha256_matches_rfc4231_case2() {
    assert_eq!(
        pgarbor_common::crypto::hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
}

#[test]
fn parses_primary_key_columns_with_quotes() {
    assert_eq!(parse_pk_columns("PRIMARY KEY (id)"), vec!["id"]);
    assert_eq!(
        parse_pk_columns("PRIMARY KEY (\"tenant,id\", \"a\"\"b\", seq)"),
        vec!["tenant,id", "a\"b", "seq"]
    );
    assert!(parse_pk_columns("PRIMARY KEY (id); DROP TABLE users").is_empty());
    assert!(parse_pk_columns("CHECK (id > 0)").is_empty());
}

#[test]
fn build_create_table_sql_quotes_pk_and_rejects_injection() {
    let rules = MaskRules::default();
    let meta = TableMeta {
        oid: "1".into(),
        name: "items".into(),
        columns: vec![TableColumn {
            name: "a\"b".into(),
            data_type: "integer".into(),
            not_null: true,
        }],
        pk_def: Some("PRIMARY KEY (\"a\"\"b\")".into()),
        pk_columns: vec!["a\"b".into()],
    };
    let sql = build_create_table_sql(&meta, &rules).expect("safe sql");
    assert_eq!(sql, "CREATE TABLE public.items (\"a\"\"b\" integer NOT NULL, PRIMARY KEY (\"a\"\"b\"))");

    let bad_pk = TableMeta {
        pk_def: Some("PRIMARY KEY (id); DROP TABLE x".into()),
        pk_columns: Vec::new(),
        ..meta
    };
    assert!(build_create_table_sql(&bad_pk, &rules).is_err());

    let bad_type = TableMeta {
        oid: "1".into(),
        name: "items".into(),
        columns: vec![TableColumn {
            name: "id".into(),
            data_type: "int); DROP TABLE x; --".into(),
            not_null: false,
        }],
        pk_def: None,
        pk_columns: Vec::new(),
    };
    assert!(build_create_table_sql(&bad_type, &rules).is_err());
}
