// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
use super::*;

fn default_suites() -> Vec<rustls::SupportedCipherSuite> {
    rustls::crypto::aws_lc_rs::default_provider().cipher_suites
}

fn write_self_signed(dir: &tempfile::TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).expect("self-signed");
    let cert_path = dir.path().join("server.crt");
    let key_path = dir.path().join("server.key");
    std::fs::write(&cert_path, cert.cert.pem()).expect("write cert");
    std::fs::write(&key_path, cert.key_pair.serialize_pem()).expect("write key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).expect("chmod key");
    }
    (cert_path, key_path)
}

#[test]
fn all_aws_lc_rs_cipher_suites_are_mapped() {
    let suites = rustls::crypto::aws_lc_rs::ALL_CIPHER_SUITES;
    assert!(!suites.is_empty());
    for suite in suites {
        let (name, bits) = cipher_stats(suite.suite())
            .unwrap_or_else(|err| panic!("suite {:?} failed to map: {err}", suite.suite()));
        assert!(!name.is_empty(), "suite {:?} mapped to empty name", suite.suite());
        assert!(matches!(bits, 128 | 256), "suite {:?} mapped to unexpected bits {bits}", suite.suite());
    }
    for suite in default_suites() {
        let (name, bits) = cipher_stats(suite.suite())
            .unwrap_or_else(|err| panic!("default suite {:?} failed to map: {err}", suite.suite()));
        assert!(!name.is_empty());
        assert!(matches!(bits, 128 | 256));
    }
}

#[test]
fn default_cipher_policy_preserves_all_default_suites() {
    let defaults = default_suites();
    let policy = TlsCipherPolicy::default();
    assert_eq!(policy.ssl_ciphers, "HIGH:MEDIUM:+3DES:!aNULL");
    assert_eq!(policy.ssl_tls13_ciphers, "");
    assert!(policy.prefer_server_ciphers);
    let filtered = filter_cipher_suites(&defaults, &policy).expect("default filter");
    let got: Vec<_> = filtered.iter().map(|s| s.suite()).collect();
    let want: Vec<_> = defaults.iter().map(|s| s.suite()).collect();
    assert_eq!(got, want);
}

#[test]
fn filter_tls13_single_suite_and_exclude_chacha20() {
    let defaults = default_suites();
    let policy = TlsCipherPolicy {
        ssl_ciphers: "HIGH:!CHACHA20".into(),
        ssl_tls13_ciphers: "TLS_AES_256_GCM_SHA384".into(),
        prefer_server_ciphers: true,
    };
    let filtered = filter_cipher_suites(&defaults, &policy).expect("filtered");
    let tls13: Vec<_> = filtered
        .iter()
        .filter(|s| s.version() == &rustls::version::TLS13)
        .map(|s| s.suite())
        .collect();
    assert_eq!(tls13, vec![rustls::CipherSuite::TLS13_AES_256_GCM_SHA384]);
    let tls12: Vec<_> = filtered
        .iter()
        .filter(|s| s.version() == &rustls::version::TLS12)
        .collect();
    assert!(!tls12.is_empty());
    assert!(
        tls12.iter().all(|s| !cipher_stats(s.suite()).expect("name").0.contains("CHACHA20")),
        "TLS 1.2 CHACHA20 suite must be excluded"
    );

    let excl13 = TlsCipherPolicy {
        ssl_ciphers: "!CHACHA20".into(),
        ssl_tls13_ciphers: "!CHACHA20".into(),
        prefer_server_ciphers: false,
    };
    let filtered_excl = filter_cipher_suites(&defaults, &excl13).expect("excl");
    assert!(
        filtered_excl.iter().all(|s| !cipher_stats(s.suite()).expect("name").0.contains("CHACHA20")),
        "all CHACHA20 suites must be excluded"
    );
}

#[test]
fn filter_cipher_suites_rejects_empty_and_invalid_specs() {
    let defaults = default_suites();
    for bad in [
        TlsCipherPolicy { ssl_ciphers: String::new(), ..Default::default() },
        TlsCipherPolicy { ssl_ciphers: "NOT_A_CIPHER".into(), ..Default::default() },
        TlsCipherPolicy { ssl_ciphers: "MEDIUM".into(), ..Default::default() },
        TlsCipherPolicy { ssl_ciphers: "TLS_AES_256_GCM_SHA384".into(), ..Default::default() },
        TlsCipherPolicy { ssl_tls13_ciphers: "NOT_A_TLS13_SUITE".into(), ..Default::default() },
        TlsCipherPolicy { ssl_tls13_ciphers: ":".into(), ..Default::default() },
    ] {
        let err = filter_cipher_suites(&defaults, &bad).expect_err("must reject invalid cipher policy");
        assert_eq!(err.sqlstate.code(), "22023", "policy={bad:?}");
    }
}

#[test]
fn build_server_config_applies_ignore_client_order_and_reload_preserves_policy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (cert_path, key_path) = write_self_signed(&dir);

    let policy_off = TlsCipherPolicy {
        ssl_ciphers: "HIGH:!CHACHA20".into(),
        ssl_tls13_ciphers: "TLS_AES_256_GCM_SHA384".into(),
        prefer_server_ciphers: false,
    };
    let (cfg_off, _) = build_server_config(&cert_path, &key_path, "TLSv1.2", None, &policy_off).expect("build off");
    assert!(!cfg_off.ignore_client_order);

    let mut srv = ServerConfig::loopback("main");
    srv.cipher_policy = TlsCipherPolicy {
        ssl_ciphers: "HIGH:!CHACHA20".into(),
        ssl_tls13_ciphers: "TLS_AES_256_GCM_SHA384".into(),
        prefer_server_ciphers: true,
    };
    srv.require_tls(&cert_path, &key_path, "TLSv1.2").expect("require tls");
    let id = srv.tls_identity.as_ref().expect("identity");
    assert!(id.reloadable().current_config().ignore_client_order);
    let settings = id.settings();
    assert!(settings.iter().any(|(k, v)| k == "ssl_ciphers" && v == "HIGH:!CHACHA20"));
    assert!(settings.iter().any(|(k, v)| k == "ssl_tls13_ciphers" && v == "TLS_AES_256_GCM_SHA384"));
    assert!(settings.iter().any(|(k, v)| k == "ssl_prefer_server_ciphers" && v == "on"));

    id.reload().expect("reload preserves policy");
    let reloaded = id.reloadable().current_config();
    assert!(reloaded.ignore_client_order);
    assert!(
        reloaded
            .crypto_provider()
            .cipher_suites
            .iter()
            .all(|s| !cipher_stats(s.suite()).expect("name").0.contains("CHACHA20"))
    );
}
