use super::*;

#[test]
fn pgjwt_roundtrip_and_tamper_reject() {
    for alg in ["HS256", "HS384", "HS512"] {
        let tok = pgjwt_sign(r#"{"sub":"u1","role":"authenticated"}"#, "super-secret-key", alg)
            .expect("sign");
        let (hdr, pay, valid) = pgjwt_verify(&tok, "super-secret-key", alg).expect("verify");
        assert!(valid);
        assert!(hdr.contains(alg));
        assert!(pay.contains("authenticated"));

        let (_, _, bad_key) = pgjwt_verify(&tok, "wrong-key", alg).expect("verify bad key");
        assert!(!bad_key);

        let parts: Vec<&str> = tok.split('.').collect();
        let forged_payload = base64url_encode(br#"{"sub":"u1","role":"service_role"}"#);
        let tampered = format!("{}.{}.{}", parts[0], forged_payload, parts[2]);
        let (_, _, bad_sig) = pgjwt_verify(&tampered, "super-secret-key", alg).expect("verify tamper");
        assert!(!bad_sig);
    }
}

#[test]
fn vault_encrypt_decrypt_and_auth_reject() {
    let master = [42u8; 32];
    let key_id = [7u8; 16];
    let pt = b"sk_live_very_secret_token";
    let blob1 = vault_encrypt(pt, &key_id, &master).expect("enc1");
    let blob2 = vault_encrypt(pt, &key_id, &master).expect("enc2");
    assert_ne!(blob1, blob2, "fresh random nonce per encryption");
    assert!(!blob1.windows(pt.len()).any(|w| w == pt), "must not contain plaintext");
    assert_eq!(vault_decrypt(&blob1, &key_id, &master).expect("dec1"), pt);
    assert_eq!(vault_decrypt(&blob2, &key_id, &master).expect("dec2"), pt);

    let mut tampered = blob1.clone();
    tampered[20] ^= 0x01;
    assert!(vault_decrypt(&tampered, &key_id, &master).is_err());
    assert!(vault_decrypt(&blob1, &[8u8; 16], &master).is_err());
}

#[test]
fn pgjwt_requires_alg_claim() {
    let secret = "super-secret-key";
    let payload_b64 = base64url_encode(br#"{"sub":"u1"}"#);
    for hdr in [r#"{}"#, r#"{"alg":null}"#, r#"{"alg":123}"#, r#"{"alg":"HS512"}"#, r#"{"alg":"none"}"#] {
        let hdr_b64 = base64url_encode(hdr.as_bytes());
        let signables = format!("{hdr_b64}.{payload_b64}");
        let sig = pgjwt_algorithm_sign(&signables, secret, "HS256").expect("sign");
        let tok = format!("{signables}.{sig}");
        let (_, _, valid) = pgjwt_verify(&tok, secret, "HS256").expect("verify");
        assert!(!valid, "header {hdr} must be rejected");
    }
}

#[test]
fn base64url_decode_strict() {
    assert_eq!(base64url_decode("AQ").expect("valid 2-char"), vec![1]);
    assert_eq!(base64url_decode("AQ==").expect("valid padded"), vec![1]);
    assert_eq!(base64url_decode("AQI").expect("valid 3-char"), vec![1, 2]);
    assert_eq!(base64url_decode("AQI=").expect("valid 3-char padded"), vec![1, 2]);
    // Non-zero trailing padding bits must be rejected.
    assert!(base64url_decode("AR").is_err());
    assert!(base64url_decode("AQJ").is_err());
    // Standard base64 '+' and '/' must be rejected (no mixing).
    assert!(base64url_decode("ab+c").is_err());
    assert!(base64url_decode("ab/c").is_err());
    // Malformed padding must be rejected.
    assert!(base64url_decode("AQ=").is_err());
    assert!(base64url_decode("AQ===").is_err());
}

#[test]
fn aes256_ctr_carries_across_full_128_bit_nonce() {
    let key = [0x11u8; 32];
    // Low 64 bits all 1s: block 1 must carry into byte 7 (not wrap within bytes 8..16).
    let nonce_hi0 = [0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
    let nonce_hi1 = [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut buf0 = [0u8; 32];
    aes256_ctr_apply(&key, &nonce_hi0, &mut buf0);
    let mut buf1 = [0u8; 16];
    aes256_ctr_apply(&key, &nonce_hi1, &mut buf1);
    assert_eq!(&buf0[16..32], &buf1[..], "second block keystream must match incremented 128-bit nonce");
    // And must differ from wrapping only the low 64 bits to 0.
    let nonce_wrap = [0u8; 16];
    let mut buf_wrap = [0u8; 16];
    aes256_ctr_apply(&key, &nonce_wrap, &mut buf_wrap);
    assert_ne!(&buf0[16..32], &buf_wrap[..]);
}

#[test]
fn cron_schedule_validation_and_matching() {
    let s = parse_cron_schedule("*/5 * * * *").expect("every 5 min");
    assert!(s.matches_unix(0));
    assert!(s.matches_unix(300));
    assert!(!s.matches_unix(60));
    assert!(parse_cron_schedule("0 9 * * MON-FRI").is_ok());
    assert!(parse_cron_schedule("@daily").is_ok());
    assert!(parse_cron_schedule("15 seconds").is_ok());
    assert!(parse_cron_schedule("60 * * * *").is_err());
    assert!(parse_cron_schedule("0 0 * *").is_err());
    assert!(parse_cron_schedule("0 */0 * * *").is_err());
    assert!(parse_cron_schedule("90 seconds").is_err());
}

#[test]
fn pg_net_url_validation_and_query_encoding() {
    assert_eq!(
        pg_net_build_url("https://example.com/api", "{}").expect("no params"),
        "https://example.com/api"
    );
    assert_eq!(
        pg_net_build_url("http://example.com/search", r#"{"q":"hello world","page":2,"ok":true,"skip":null}"#)
            .expect("with params"),
        "http://example.com/search?q=hello%20world&page=2&ok=true"
    );
    assert_eq!(
        pg_net_build_url("https://example.com/items?a=1#top", r#"{"b":"x&y"}"#)
            .expect("existing query and fragment"),
        "https://example.com/items?a=1&b=x%26y#top"
    );
    assert_eq!(
        pg_net_build_url("HTTPS://Example.COM/hook", "{}").expect("case-insensitive scheme"),
        "HTTPS://Example.COM/hook"
    );
    assert!(pg_net_build_url("", "{}").is_err());
    assert!(pg_net_build_url("ftp://example.com/file", "{}").is_err());
    assert!(pg_net_build_url("file:///etc/passwd", "{}").is_err());
    assert!(pg_net_build_url("https://", "{}").is_err());
    assert!(pg_net_build_url("https:///path", "{}").is_err());
    assert!(pg_net_build_url("https://example.com/a b", "{}").is_err());
    assert!(pg_net_build_url("https://example.com", "[1,2,3]").is_err());
    assert_eq!(pg_net_validate_timeout(5000).expect("valid timeout"), 5000);
    assert!(pg_net_validate_timeout(0).is_err());
    assert!(pg_net_validate_timeout(-10).is_err());
}
