// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Live asymmetric TLS E2E and core JWT/HS256/JWKS unit tests for OIDC auth.
use super::*;

#[test]
fn asymmetric_rs256_and_es256_live_wire_tls_e2e() {
    let db = seed_db();
    let dir = tempfile::tempdir().expect("tempdir");
    let (cert_path, key_path, ca_pem) = write_test_tls_certs(dir.path());
    let hba_path = dir.path().join("pg_hba.conf");
    std::fs::write(&hba_path, "hostssl all alice 127.0.0.1/32 oidc\n").expect("write hba");
    let rules = Rules::load(&hba_path).expect("load hba");

    // Mixed JWKS containing both RS256 and ES256 keys.
    let (ec_kp, _ec_pem, _ec_cert, ec_x, ec_y) = gen_p256_pair();
    let jwks = format!(
        r#"{{"keys":[
            {{"kty":"RSA","use":"sig","alg":"RS256","kid":"rsa-live","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},
            {{"kty":"EC","crv":"P-256","use":"sig","alg":"ES256","kid":"ec-live","x":"{ec_x}","y":"{ec_y}"}}
        ]}}"#
    );
    let verifier = AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).expect("mixed jwks");
    let oidc = OidcAuth::new(OidcConfig::new(ISSUER, AUDIENCE), Arc::new(verifier)).expect("oidc");

    let mut tls_cfg = ServerConfig::loopback("main");
    tls_cfg.require_tls(&cert_path, &key_path, "TLSv1.3").expect("tls");
    tls_cfg.hba = Some(Arc::new(std::sync::RwLock::new(rules)));
    tls_cfg.oidc = Some(oidc);
    let server = Server::start(db, tls_cfg).expect("start server");
    let addr = server.tcp_addr().expect("addr");

    let now = now_secs();
    let payload = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","iat":{},"exp":{}}}"#, now - 5, now + 300);

    // RS256 live TLS auth succeeds.
    let rs_tok = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256","typ":"JWT","kid":"rsa-live"}"#, &payload);
    let mut s = tls_connect(addr, &ca_pem);
    oidc_wire_exchange(&mut s, "alice", &rs_tok).expect("rs256 live ok");
    write_frame(&mut s, b'X', b"");

    // ES256 live TLS auth succeeds.
    let ec_tok = sign_es256(&ec_kp, r#"{"alg":"ES256","typ":"JWT","kid":"ec-live"}"#, &payload);
    let mut s = tls_connect(addr, &ca_pem);
    oidc_wire_exchange(&mut s, "alice", &ec_tok).expect("es256 live ok");
    write_frame(&mut s, b'X', b"");

    // HS256 alg-confusion token rejected over live TLS.
    let hs_tok = sign_token(r#"{"alg":"HS256","kid":"rsa-live"}"#, &payload, SECRET);
    let mut s = tls_connect(addr, &ca_pem);
    assert!(oidc_wire_exchange(&mut s, "alice", &hs_tok).is_err());

    server.shutdown().expect("shutdown");
}

// --- Core JWT/HS256 unit tests (moved from oidc.rs) ---


const UNIT_SECRET: &[u8] = b"super-secret-hs256-key-for-tests";
const NOW: i64 = 1_700_000_000;

fn sign_hs256(header_json: &str, payload_json: &str, secret: &[u8]) -> String {
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
        URL_SAFE_NO_PAD.encode(payload_json.as_bytes())
    );
    let sig = pgarbor_common::crypto::hmac_sha256(secret, input.as_bytes());
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig))
}

fn base_config() -> OidcConfig {
    OidcConfig::new("https://idp.example.com", "pgarbor")
}

#[test]
fn valid_hs256_token_with_string_and_array_aud() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    let p1 = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","sub":"u-1","preferred_username":"alice","exp":{}}}"#, NOW + 300);
    let c1 = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256","typ":"JWT"}"#, &p1, UNIT_SECRET), &verifier, NOW).expect("valid");
    assert_eq!(c1.iss, "https://idp.example.com");
    assert_eq!(c1.aud, vec!["pgarbor"]);
    assert_eq!(cfg.resolve_role(&c1).expect("role"), "alice");

    let p2 = format!(r#"{{"iss":"https://idp.example.com","aud":["other","pgarbor"],"sub":"u-2","exp":{}}}"#, NOW + 300);
    let c2 = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &p2, UNIT_SECRET), &verifier, NOW).expect("valid arr");
    assert_eq!(c2.aud, vec!["other", "pgarbor"]);
    assert_eq!(cfg.resolve_role(&c2).expect("role"), "u-2");
}

