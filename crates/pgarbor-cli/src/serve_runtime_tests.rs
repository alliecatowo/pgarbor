// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Unit tests for `serve_runtime` and `serve_runtime_config`.
use super::*;

#[test]
fn reload_authentication_timeout_updates_handle_live() {
    let dir = tempfile::tempdir().expect("td");
    let db_path = dir.path().join("auth_timeout.pga");
    let db = Database::create(&db_path, pgarbor::OpenOptions::default()).expect("db");
    let cfg = pgarbor_wire::ServerConfig::loopback("main");
    let server = pgarbor_wire::Server::start(db.clone(), cfg).expect("server");
    let handle = server.handle();
    install_config_reload_hook(&db, handle.clone(), false, false);
    assert!(server.handle().local_addr().is_some());

    let mut s = db.session("main", pgarbor::SessionOptions::default()).expect("session");
    s.simple_query("ALTER SYSTEM SET authentication_timeout = '12s'").expect("alter system");
    s.simple_query("SELECT pg_reload_conf()").expect("reload");
    assert_eq!(db.server_setting("authentication_timeout").as_deref(), Some("12s"));
    s.simple_query("ALTER SYSTEM RESET authentication_timeout").expect("reset");
    s.simple_query("SELECT pg_reload_conf()").expect("reload reset");
    server.shutdown().expect("shutdown");
    db.close().expect("close");
}

#[test]
fn parse_metrics_port_handles_empty_valid_and_invalid() {
    assert_eq!(parse_metrics_port_str("").expect("empty"), None);
    assert_eq!(parse_metrics_port_str("   ").expect("whitespace"), None);
    assert_eq!(parse_metrics_port_str("9090").expect("valid"), Some(9090));
    assert_eq!(parse_metrics_port_str("0").expect("ephemeral"), Some(0));
    assert!(parse_metrics_port_str("70000").is_err());
    assert!(parse_metrics_port_str("abc").is_err());
}

#[test]
fn parse_pool_and_quota_env_helpers_validate_inputs() {
    assert_eq!(parse_pool_mode_str("").expect("empty"), None);
    assert_eq!(parse_pool_mode_str("session").expect("session"), Some(PoolMode::Session));
    assert_eq!(parse_pool_mode_str(" Transaction ").expect("txn"), Some(PoolMode::Transaction));
    assert!(parse_pool_mode_str("bogus").is_err());

    assert_eq!(parse_pool_size_str("  ").expect("empty"), None);
    assert_eq!(parse_pool_size_str("8").expect("valid"), Some(8));
    assert!(parse_pool_size_str("0").is_err());
    assert!(parse_pool_size_str("-1").is_err());
    assert!(parse_pool_size_str("abc").is_err());

    assert_eq!(parse_branch_quota_mb_str("").expect("empty"), None);
    assert_eq!(parse_branch_quota_mb_str("64").expect("valid"), Some(64 * 1024 * 1024));
    assert!(parse_branch_quota_mb_str("0").is_err());
    assert!(parse_branch_quota_mb_str("99999999999999999").is_err());

    assert_eq!(parse_branch_idle_ttl_secs_str("").expect("empty"), None);
    assert_eq!(parse_branch_idle_ttl_secs_str("300").expect("valid"), Some(Duration::from_secs(300)));
    assert!(parse_branch_idle_ttl_secs_str("0").is_err());
    assert!(parse_branch_idle_ttl_secs_str("nope").is_err());
}

#[test]
fn quota_check_returns_53100_for_over_quota_unprotected_branch_and_spares_main() {
    let db = Database::in_memory().expect("db");
    let main_id = db.engine().branches().get(&BranchRef::name("main")).expect("main").id;
    db.create_branch("feat", "main").expect("create feat");
    let feat_id = db.engine().branches().get(&BranchRef::name("feat")).expect("feat").id;
    {
        let mut s = db.session("feat", pgarbor::SessionOptions::default()).expect("session");
        s.simple_query("CREATE TABLE big (id int, body text); INSERT INTO big SELECT g, repeat('x', 500) FROM generate_series(1, 200) g;").expect("insert");
        s.close();
    }
    let policy = QuotaPolicy { max_delta_bytes: Some(1024), idle_ttl: None, exempt_branches: Vec::new() };
    let tracker = BranchActivityTracker::new();
    assert!(check_branch_quota(&db, &policy, &main_id, &tracker).is_ok());
    let err = check_branch_quota(&db, &policy, &feat_id, &tracker).expect_err("feat over quota");
    assert_eq!(err.sqlstate.code(), "53100");
    assert!(err.message.contains("feat"), "got: {}", err.message);
}

