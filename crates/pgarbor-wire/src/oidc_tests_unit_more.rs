// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Additional OIDC JWK/SPKI/kid validation unit tests.
use super::*;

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