#[test]
fn rejects_alg_none_and_unsupported_algorithms() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    let payload = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW + 300);
    for alg in ["none", "NONE", "None", "RS256", "HS384"] {
        let tok = sign_hs256(&format!(r#"{{"alg":"{alg}","typ":"JWT"}}"#), &payload, UNIT_SECRET);
        assert_eq!(cfg.verify_token(&tok, &verifier, NOW).expect_err("reject").sqlstate.code(), "28000", "alg={alg}");
    }
}

#[test]
fn rejects_malformed_base64_and_structure() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    for bad in ["", "only.two", "a.b.c.d", "..", "!!!.!!!.!!!", "eyJhbGciOiJIUzI1NiJ9=.e30=.abc="] {
        assert_eq!(cfg.verify_token(bad, &verifier, NOW).expect_err("reject").sqlstate.code(), "28000", "tok={bad}");
    }
    let dup = format!(r#"{{"iss":"https://evil","iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW + 300);
    assert!(cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &dup, UNIT_SECRET), &verifier, NOW).is_err());
}

#[test]
fn rejects_tampered_payload_signature_and_wrong_secret() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    let payload = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","preferred_username":"alice","exp":{}}}"#, NOW + 300);
    let tok = sign_hs256(r#"{"alg":"HS256"}"#, &payload, UNIT_SECRET);
    let parts: Vec<&str> = tok.split('.').collect();

    let forged_p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","preferred_username":"postgres","exp":{}}}"#, NOW + 300);
    let forged = format!("{}.{}.{}", parts[0], URL_SAFE_NO_PAD.encode(forged_p.as_bytes()), parts[2]);
    assert!(cfg.verify_token(&forged, &verifier, NOW).is_err());

    let mut sig = URL_SAFE_NO_PAD.decode(parts[2]).expect("sig");
    sig[0] ^= 0x01;
    assert!(cfg.verify_token(&format!("{}.{}.{}", parts[0], parts[1], URL_SAFE_NO_PAD.encode(&sig)), &verifier, NOW).is_err());
    assert!(cfg.verify_token(&tok, &Hs256Verifier::new(b"wrong-secret-key").expect("v"), NOW).is_err());
    assert!(Hs256Verifier::new(Vec::<u8>::new()).is_err());
}

#[test]
fn rejects_missing_or_wrong_iss_and_aud() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    for payload in [
        format!(r#"{{"aud":"pgarbor","exp":{}}}"#, NOW + 300),
        format!(r#"{{"iss":"https://other.example","aud":"pgarbor","exp":{}}}"#, NOW + 300),
        format!(r#"{{"iss":"https://idp.example.com","exp":{}}}"#, NOW + 300),
        format!(r#"{{"iss":"https://idp.example.com","aud":"other","exp":{}}}"#, NOW + 300),
        format!(r#"{{"iss":"https://idp.example.com","aud":[],"exp":{}}}"#, NOW + 300),
    ] {
        let tok = sign_hs256(r#"{"alg":"HS256"}"#, &payload, UNIT_SECRET);
        assert!(cfg.verify_token(&tok, &verifier, NOW).is_err(), "payload={payload}");
    }
}

#[test]
fn enforces_exp_nbf_future_iat_and_leeway_cap() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config().with_leeway_secs(30);
    let mk = |p: String| sign_hs256(r#"{"alg":"HS256"}"#, &p, UNIT_SECRET);
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - 30)), &verifier, NOW).is_err());
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - 29)), &verifier, NOW).is_ok());
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"nbf":{}}}"#, NOW + 600, NOW + 31)), &verifier, NOW).is_err());
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"nbf":{}}}"#, NOW + 600, NOW + 30)), &verifier, NOW).is_ok());
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"iat":{}}}"#, NOW + 600, NOW + 31)), &verifier, NOW).is_err());
    assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"iat":{}}}"#, NOW + 600, NOW + 30)), &verifier, NOW).is_ok());

    let capped = base_config().with_leeway_secs(99_999);
    assert_eq!(capped.leeway_secs, MAX_LEEWAY_SECS);
    assert!(capped.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - MAX_LEEWAY_SECS - 1)), &verifier, NOW).is_err());
    assert!(capped.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - MAX_LEEWAY_SECS + 1)), &verifier, NOW).is_ok());
}