#[test]
fn parse_online_gc_env_helpers_validate_inputs() {
    assert!(!parse_online_gc_bool_str("").expect("empty"));
    assert!(!parse_online_gc_bool_str("0").expect("zero"));
    assert!(!parse_online_gc_bool_str("false").expect("false"));
    assert!(parse_online_gc_bool_str("1").expect("one"));
    assert!(parse_online_gc_bool_str(" true ").expect("true"));
    assert!(parse_online_gc_bool_str("yes").expect("yes"));
    assert!(parse_online_gc_bool_str("on").expect("on"));
    assert!(parse_online_gc_bool_str("maybe").is_err());

    assert_eq!(parse_history_window_secs_str("").expect("empty"), None);
    assert_eq!(parse_history_window_secs_str("3600").expect("hour"), Some(3_600_000_000));
    assert!(parse_history_window_secs_str("0").is_err());
    assert!(parse_history_window_secs_str("9999999999999999").is_err());
    assert!(parse_history_window_secs_str("abc").is_err());

    assert_eq!(parse_history_size_mb_str("").expect("empty"), None);
    assert_eq!(parse_history_size_mb_str("512").expect("512m"), Some(512 * 1024 * 1024));
    assert!(parse_history_size_mb_str("0").is_err());
    assert!(parse_history_size_mb_str("9999999999999999").is_err());
    assert!(parse_history_size_mb_str("nope").is_err());
}

#[test]
fn sweep_idle_branches_deletes_only_expired_unprotected_inactive_branches() {
    let db = Database::in_memory().expect("db");
    db.create_branch("idle-drop", "main").expect("create idle-drop");
    db.create_branch("busy-keep", "main").expect("create busy-keep");
    let busy_id = db.engine().branches().get(&BranchRef::name("busy-keep")).expect("busy").id;
    let policy = QuotaPolicy {
        max_delta_bytes: None,
        idle_ttl: Some(Duration::from_secs(60)),
        exempt_branches: Vec::new(),
    };
    let tracker = BranchActivityTracker::new();
    let future_now = crate::humanize::now_unix_ms().saturating_add(120_000);
    let deleted = sweep_idle_branches(&db, &policy, &tracker, future_now, |id| *id == busy_id);
    assert_eq!(deleted, vec!["idle-drop".to_string()]);
    let remaining: Vec<String> = db.list_branches(false).expect("list").into_iter().map(|b| b.name).collect();
    assert!(remaining.contains(&"main".to_string()));
    assert!(remaining.contains(&"busy-keep".to_string()));
    assert!(!remaining.contains(&"idle-drop".to_string()));
}

#[test]
fn parse_listen_addresses_handles_empty_wildcard_and_dedup() {
    assert_eq!(parse_listen_addresses(""), Vec::<String>::new());
    assert_eq!(parse_listen_addresses("  ,  "), Vec::<String>::new());
    assert_eq!(parse_listen_addresses("*"), vec!["0.0.0.0"]);
    assert_eq!(parse_listen_addresses(" 127.0.0.1 , *, ::1, 127.0.0.1 "), vec!["127.0.0.1", "0.0.0.0", "::1"]);
    assert_eq!(parse_listen_addresses("[::1], ::1, localhost, LOCALHOST"), vec!["::1", "localhost"]);
    assert_eq!(format_host_port("::1", 5432), "[::1]:5432");
    assert_eq!(format_host_port("[::1]", 5432), "[::1]:5432");
    assert_eq!(format_host_port("127.0.0.1", 5432), "127.0.0.1:5432");
}