#[test]
fn default_requires_email_verified_and_rejects_control_escapes() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config();
    assert!(cfg.require_email_verified);
    let p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","email":"bob@example.com","exp":{}}}"#, NOW + 60);
    let claims = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &p, UNIT_SECRET), &verifier, NOW).expect("tok");
    assert!(cfg.resolve_role(&claims).is_err());
    for esc in [r"\u0000", r"\u0001", r"\u001f"] {
        let bad = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","sub":"a{esc}b","exp":{}}}"#, NOW + 60);
        assert!(cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &bad, UNIT_SECRET), &verifier, NOW).is_err(), "esc={esc}");
    }
}

#[test]
fn role_mapping_precedence_email_verified_and_allowlist() {
    let verifier = Hs256Verifier::new(UNIT_SECRET).expect("verifier");
    let cfg = base_config()
        .with_require_email_verified(true)
        .with_allowed_roles(["alice", "bob@example.com", "sub-99"]);
    let check = |body: &str| {
        let p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor",{body},"exp":{}}}"#, NOW + 60);
        let c = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &p, UNIT_SECRET), &verifier, NOW).expect("tok");
        cfg.resolve_role(&c)
    };
    assert_eq!(check(r#""preferred_username":"alice","email":"bob@example.com","email_verified":true,"sub":"sub-99""#).expect("r1"), "alice");
    assert_eq!(check(r#""preferred_username":"  ","email":"bob@example.com","email_verified":false,"sub":"sub-99""#).expect("r2"), "sub-99");
    assert!(check(r#""preferred_username":"mallory""#).is_err());
    let nul_p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","preferred_username":"alice\u0000admin","exp":{}}}"#, NOW + 60);
    assert!(cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &nul_p, UNIT_SECRET), &verifier, NOW).is_err());
}

#[test]
fn pluggable_signature_verifier_supports_custom_kms_hook() {
    struct MockRs256Verifier;
    impl SignatureVerifier for MockRs256Verifier {
        fn supports_alg(&self, alg: &str) -> bool { alg == "RS256" }
        fn verify(&self, alg: &str, kid: Option<&str>, _input: &[u8], sig: &[u8]) -> Result<()> {
            if alg == "RS256" && kid == Some("kms-key-1") && sig == b"kms-ok" {
                Ok(())
            } else {
                Err(auth_error("mock kms rejected"))
            }
        }
    }
    let cfg = base_config().with_require_typ_jwt(true);
    let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT","kid":"kms-key-1"}"#);
    let payload = URL_SAFE_NO_PAD.encode(
        format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","sub":"svc","exp":{}}}"#, NOW + 60).as_bytes(),
    );
    let claims = cfg.verify_token(&format!("{hdr}.{payload}.{}", URL_SAFE_NO_PAD.encode(b"kms-ok")), &MockRs256Verifier, NOW).expect("ok");
    assert_eq!(cfg.resolve_role(&claims).expect("role"), "svc");
    assert!(cfg.verify_token(&format!("{hdr}.{payload}.{}", URL_SAFE_NO_PAD.encode(b"kms-no")), &MockRs256Verifier, NOW).is_err());
    let no_typ = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","kid":"kms-key-1"}"#);
    assert!(cfg.verify_token(&format!("{no_typ}.{payload}.{}", URL_SAFE_NO_PAD.encode(b"kms-ok")), &MockRs256Verifier, NOW).is_err());
}

fn wrap_der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 5);
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push(len as u8);
    }
    out.extend_from_slice(content);
    out
}

fn build_rsa_spki_pem(raw_modulus: &[u8], raw_exponent: &[u8]) -> String {
    let mut rsa_body = wrap_der_tlv(0x02, raw_modulus);
    rsa_body.extend_from_slice(&wrap_der_tlv(0x02, raw_exponent));
    let rsa_seq = wrap_der_tlv(0x30, &rsa_body);
    let mut bitstring_body = vec![0x00];
    bitstring_body.extend_from_slice(&rsa_seq);
    // AlgorithmIdentifier: OID 1.2.840.113549.1.1.1 + NULL
    let alg_id: &[u8] = &[
        0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
    ];
    let mut spki_body = alg_id.to_vec();
    spki_body.extend_from_slice(&wrap_der_tlv(0x03, &bitstring_body));
    let spki = wrap_der_tlv(0x30, &spki_body);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&spki);
    format!("-----BEGIN PUBLIC KEY-----\n{b64}\n-----END PUBLIC KEY-----\n")
}

#[test]
fn jwks_rejects_duplicate_keyless_signing_keys() {
    // Two signing keys with no `kid` must be rejected.
    let dup_none = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},{{"kty":"RSA","use":"sig","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(dup_none.as_bytes(), None).is_err());

    // Explicit `kid: null` duplicates must also be rejected.
    let dup_null = format!(
        r#"{{"keys":[{{"kty":"RSA","kid":null,"n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},{{"kty":"RSA","kid":null,"n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(dup_null.as_bytes(), None).is_err());

    // A single keyless signing key (alone or alongside a keyed one) remains valid.
    let single_none = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(single_none.as_bytes(), None).is_ok());
    let one_none_one_keyed = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},{{"kty":"RSA","use":"sig","kid":"rsa-b","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(one_none_one_keyed.as_bytes(), None).is_ok());
}

#[test]
fn jwks_rejects_private_key_field_d() {
    let (_kp, _pem, _cert, ec_x, ec_y) = gen_p256_pair();
    let rsa_priv = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"priv-rsa","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}","d":"AQAB"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(rsa_priv.as_bytes(), None).is_err());

    let ec_priv = format!(
        r#"{{"keys":[{{"kty":"EC","crv":"P-256","use":"sig","kid":"priv-ec","x":"{ec_x}","y":"{ec_y}","d":"AQAB"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(ec_priv.as_bytes(), None).is_err());

    // Even non-signing JWKs must not carry private key field `d`.
    let enc_priv = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"enc","kid":"priv-enc","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}","d":"AQAB"}},{{"kty":"RSA","use":"sig","kid":"ok-rsa","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(enc_priv.as_bytes(), None).is_err());
}

#[test]
fn spki_rejects_negative_and_non_minimal_der_rsa_integers() {
    let valid_n = URL_SAFE_NO_PAD.decode(TEST_RSA_A_N).expect("decode modulus");
    let valid_e = [0x01u8, 0x00, 0x01];

    // Baseline: minimal positive modulus (single 0x00 sign byte because MSB is set) succeeds.
    let mut minimal_n = vec![0x00];
    minimal_n.extend_from_slice(&valid_n);
    assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&minimal_n, &valid_e).as_bytes(), None).is_ok());

    // Negative modulus (MSB set without leading 0x00) rejected.
    assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&valid_n, &valid_e).as_bytes(), None).is_err());

    // Non-minimal modulus (double leading 0x00) rejected.
    let mut non_minimal_n = vec![0x00, 0x00];
    non_minimal_n.extend_from_slice(&valid_n);
    assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&non_minimal_n, &valid_e).as_bytes(), None).is_err());

    // Negative exponent (MSB set without leading 0x00) rejected.
    let neg_e = [0x81u8];
    assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&minimal_n, &neg_e).as_bytes(), None).is_err());

    // Non-minimal exponent (leading 0x00 before byte with MSB clear) rejected.
    let non_minimal_e = [0x00u8, 0x01, 0x00, 0x01];
    assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&minimal_n, &non_minimal_e).as_bytes(), None).is_err());
}

#[test]
fn jwks_accepts_documents_up_to_one_mib() {
    let prefix = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"rsa-big","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]"#
    );
    let exact_len = 1024 * 1024;
    let exact_padding = " ".repeat(exact_len - prefix.len() - 1);
    let exact_jwks = format!("{prefix}{exact_padding}}}");
    assert_eq!(exact_jwks.len(), exact_len);
    assert!(AsymmetricVerifier::from_jwks_json(exact_jwks.as_bytes(), None).is_ok());

    let one_over = format!("{prefix}{} }}", " ".repeat(exact_len - prefix.len() - 1));
    assert_eq!(one_over.len(), exact_len + 1);
    assert!(AsymmetricVerifier::from_jwks_json(one_over.as_bytes(), None).is_err());

    let too_large = " ".repeat(exact_len + 1);
    assert!(AsymmetricVerifier::from_jwks_json(too_large.as_bytes(), None).is_err());
}