#[test]
fn parse_oidc_from_enforces_exclusivity_length_and_no_secret_echo() {
    use std::collections::HashMap;
    let map_lookup = |pairs: &[(&str, &str)]| {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k: &str| Ok(m.get(k).cloned())
    };
    assert!(parse_oidc_from(map_lookup(&[])).expect("unset").is_none());
    assert!(parse_oidc_from(map_lookup(&[("PGARBOR_OIDC_ISSUER", "https://idp")])).is_err());
    let short = "super-short-secret-value";
    let err = parse_oidc_from(map_lookup(&[
        ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
        ("PGARBOR_OIDC_HS256_SECRET", short),
    ])).expect_err("short secret");
    assert!(!err.message.contains(short), "secret leaked in error: {}", err.message);
    let good_secret = "0123456789abcdef0123456789abcdef";
    assert!(parse_oidc_from(map_lookup(&[
        ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
        ("PGARBOR_OIDC_HS256_SECRET", good_secret), ("PGARBOR_OIDC_HS256_SECRET_ENV", "MY_SEC"),
    ])).is_err());
    let dir = tempfile::tempdir().expect("td");
    let sec_path = dir.path().join("oidc.key");
    std::fs::write(&sec_path, format!("{good_secret}\n")).expect("write");
    let auth = parse_oidc_from(map_lookup(&[
        ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
        ("PGARBOR_OIDC_HS256_SECRET_FILE", sec_path.to_str().expect("utf8")),
        ("PGARBOR_OIDC_KID", "k1"), ("PGARBOR_OIDC_LEEWAY_SECS", "30"),
        ("PGARBOR_OIDC_ALLOWED_ROLES", "app, admin"), ("PGARBOR_OIDC_REQUIRE_EMAIL_VERIFIED", "false"),
        ("PGARBOR_OIDC_REQUIRE_TYP_JWT", "true"),
    ])).expect("valid").expect("some");
    assert_eq!(auth.config().leeway_secs, 30);
    assert!(!auth.config().require_email_verified && auth.config().require_typ_jwt);
    assert!(auth.config().allowed_roles.as_ref().is_some_and(|r| r.contains("app") && r.contains("admin")));
    #[cfg(unix)]
    {
        let link = dir.path().join("oidc-link.key");
        std::os::unix::fs::symlink(&sec_path, &link).expect("symlink");
        assert!(parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_HS256_SECRET_FILE", link.to_str().expect("utf8")),
        ])).is_err());
    }
    assert!(parse_oidc_from(map_lookup(&[
        ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
        ("PGARBOR_OIDC_HS256_SECRET_ENV", "MY_OIDC_SEC"), ("MY_OIDC_SEC", good_secret),
        ("PGARBOR_OIDC_LEEWAY_SECS", "301"),
    ])).is_err());
    assert!(parse_oidc_from(map_lookup(&[
        ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
        ("PGARBOR_OIDC_HS256_SECRET", good_secret), ("PGARBOR_OIDC_ALLOWED_ROLES", " , "),
    ])).is_err());
    // Blank and leading/trailing-whitespace KID must be rejected (B-P2-3, B-P2-5).
    for padded_kid in ["   ", " k1", "k1 ", "\tk1", "k1\t"] {
        let err = parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_HS256_SECRET", good_secret), ("PGARBOR_OIDC_KID", padded_kid),
        ])).expect_err("blank or padded kid");
        assert!(err.message.contains("PGARBOR_OIDC_KID"), "kid={padded_kid:?} -> {}", err.message);
    }
    // Control and invisible formatting characters in PGARBOR_OIDC_KID must be rejected (B-P2-W51-4, B-1).
    for bad_kid in [
        "k1\u{0000}", "k1\n", "k\u{00AD}1", "k\u{034F}1", "\u{061C}k1", "k\u{180E}1",
        "k\u{200B}1", "k\u{200C}1", "k\u{200D}1", "k\u{2060}1", "\u{FEFF}k1", "k\u{202E}1",
    ] {
        let err = parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_HS256_SECRET", good_secret), ("PGARBOR_OIDC_KID", bad_kid),
        ])).expect_err("bad kid");
        assert!(
            err.message.contains("control or invisible formatting characters"),
            "kid={bad_kid:?} -> {}",
            err.message
        );
    }
    // Oversized KID (> 256 bytes) must be rejected via try_with_kid (B-1).
    let long_kid = "k".repeat(257);
    let err = parse_oidc_from(map_lookup(&[
        ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
        ("PGARBOR_OIDC_HS256_SECRET", good_secret), ("PGARBOR_OIDC_KID", &long_kid),
    ])).expect_err("oversized kid");
    assert!(err.message.contains("256"), "oversized kid error -> {}", err.message);
    // Asymmetric files mutually exclusive with HS256 and each other.
    let jwks_path = dir.path().join("jwks.json");
    let pem_path = dir.path().join("pub.pem");
    std::fs::write(&jwks_path, b"{\"keys\":[]}").expect("write jwks");
    std::fs::write(&pem_path, b"-----BEGIN PUBLIC KEY-----\n-----END PUBLIC KEY-----\n").expect("write pem");
    let jwks_s = jwks_path.to_str().expect("utf8");
    let pem_s = pem_path.to_str().expect("utf8");
    for pairs in [
        vec![("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"), ("PGARBOR_OIDC_JWKS_FILE", jwks_s), ("PGARBOR_OIDC_PUBLIC_KEY_FILE", pem_s)],
        vec![("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"), ("PGARBOR_OIDC_JWKS_FILE", jwks_s), ("PGARBOR_OIDC_HS256_SECRET", good_secret)],
        vec![("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"), ("PGARBOR_OIDC_PUBLIC_KEY_FILE", pem_s), ("PGARBOR_OIDC_HS256_SECRET", good_secret)],
    ] {
        let err = parse_oidc_from(map_lookup(&pairs)).expect_err("must reject multiple sources");
        assert!(err.message.contains("exactly one"), "{}", err.message);
    }
    #[cfg(unix)]
    {
        let jwks_link = dir.path().join("jwks-link.json");
        std::os::unix::fs::symlink(&jwks_path, &jwks_link).expect("symlink");
        let err = parse_oidc_from(map_lookup(&[
            ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
            ("PGARBOR_OIDC_JWKS_FILE", jwks_link.to_str().expect("utf8")),
        ])).expect_err("symlink jwks");
        assert!(err.message.contains("PGARBOR_OIDC_JWKS_FILE"), "{}", err.message);
    }
    // Single JWKS/PEM source reaches AsymmetricVerifier loader (not rejected by env parser).
    let jwks_err = parse_oidc_from(map_lookup(&[
        ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
        ("PGARBOR_OIDC_JWKS_FILE", jwks_s),
    ])).expect_err("jwks stub/empty");
    assert!(!jwks_err.message.contains("exactly one") && !jwks_err.message.contains("could not open"), "{}", jwks_err.message);
    let pem_err = parse_oidc_from(map_lookup(&[
        ("PGARBOR_OIDC_ISSUER", "https://idp"), ("PGARBOR_OIDC_AUDIENCE", "pgarbor"),
        ("PGARBOR_OIDC_PUBLIC_KEY_FILE", pem_s),
    ])).expect_err("pem stub/invalid");
    assert!(!pem_err.message.contains("exactly one") && !pem_err.message.contains("could not open"), "{}", pem_err.message);
}