#[test]
fn jwks_high_key_count_indexed_lookup_and_empty_kid() {
    let mut entries = Vec::with_capacity(256);
    for i in 0..255 {
        entries.push(format!(
            r#"{{"kty":"RSA","use":"sig","alg":"RS256","kid":"k-{i}","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}"#
        ));
    }
    entries.push(format!(
        r#"{{"kty":"RSA","use":"sig","alg":"RS256","kid":"k-target","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}"#
    ));
    let jwks = format!(r#"{{"keys":[{}]}}"#, entries.join(","));
    let verifier = AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).expect("high-key-count jwks");
    let cfg = OidcConfig::new(ISSUER, AUDIENCE);
    let now = now_secs();
    let payload = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now + 300);

    let tok_target = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256","kid":"k-target"}"#, &payload);
    assert_eq!(cfg.verify_token(&tok_target, &verifier, now).expect("target").sub.as_deref(), Some("alice"));

    let tok_first = sign_rs256(TEST_RSA_B_PRIV_PKCS8_B64, r#"{"alg":"RS256","kid":"k-0"}"#, &payload);
    assert_eq!(cfg.verify_token(&tok_first, &verifier, now).expect("first").sub.as_deref(), Some("alice"));

    let tok_empty = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256","kid":""}"#, &payload);
    assert!(cfg.verify_token(&tok_empty, &verifier, now).is_err(), "empty kid must not match");
    let tok_missing = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256"}"#, &payload);
    assert!(cfg.verify_token(&tok_missing, &verifier, now).is_err(), "missing kid must not match");

    // Empty kid rejected at JWKS load time (as JWK field and as expected_kid).
    let empty_kid_jwks = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(empty_kid_jwks.as_bytes(), None).is_err());
    assert!(AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), Some(String::new())).is_err());
}

#[test]
fn from_pem_and_jwks_reject_invalid_expected_kid_before_parsing() {
    let valid_n = URL_SAFE_NO_PAD.decode(TEST_RSA_A_N).expect("decode modulus");
    let mut minimal_n = vec![0x00];
    minimal_n.extend_from_slice(&valid_n);
    let rsa_pem = build_rsa_spki_pem(&minimal_n, &[1, 0, 1]);
    let jwks = format!(
        r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"k1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]}}"#
    );

    assert!(AsymmetricVerifier::from_pem(rsa_pem.as_bytes(), None).is_ok());
    assert!(AsymmetricVerifier::from_pem(rsa_pem.as_bytes(), Some("k1".into())).is_ok());
    assert!(AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), Some("k1".into())).is_ok());

    let bad_kids = [
        "",
        " ",
        "   \t\n  ",
        "\t",
        "\n",
        " k1",
        "k1 ",
        "\tk1",
        "k1\n",
        "\u{00A0}k1",
        "k1\u{00A0}",
        "k\n1",
        "k\r1",
        "k\x001",
        "k\t1",
        "k\u{0001}1",
        "k\u{007f}1",
        "k\u{0085}1",
        "k\u{00AD}1", "k\u{034F}1", "k\u{061C}1", "k\u{180E}1",
        "k\u{200B}1", "k\u{200C}1", "k\u{200D}1", "k\u{200E}1", "k\u{200F}1",
        "k\u{2028}1", "k\u{2029}1", "k\u{202A}1", "k\u{202B}1", "k\u{202C}1", "k\u{202D}1", "k\u{202E}1",
        "k\u{2060}1", "k\u{2066}1", "k\u{2067}1", "k\u{2068}1", "k\u{2069}1", "k\u{FEFF}1",
        "k\u{00A0}1", "k\u{115F}1", "k\u{2061}1", "k\u{206A}1", "k\u{3164}1", "k\u{FE00}1", "k\u{FFF9}1",
    ];
    for bad in bad_kids {
        // Must reject before PEM parsing (even on malformed/empty input).
        for input in [rsa_pem.as_bytes(), b"not valid pem".as_slice(), b"".as_slice()] {
            let err = AsymmetricVerifier::from_pem(input, Some(bad.into()))
                .expect_err("invalid expected_kid must be rejected in from_pem");
            assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "bad={bad:?}");
            assert!(
                err.message.contains("OIDC expected kid"),
                "expected kid validation must run before PEM parsing for bad={bad:?}, got: {}",
                err.message
            );
        }
        // Must reject before JWKS parsing (even on malformed/empty input).
        for input in [jwks.as_bytes(), b"not valid json".as_slice(), b"".as_slice()] {
            let err = AsymmetricVerifier::from_jwks_json(input, Some(bad.into()))
                .expect_err("invalid expected_kid must be rejected in from_jwks_json");
            assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "bad={bad:?}");
            assert!(
                err.message.contains("OIDC expected kid"),
                "expected kid validation must run before JWKS parsing for bad={bad:?}, got: {}",
                err.message
            );
        }
        // Must reject invalid JWK "kid" field values inside JWKS JSON.
        let escaped_bad: String = bad.chars().flat_map(|c| {
            let code = c as u32;
            if code < 0x20 || code == 0x7f || code > 0x7e {
                format!("\\u{code:04x}").chars().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        }).collect();
        let bad_jwk = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"{escaped_bad}","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]}}"#
        );
        if bad.chars().all(|c| (c as u32) >= 0x20) {
            let err = AsymmetricVerifier::from_jwks_json(bad_jwk.as_bytes(), None)
                .expect_err("invalid JWK kid must be rejected in from_jwks_json");
            assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "jwk bad={bad:?}");
            assert!(
                err.message.contains("OIDC JWK 'kid'"),
                "unexpected JWK kid error for bad={bad:?}: {}",
                err.message
            );
        }
        // Must reject invalid HS256 kid via try_with_kid, OidcAuth::new, and verify.
        let err = Hs256Verifier::new(SECRET).expect("hs256").try_with_kid(bad)
            .expect_err("invalid kid must be rejected in try_with_kid");
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "try_with_kid bad={bad:?}");
        assert!(err.message.contains("OIDC expected kid"), "bad={bad:?}: {}", err.message);

        let hs = Hs256Verifier::new(SECRET).expect("hs256").with_kid(bad);
        let auth_err = OidcAuth::new(OidcConfig::new(ISSUER, AUDIENCE), Arc::new(hs.clone()))
            .expect_err("invalid kid must be rejected in OidcAuth::new");
        assert_eq!(auth_err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "OidcAuth::new bad={bad:?}");
        assert!(auth_err.message.contains("OIDC expected kid"), "bad={bad:?}: {}", auth_err.message);

        let verify_err = hs.verify("HS256", Some(bad), b"a.b", b"sig")
            .expect_err("invalid kid must be rejected in Hs256Verifier::verify");
        assert_eq!(verify_err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "verify bad={bad:?}");
        assert!(verify_err.message.contains("OIDC expected kid"), "bad={bad:?}: {}", verify_err.message);
    }

    // Valid HS256 kid continues to work with both with_kid and try_with_kid.
    let valid_hs = Hs256Verifier::new(SECRET).expect("hs256").try_with_kid("k1").expect("valid kid");
    assert!(OidcAuth::new(OidcConfig::new(ISSUER, AUDIENCE), Arc::new(valid_hs)).is_ok());
    let valid_compat = Hs256Verifier::new(SECRET).expect("hs256").with_kid("k1");
    assert!(OidcAuth::new(OidcConfig::new(ISSUER, AUDIENCE), Arc::new(valid_compat)).is_ok());
}

#[test]
fn jwks_rejects_rsa_private_crt_parameters_even_null_or_non_signing() {
    for param in ["p", "q", "dp", "dq", "qi", "oth"] {
        let val = if param == "oth" { "[]" } else { r#""AQAB""# };
        // Present with value on signing JWK.
        let sig_val = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"k1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}","{param}":{val}}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(sig_val.as_bytes(), None).is_err(), "signing {param}={val}");

        // Present as null on signing JWK.
        let sig_null = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"k1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}","{param}":null}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(sig_null.as_bytes(), None).is_err(), "signing {param}=null");

        // Present (even null) on non-signing JWK alongside a valid signing JWK.
        let enc_null = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"enc","kid":"enc1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}","{param}":null}},{{"kty":"RSA","use":"sig","kid":"ok","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(enc_null.as_bytes(), None).is_err(), "non-signing {param}=null");
    }
}