#[test]
fn parse_masking_config_validates_rules_salt_keys_and_files() {
    use std::collections::HashMap;
    let toml_ok = r#"
        salt = "my-secret-salt"

        [[rules]]
        table = "users"
        column = "email"
        rule = "salted_email"
        exempt_roles = ["admin"]
        exempt_branches = ["staging"]

        [[rules]]
        schema = "billing"
        table = "cards"
        column = "number"
        rule = "last4"
    "#;
    let parsed = parse_masking_config_toml(toml_ok).expect("valid masking config");
    assert_eq!(parsed.salt, b"my-secret-salt");
    let email_pol = parsed.registry.policy_for("public", "users", "email").expect("email policy");
    assert_eq!(email_pol.rule, pgarbor::MaskRule::SaltedEmail);
    assert!(email_pol.exempt_roles.contains("admin"));
    assert!(email_pol.exempt_branches.contains("staging"));
    let card_pol = parsed.registry.policy_for("billing", "cards", "number").expect("card policy");
    assert_eq!(card_pol.rule, pgarbor::MaskRule::Last4);

    // Unkeyed-only config does not require salt.
    let unkeyed = "[[rules]]\ntable = \"u\"\ncolumn = \"ssn\"\nrule = \"redact\"\n";
    assert!(parse_masking_config_toml(unkeyed).expect("unkeyed ok").salt.is_empty());

    // Keyed rule without salt fails closed.
    let keyed_no_salt = "[[rules]]\ntable = \"u\"\ncolumn = \"ssn\"\nrule = \"salted_hash\"\n";
    assert!(parse_masking_config_toml(keyed_no_salt).is_err());

    // Unknown rule names (including zero/constant) and unknown keys fail closed.
    for bad in [
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"zero\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"constant\"\n",
        "bogus = true\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nunknown = 1\n",
        "[[rules]]\nschema = \"\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
        // Wave 48: B-P2-3 whitespace salt, padded identifiers, and duplicate target rules.
        "salt = \"   \\t\\n \"\n[[rules]]\ntable = \"u\"\ncolumn = \"ssn\"\nrule = \"salted_hash\"\n",
        "[[rules]]\nschema = \" public\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u \"\ncolumn = \"c\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \" c\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\" admin\"]\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"staging \"]\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n[[rules]]\nschema = \"public\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"redact\"\n",
        // Wave 49: NUL and control characters rejected in masking identifiers and exemptions.
        "[[rules]]\nschema = \"pub\\u0000lic\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\\nb\"\ncolumn = \"c\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u007fd\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"adm\\tin\"]\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"st\\u001faging\"]\n",
        // Wave 50: Unicode C1 control characters (U+0080..=U+009F) rejected as well.
        "[[rules]]\nschema = \"pub\\u0085lic\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u009bd\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"adm\\u0080in\"]\n",
        // Wave 51: line/paragraph separators and Unicode bidi format chars rejected as well.
        "[[rules]]\nschema = \"pub\\u2028lic\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\\u2029b\"\ncolumn = \"c\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u200ed\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u200fd\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"adm\\u202ain\"]\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"adm\\u202ein\"]\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"st\\u2066aging\"]\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"st\\u2069aging\"]\n",
        // Wave 52: B-P2-W51-4 — soft hyphen, ALM, ZWSP/ZWNJ/ZWJ, and BOM rejected too.
        "[[rules]]\nschema = \"pub\\u00adlic\"\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\\u061cb\"\ncolumn = \"c\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u200bd\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u200cd\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u200dd\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"\\ufeffadmin\"]\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"st\\u200baging\"]\n",
        // Wave 54: B-1 shared is_forbidden_kid_char rejects U+034F, U+180E, and U+2060 too.
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\\u034fd\"\nrule = \"keep\"\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_roles = [\"adm\\u180ein\"]\n",
        "[[rules]]\ntable = \"u\"\ncolumn = \"c\"\nrule = \"keep\"\nexempt_branches = [\"st\\u2060aging\"]\n",
    ] {
        let err = parse_masking_config_toml(bad).expect_err(&format!("expected rejected: {bad}"));
        if bad.contains("\\u") {
            assert!(
                err.message.contains("control or invisible formatting characters"),
                "bad={bad} -> {}",
                err.message
            );
        }
    }

    // File + env fallback + symlink check.
    let dir = tempfile::tempdir().expect("td");
    let cfg_path = dir.path().join("mask.toml");
    std::fs::write(&cfg_path, toml_ok).expect("write");
    let env_map: HashMap<String, String> = [("PGARBOR_MASKING_CONFIG".to_string(), cfg_path.to_str().expect("utf8").to_string())].into_iter().collect();
    let lookup = |k: &str| Ok(env_map.get(k).cloned());
    assert!(load_masking_config_from(None, lookup).expect("from env").is_some());
    assert!(load_masking_config_from(Some(&cfg_path), |_| Ok(None)).expect("from cli").is_some());
    assert!(load_masking_config_from(None, |_| Ok(None)).expect("unset").is_none());
    #[cfg(unix)]
    {
        let link = dir.path().join("mask-link.toml");
        std::os::unix::fs::symlink(&cfg_path, &link).expect("symlink");
        assert!(load_masking_config_from(Some(&link), |_| Ok(None)).is_err());
    }
}