#[test]
fn ec_p256_validates_coordinates_and_curve_equation_at_load_time() {
    // Standard NIST P-256 generator G must be accepted.
    let gx = URL_SAFE_NO_PAD.encode([
        0x6B, 0x17, 0xD1, 0xF2, 0xE1, 0x2C, 0x42, 0x47,
        0xF8, 0xBC, 0xE6, 0xE5, 0x63, 0xA4, 0x40, 0xF2,
        0x77, 0x03, 0x7D, 0x81, 0x2D, 0xEB, 0x33, 0xA0,
        0xF4, 0xA1, 0x39, 0x45, 0xD8, 0x98, 0xC2, 0x96,
    ]);
    let gy = URL_SAFE_NO_PAD.encode([
        0x4F, 0xE3, 0x42, 0xE2, 0xFE, 0x1A, 0x7F, 0x9B,
        0x8E, 0xE7, 0xEB, 0x4A, 0x7C, 0x0F, 0x9E, 0x16,
        0x2B, 0xCE, 0x33, 0x57, 0x6B, 0x31, 0x5E, 0xCE,
        0xCB, 0xB6, 0x40, 0x68, 0x37, 0xBF, 0x51, 0xF5,
    ]);
    let g_jwks = format!(r#"{{"keys":[{{"kty":"EC","crv":"P-256","use":"sig","kid":"g","x":"{gx}","y":"{gy}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(g_jwks.as_bytes(), None).is_ok());

    // Real generated P-256 point perturbed off-curve (y ^ 1) must be rejected.
    let (_kp, _pem, _cert, x_a, y_a) = gen_p256_pair();
    let mut bad_y = URL_SAFE_NO_PAD.decode(&y_a).expect("decode y");
    bad_y[31] ^= 0x01;
    let bad_y_b64 = URL_SAFE_NO_PAD.encode(&bad_y);
    let off_curve = format!(
        r#"{{"keys":[{{"kty":"EC","crv":"P-256","use":"sig","kid":"off","x":"{x_a}","y":"{bad_y_b64}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(off_curve.as_bytes(), None).is_err());

    // Origin (0, 0) is not on curve.
    let zero_32 = URL_SAFE_NO_PAD.encode([0u8; 32]);
    let origin = format!(
        r#"{{"keys":[{{"kty":"EC","crv":"P-256","use":"sig","kid":"zero","x":"{zero_32}","y":"{zero_32}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(origin.as_bytes(), None).is_err());

    // Out-of-range coordinate x == p or y == p must be rejected.
    let p_bytes: [u8; 32] = [
        0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    ];
    let p_b64 = URL_SAFE_NO_PAD.encode(p_bytes);
    for (x, y) in [(&p_b64, &y_a), (&x_a, &p_b64)] {
        let oor = format!(
            r#"{{"keys":[{{"kty":"EC","crv":"P-256","use":"sig","kid":"oor","x":"{x}","y":"{y}"}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(oor.as_bytes(), None).is_err());
    }
}

#[test]
fn rsa_exponent_validation_rejects_invalid_and_oversized_exponents() {
    let valid_n = URL_SAFE_NO_PAD.decode(TEST_RSA_A_N).expect("decode modulus");
    let mut minimal_n = vec![0x00];
    minimal_n.extend_from_slice(&valid_n);

    // Valid small odd exponents accepted: 3, 65537, and 64-bit odd exponent.
    for ok_e in [vec![3u8], vec![1, 0, 1], vec![0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]] {
        let e_b64 = URL_SAFE_NO_PAD.encode(&ok_e);
        let jwks = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"ok","n":"{TEST_RSA_A_N}","e":"{e_b64}"}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).is_ok(), "e={ok_e:?}");
        assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&minimal_n, &ok_e).as_bytes(), None).is_ok(), "pem e={ok_e:?}");
    }

    // Rejected: 0, 1, 2, 4, 65536 (even), and 65-bit odd (9 bytes).
    for bad_e in [
        vec![0u8],
        vec![1u8],
        vec![2u8],
        vec![4u8],
        vec![1, 0, 0],
        vec![1, 0, 0, 0, 0, 0, 0, 0, 1],
    ] {
        let e_b64 = URL_SAFE_NO_PAD.encode(&bad_e);
        let jwks = format!(
            r#"{{"keys":[{{"kty":"RSA","use":"sig","kid":"bad","n":"{TEST_RSA_A_N}","e":"{e_b64}"}}]}}"#
        );
        assert!(AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).is_err(), "jwks e={bad_e:?}");
        assert!(AsymmetricVerifier::from_pem(build_rsa_spki_pem(&minimal_n, &bad_e).as_bytes(), None).is_err(), "pem e={bad_e:?}");
    }
}

#[test]
fn validate_kid_str_enforces_max_length_and_invisible_chars() {
    assert!(validate_kid_str(&"k".repeat(256), "kid").is_ok());
    let err = validate_kid_str(&"k".repeat(257), "OIDC expected kid").expect_err("257B kid");
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    assert!(err.message.contains("256"), "unexpected error: {}", err.message);
    let mb = "é".repeat(129); // 129 chars, 258 UTF-8 bytes
    assert_eq!(validate_kid_str(&mb, "kid").expect_err("mb >256B").sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    for ch in [
        '\u{00A0}', '\u{034F}', '\u{115F}', '\u{180E}', '\u{2060}',
        '\u{2061}', '\u{206A}', '\u{3164}', '\u{FE00}', '\u{FFF9}',
    ] {
        assert!(is_forbidden_kid_char(ch), "expected forbidden kid char {ch:?}");
        assert_eq!(validate_kid_str(&format!("k{ch}1"), "kid").expect_err("invis").sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    }
}

#[test]
fn validate_kid_str_rejects_expanded_unicode_spaces_and_variation_selectors() {
    let mut forbidden = vec![
        '\u{1680}', // Ogham space mark
        '\u{202F}', // narrow no-break space
        '\u{205F}', // medium mathematical space
        '\u{2800}', // braille pattern blank
        '\u{3000}', // ideographic space
        '\u{E0100}', // variation selector supplement start
        '\u{E0177}', // variation selector supplement interior
        '\u{E01EF}', // variation selector supplement end
    ];
    forbidden.extend('\u{2000}'..='\u{200A}');
    for ch in forbidden {
        assert!(is_forbidden_kid_char(ch), "expected forbidden kid char U+{:04X}", ch as u32);
        for candidate in [format!("k{ch}1"), format!("{ch}k"), format!("k{ch}")] {
            let err = validate_kid_str(&candidate, "kid")
                .expect_err("expanded forbidden kid char must be rejected");
            assert_eq!(
                err.sqlstate,
                SqlState::INVALID_PARAMETER_VALUE,
                "char U+{:04X} in {candidate:?}",
                ch as u32
            );
        }
    }

    for valid in ["k1", "rsa-2026.01", "idp_key/1:v2", "é-kid", "日本語", "k\u{2010}1"] {
        assert!(valid.chars().all(|c| !is_forbidden_kid_char(c)), "unexpected forbidden char in {valid:?}");
        assert!(validate_kid_str(valid, "kid").is_ok(), "expected valid kid {valid:?}");
    }
}

#[test]
fn validate_kid_str_rejects_bp2_4_invisible_and_tag_chars() {
    for ch in [
        '\u{2065}',
        '\u{17B4}',
        '\u{17B5}',
        '\u{180B}',
        '\u{180D}',
        '\u{180F}',
        '\u{FFA0}',
        '\u{E0000}',
        '\u{E0020}',
        '\u{E007F}',
    ] {
        assert!(is_forbidden_kid_char(ch), "expected forbidden kid char U+{:04X}", ch as u32);
        for candidate in [format!("{ch}k"), format!("k{ch}1"), format!("k{ch}")] {
            let err = validate_kid_str(&candidate, "kid")
                .expect_err("B-P2-4 forbidden kid char must be rejected");
            assert_eq!(
                err.sqlstate,
                SqlState::INVALID_PARAMETER_VALUE,
                "char U+{:04X} in {candidate:?}",
                ch as u32
            );
            assert_eq!(err.sqlstate.code(), "22023");
        }
    }

    for valid in ["k1", "rsa-2026.01", "idp_key/1:v2", "é-kid", "日本語"] {
        assert!(valid.chars().all(|c| !is_forbidden_kid_char(c)), "unexpected forbidden char in {valid:?}");
        assert!(validate_kid_str(valid, "kid").is_ok(), "expected valid kid {valid:?}");
    }
}
