// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Asymmetric RS256/ES256 verifier, SPKI/X.509/JWKS loading, and DER/ES256 helpers.
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use pgarbor_common::Result;

use super::{JsonValue, SignatureVerifier, auth_error, config_error, parse_json_object};

/// Asymmetric RS256/ES256 JWT signature verifier loaded from PEM (SPKI/cert) or JWKS JSON.
#[derive(Clone, Debug)]
pub struct AsymmetricVerifier {
    keys: Vec<JwkEntry>,
    kid_index: HashMap<String, usize>,
    expected_kid: Option<String>,
}

#[derive(Clone, Debug)]
struct JwkEntry {
    kid: Option<String>,
    key: AsymmetricKey,
}

#[derive(Clone, Debug)]
enum AsymmetricKey {
    /// DER-encoded PKCS#1 `RSAPublicKey` (`SEQUENCE { INTEGER n, INTEGER e }`), 2048..=8192 bits.
    Rsa256(Vec<u8>),
    /// 65-byte SEC1 uncompressed P-256 point (`0x04 || X || Y`).
    EcP256([u8; 65]),
}

impl AsymmetricKey {
    fn matches_alg(&self, alg: &str) -> bool {
        matches!((self, alg), (Self::Rsa256(_), "RS256") | (Self::EcP256(_), "ES256"))
    }
}

const MAX_PEM_BYTES: usize = 64 * 1024;
const MAX_JWKS_BYTES: usize = 1024 * 1024;
const OID_RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";
const OID_EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const OID_PRIME256V1: &str = "1.2.840.10045.3.1.7";
const RSA_MIN_MODULUS_BYTES: usize = 256;
const RSA_MAX_MODULUS_BYTES: usize = 1024;
const RSA_MAX_EXPONENT_BYTES: usize = 8;
const PRIVATE_JWK_FIELDS: &[&str] = &["d", "p", "q", "dp", "dq", "qi", "oth"];
// NIST P-256 prime p = 2^256 - 2^224 + 2^192 + 2^96 - 1 (little-endian u64 limbs).
const P256_P: [u64; 4] = [
    0xFFFF_FFFF_FFFF_FFFF,
    0x0000_0000_FFFF_FFFF,
    0x0000_0000_0000_0000,
    0xFFFF_FFFF_0000_0001,
];
// NIST P-256 curve constant b (little-endian u64 limbs).
const P256_B: [u64; 4] = [
    0x3BCE_3C3E_27D2_604B,
    0x651D_06B0_CC53_B0F6,
    0xB3EB_BD55_7698_86BC,
    0x5AC6_35D8_AA3A_93E7,
];

impl AsymmetricVerifier {
    /// Load an RSA (>= 2048-bit) or P-256 ECDSA public key from a PEM SPKI or X.509 certificate.
    pub fn from_pem(pem_bytes: &[u8], expected_kid: Option<String>) -> Result<Self> {
        use rustls::pki_types::pem::{SectionKind, from_buf};
        use x509_parser::prelude::FromDer;
        use x509_parser::x509::SubjectPublicKeyInfo;

        validate_expected_kid(expected_kid.as_deref())?;
        if pem_bytes.is_empty() || pem_bytes.len() > MAX_PEM_BYTES {
            return Err(config_error("OIDC PEM input is empty or exceeds size limit"));
        }
        let mut cursor = std::io::Cursor::new(pem_bytes);
        let mut parsed_key: Option<AsymmetricKey> = None;
        loop {
            let section = from_buf(&mut cursor)
                .map_err(|_| config_error("invalid PEM encoding in OIDC public key"))?;
            let Some((kind, der)) = section else { break };
            if parsed_key.is_some() {
                return Err(config_error("OIDC PEM input must contain exactly one public key or certificate"));
            }
            let key = match kind {
                SectionKind::PublicKey => {
                    let (rem, spki) = SubjectPublicKeyInfo::from_der(&der)
                        .map_err(|_| config_error("invalid SPKI DER in OIDC PEM"))?;
                    if !rem.is_empty() {
                        return Err(config_error("trailing bytes in OIDC SPKI DER"));
                    }
                    parse_spki(&spki)?
                }
                SectionKind::Certificate => {
                    let (rem, cert) = x509_parser::parse_x509_certificate(&der)
                        .map_err(|_| config_error("invalid X.509 certificate DER in OIDC PEM"))?;
                    if !rem.is_empty() {
                        return Err(config_error("trailing bytes in OIDC X.509 certificate DER"));
                    }
                    parse_spki(cert.public_key())?
                }
                _ => return Err(config_error("unsupported PEM section kind for OIDC public key")),
            };
            parsed_key = Some(key);
        }
        let key = parsed_key.ok_or_else(|| config_error("OIDC PEM input contained no public key or certificate"))?;
        let mut kid_index = HashMap::new();
        if let Some(ref k) = expected_kid {
            kid_index.insert(k.clone(), 0);
        }
        Ok(Self {
            keys: vec![JwkEntry { kid: expected_kid.clone(), key }],
            kid_index,
            expected_kid,
        })
    }

    /// Load RSA (>= 2048-bit) and P-256 ECDSA signing keys from an RFC 7517 JWKS JSON document.
    pub fn from_jwks_json(jwks_json: &[u8], expected_kid: Option<String>) -> Result<Self> {
        validate_expected_kid(expected_kid.as_deref())?;
        if jwks_json.is_empty() || jwks_json.len() > MAX_JWKS_BYTES {
            return Err(config_error("OIDC JWKS document is empty or exceeds size limit"));
        }
        let text = std::str::from_utf8(jwks_json)
            .map_err(|_| config_error("OIDC JWKS document is not valid UTF-8"))?;
        let mut root = parse_json_object(text)
            .map_err(|_| config_error("OIDC JWKS document is not valid JSON"))?;
        let items = match root.remove("keys") {
            Some(JsonValue::Array(items)) => items,
            _ => return Err(config_error("OIDC JWKS missing 'keys' array")),
        };

        let mut keys = Vec::new();
        let mut kid_index = HashMap::new();
        let mut seen_keyless = false;
        for item in items {
            let JsonValue::Object(mut obj) = item else {
                return Err(config_error("OIDC JWKS 'keys' entries must be JSON objects"));
            };
            for &field in PRIVATE_JWK_FIELDS {
                if obj.contains_key(field) {
                    return Err(config_error("OIDC JWK must not contain private key parameter"));
                }
            }
            if !is_signing_jwk(&mut obj)? {
                continue;
            }
            let kid = match obj.remove("kid") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::Str(s)) if !s.is_empty() => Some(s),
                Some(_) => return Err(config_error("OIDC JWK 'kid' must be a non-empty string")),
            };
            match &kid {
                Some(k) => {
                    if kid_index.contains_key(k.as_str()) {
                        return Err(config_error("OIDC JWKS contains duplicate signing key 'kid'"));
                    }
                    kid_index.insert(k.clone(), keys.len());
                }
                None => {
                    if seen_keyless {
                        return Err(config_error("OIDC JWKS contains duplicate signing key without 'kid'"));
                    }
                    seen_keyless = true;
                }
            }
            let key = parse_jwk_key(&mut obj)?;
            keys.push(JwkEntry { kid, key });
        }

        if let Some(ref req_kid) = expected_kid {
            let Some(&idx) = kid_index.get(req_kid.as_str()) else {
                return Err(config_error("OIDC JWKS does not contain a signing key matching expected kid"));
            };
            let entry = keys.swap_remove(idx);
            let mut single_index = HashMap::with_capacity(1);
            single_index.insert(req_kid.clone(), 0);
            return Ok(Self { keys: vec![entry], kid_index: single_index, expected_kid });
        }
        if keys.is_empty() {
            return Err(config_error("OIDC JWKS contains no usable RS256/ES256 signing keys"));
        }
        Ok(Self { keys, kid_index, expected_kid: None })
    }

    fn select_key(&self, kid: Option<&str>) -> Result<&AsymmetricKey> {
        if let Some(expected_kid) = self.expected_kid.as_deref() {
            if kid != Some(expected_kid) {
                return Err(auth_error("JWT key identifier (kid) mismatch"));
            }
            return self
                .kid_index
                .get(expected_kid)
                .and_then(|&idx| self.keys.get(idx))
                .map(|entry| &entry.key)
                .ok_or_else(|| auth_error("JWT key identifier (kid) not found"));
        }
        if self.keys.len() > 1 {
            let req_kid = kid.ok_or_else(|| auth_error("JWT missing required 'kid' header for multi-key JWKS"))?;
            return self
                .kid_index
                .get(req_kid)
                .and_then(|&idx| self.keys.get(idx))
                .map(|entry| &entry.key)
                .ok_or_else(|| auth_error("JWT key identifier (kid) not found in JWKS"));
        }
        let Some(entry) = self.keys.first() else {
            return Err(auth_error("no OIDC verification key configured"));
        };
        if let (Some(token_kid), Some(key_kid)) = (kid, entry.kid.as_deref())
            && token_kid != key_kid
        {
            return Err(auth_error("JWT key identifier (kid) mismatch"));
        }
        Ok(&entry.key)
    }
}

impl SignatureVerifier for AsymmetricVerifier {
    fn supports_alg(&self, alg: &str) -> bool {
        self.keys.iter().any(|entry| entry.key.matches_alg(alg))
    }

    fn verify(&self, alg: &str, kid: Option<&str>, signing_input: &[u8], signature: &[u8]) -> Result<()> {
        if !matches!(alg, "RS256" | "ES256") {
            return Err(auth_error("unsupported JWT algorithm"));
        }
        let key = self.select_key(kid)?;
        if !key.matches_alg(alg) {
            return Err(auth_error("JWT algorithm does not match key type"));
        }
        match (key, alg) {
            (AsymmetricKey::Rsa256(pub_der), "RS256") => {
                let verifier = lookup_sig_alg(
                    rustls::SignatureScheme::RSA_PKCS1_SHA256,
                    rustls::pki_types::alg_id::RSA_ENCRYPTION,
                    rustls::pki_types::alg_id::RSA_PKCS1_SHA256,
                )?;
                verifier
                    .verify_signature(pub_der, signing_input, signature)
                    .map_err(|_| auth_error("JWT RS256 signature verification failed"))
            }
            (AsymmetricKey::EcP256(point), "ES256") => {
                let der_sig = p1363_to_der_es256(signature)?;
                let verifier = lookup_sig_alg(
                    rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
                    rustls::pki_types::alg_id::ECDSA_P256,
                    rustls::pki_types::alg_id::ECDSA_SHA256,
                )?;
                verifier
                    .verify_signature(point, signing_input, &der_sig)
                    .map_err(|_| auth_error("JWT ES256 signature verification failed"))
            }
            _ => Err(auth_error("JWT algorithm does not match key type")),
        }
    }
}

fn lookup_sig_alg(
    scheme: rustls::SignatureScheme,
    pub_alg: rustls::pki_types::AlgorithmIdentifier,
    sig_alg: rustls::pki_types::AlgorithmIdentifier,
) -> Result<&'static dyn rustls::pki_types::SignatureVerificationAlgorithm> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    provider
        .signature_verification_algorithms
        .mapping
        .iter()
        .find(|(s, _)| *s == scheme)
        .and_then(|(_, algs)| {
            algs.iter()
                .copied()
                .find(|a| a.public_key_alg_id() == pub_alg && a.signature_alg_id() == sig_alg)
        })
        .ok_or_else(|| auth_error("required signature verification algorithm is unavailable"))
}

fn parse_spki(spki: &x509_parser::x509::SubjectPublicKeyInfo<'_>) -> Result<AsymmetricKey> {
    use x509_parser::prelude::FromDer;
    use x509_parser::public_key::RSAPublicKey;

    if spki.subject_public_key.unused_bits != 0 {
        return Err(config_error("OIDC SPKI public key bitstring has non-zero unused bits"));
    }
    let alg_oid = spki.algorithm.algorithm.to_id_string();
    let key_bytes = spki.subject_public_key.data.as_ref();
    match alg_oid.as_str() {
        OID_RSA_ENCRYPTION => {
            let (rem, rsa) = RSAPublicKey::from_der(key_bytes)
                .map_err(|_| config_error("invalid RSA public key DER in OIDC SPKI"))?;
            if !rem.is_empty() {
                return Err(config_error("trailing bytes in RSA public key DER"));
            }
            validate_der_non_negative_uint(rsa.modulus)?;
            validate_der_non_negative_uint(rsa.exponent)?;
            validate_rsa_params(rsa.modulus, rsa.exponent)?;
            Ok(AsymmetricKey::Rsa256(key_bytes.to_vec()))
        }
        OID_EC_PUBLIC_KEY => {
            let curve_oid = spki
                .algorithm
                .parameters
                .as_ref()
                .and_then(|p| p.clone().oid().ok())
                .ok_or_else(|| config_error("OIDC EC public key missing curve OID parameter"))?;
            if curve_oid.to_id_string() != OID_PRIME256V1 {
                return Err(config_error("unsupported EC curve in OIDC public key (only P-256 is supported)"));
            }
            let point: [u8; 65] = key_bytes
                .try_into()
                .map_err(|_| config_error("OIDC P-256 public key must be a 65-byte uncompressed SEC1 point"))?;
            if point[0] != 0x04 {
                return Err(config_error("OIDC P-256 public key must use uncompressed SEC1 format (0x04)"));
            }
            validate_p256_point(&point)?;
            Ok(AsymmetricKey::EcP256(point))
        }
        _ => Err(config_error("unsupported OIDC public key algorithm (only RSA and EC P-256 are supported)")),
    }
}

fn validate_expected_kid(expected_kid: Option<&str>) -> Result<()> {
    if let Some(kid) = expected_kid {
        if kid.trim().is_empty() {
            return Err(config_error("OIDC expected kid must not be empty or whitespace-only"));
        }
        if kid.chars().any(char::is_control) {
            return Err(config_error("OIDC expected kid must not contain control characters"));
        }
    }
    Ok(())
}

fn validate_der_non_negative_uint(bytes: &[u8]) -> Result<()> {
    let Some(&first) = bytes.first() else {
        return Err(config_error("OIDC RSA DER integer must not be empty"));
    };
    if (first & 0x80) != 0 {
        return Err(config_error("OIDC RSA DER integer must not be negative"));
    }
    if first == 0x00 && bytes.get(1).is_some_and(|&second| (second & 0x80) == 0) {
        return Err(config_error("OIDC RSA DER integer must use minimal encoding"));
    }
    Ok(())
}

fn validate_rsa_params(modulus: &[u8], exponent: &[u8]) -> Result<()> {
    let n = strip_leading_zeros(modulus);
    if n.len() < RSA_MIN_MODULUS_BYTES || n.len() > RSA_MAX_MODULUS_BYTES {
        return Err(config_error("OIDC RSA modulus must be between 2048 and 8192 bits"));
    }
    if n[n.len() - 1] & 1 == 0 {
        return Err(config_error("OIDC RSA modulus must be odd"));
    }
    let e = strip_leading_zeros(exponent);
    if e.is_empty() || (e.len() == 1 && e[0] < 3) || (e[e.len() - 1] & 1 == 0) {
        return Err(config_error("OIDC RSA public exponent must be an odd integer >= 3"));
    }
    if e.len() > RSA_MAX_EXPONENT_BYTES {
        return Err(config_error("OIDC RSA public exponent exceeds 64 bits"));
    }
    Ok(())
}

fn u256_from_be_bytes(bytes: &[u8]) -> Option<[u64; 4]> {
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u64; 4];
    for (i, slot) in out.iter_mut().enumerate() {
        let start = (3 - i) * 8;
        let mut limb = [0u8; 8];
        limb.copy_from_slice(&bytes[start..start + 8]);
        *slot = u64::from_be_bytes(limb);
    }
    Some(out)
}

fn u256_cmp(a: &[u64; 4], b: &[u64; 4]) -> Ordering {
    for i in (0..4).rev() {
        match a[i].cmp(&b[i]) {
            Ordering::Equal => continue,
            ord => return ord,
        }
    }
    Ordering::Equal
}

fn u256_add_raw(a: [u64; 4], b: [u64; 4]) -> ([u64; 4], bool) {
    let mut out = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let sum = u128::from(a[i]) + u128::from(b[i]) + carry;
        out[i] = sum as u64;
        carry = sum >> 64;
    }
    (out, carry != 0)
}

fn u256_sub_raw(a: [u64; 4], b: [u64; 4]) -> ([u64; 4], bool) {
    let mut out = [0u64; 4];
    let mut borrow = 0i128;
    for i in 0..4 {
        let diff = i128::from(a[i]) - i128::from(b[i]) - borrow;
        if diff < 0 {
            out[i] = (diff + (1i128 << 64)) as u64;
            borrow = 1;
        } else {
            out[i] = diff as u64;
            borrow = 0;
        }
    }
    (out, borrow != 0)
}

fn p256_add_mod(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    let (sum, carry) = u256_add_raw(a, b);
    if carry || u256_cmp(&sum, &P256_P) != Ordering::Less {
        u256_sub_raw(sum, P256_P).0
    } else {
        sum
    }
}

fn p256_sub_mod(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    let (diff, borrow) = u256_sub_raw(a, b);
    if borrow {
        u256_add_raw(diff, P256_P).0
    } else {
        diff
    }
}

fn p256_mul_mod(a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    let mut acc = [0u64; 4];
    let mut addend = a;
    for limb in b {
        for bit in 0..64 {
            if (limb >> bit) & 1 == 1 {
                acc = p256_add_mod(acc, addend);
            }
            addend = p256_add_mod(addend, addend);
        }
    }
    acc
}

fn validate_p256_point(point: &[u8; 65]) -> Result<()> {
    if point[0] != 0x04 {
        return Err(config_error("OIDC P-256 public key must use uncompressed SEC1 format (0x04)"));
    }
    let Some(x) = u256_from_be_bytes(&point[1..33]) else {
        return Err(config_error("OIDC P-256 coordinate 'x' must be 32 bytes"));
    };
    let Some(y) = u256_from_be_bytes(&point[33..65]) else {
        return Err(config_error("OIDC P-256 coordinate 'y' must be 32 bytes"));
    };
    if u256_cmp(&x, &P256_P) != Ordering::Less || u256_cmp(&y, &P256_P) != Ordering::Less {
        return Err(config_error("OIDC P-256 public key coordinates out of field range"));
    }
    // Check y^2 ≡ x^3 - 3x + b (mod p).
    let lhs = p256_mul_mod(y, y);
    let x2 = p256_mul_mod(x, x);
    let x3 = p256_mul_mod(x2, x);
    let three_x = p256_add_mod(p256_add_mod(x, x), x);
    let rhs = p256_add_mod(p256_sub_mod(x3, three_x), P256_B);
    if lhs != rhs {
        return Err(config_error("OIDC P-256 public key point is not on curve"));
    }
    Ok(())
}

fn is_signing_jwk(obj: &mut BTreeMap<String, JsonValue>) -> Result<bool> {
    if let Some(use_val) = obj.remove("use") {
        let JsonValue::Str(u) = use_val else {
            return Err(config_error("OIDC JWK 'use' must be a string"));
        };
        if u != "sig" {
            return Ok(false);
        }
    }
    if let Some(ops_val) = obj.remove("key_ops") {
        let JsonValue::Array(ops) = ops_val else {
            return Err(config_error("OIDC JWK 'key_ops' must be an array of strings"));
        };
        let mut has_verify = false;
        for op in ops {
            let JsonValue::Str(s) = op else {
                return Err(config_error("OIDC JWK 'key_ops' entries must be strings"));
            };
            if s == "verify" {
                has_verify = true;
            }
        }
        if !has_verify {
            return Ok(false);
        }
    }
    Ok(true)
}

fn parse_jwk_key(obj: &mut BTreeMap<String, JsonValue>) -> Result<AsymmetricKey> {
    let kty = match obj.remove("kty") {
        Some(JsonValue::Str(s)) => s,
        _ => return Err(config_error("OIDC JWK missing string 'kty'")),
    };
    let alg = match obj.remove("alg") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::Str(s)) => Some(s),
        Some(_) => return Err(config_error("OIDC JWK 'alg' must be a string")),
    };
    match kty.as_str() {
        "RSA" => {
            if let Some(ref a) = alg
                && a != "RS256"
            {
                return Err(config_error("OIDC RSA JWK 'alg' must be 'RS256'"));
            }
            let n = decode_jwk_uint(obj, "n")?;
            let e = decode_jwk_uint(obj, "e")?;
            validate_rsa_params(&n, &e)?;
            Ok(AsymmetricKey::Rsa256(encode_rsa_public_key_der(&n, &e)))
        }
        "EC" => {
            if let Some(ref a) = alg
                && a != "ES256"
            {
                return Err(config_error("OIDC EC JWK 'alg' must be 'ES256'"));
            }
            match obj.remove("crv") {
                Some(JsonValue::Str(ref crv)) if crv == "P-256" => {}
                _ => return Err(config_error("OIDC EC JWK 'crv' must be 'P-256'")),
            }
            let x = decode_jwk_b64url(obj, "x")?;
            let y = decode_jwk_b64url(obj, "y")?;
            if x.len() != 32 || y.len() != 32 {
                return Err(config_error("OIDC P-256 JWK 'x' and 'y' coordinates must be exactly 32 bytes"));
            }
            let mut point = [0u8; 65];
            point[0] = 0x04;
            point[1..33].copy_from_slice(&x);
            point[33..65].copy_from_slice(&y);
            validate_p256_point(&point)?;
            Ok(AsymmetricKey::EcP256(point))
        }
        _ => Err(config_error("unsupported OIDC JWK 'kty' (only 'RSA' and 'EC' are supported)")),
    }
}

fn decode_jwk_b64url(obj: &mut BTreeMap<String, JsonValue>, field: &str) -> Result<Vec<u8>> {
    let raw = match obj.remove(field) {
        Some(JsonValue::Str(s)) if !s.is_empty() => s,
        _ => return Err(config_error("OIDC JWK missing required base64url coordinate")),
    };
    URL_SAFE_NO_PAD
        .decode(raw.as_bytes())
        .map_err(|_| config_error("OIDC JWK field contains invalid base64url"))
}

fn decode_jwk_uint(obj: &mut BTreeMap<String, JsonValue>, field: &str) -> Result<Vec<u8>> {
    let bytes = decode_jwk_b64url(obj, field)?;
    if bytes.first() == Some(&0x00) {
        return Err(config_error("OIDC RSA JWK integer must use minimal big-endian encoding"));
    }
    Ok(bytes)
}

pub(super) fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first_nonzero = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    &bytes[first_nonzero..]
}

fn encode_der_len(len: usize, out: &mut Vec<u8>) {
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else {
        let be = len.to_be_bytes();
        let start = be.iter().position(|&b| b != 0).unwrap_or(be.len() - 1);
        let slice = &be[start..];
        out.push(0x80 | slice.len() as u8);
        out.extend_from_slice(slice);
    }
}

fn encode_der_uint(bytes: &[u8], out: &mut Vec<u8>) {
    let stripped = strip_leading_zeros(bytes);
    if stripped.is_empty() {
        out.extend_from_slice(&[0x02, 0x01, 0x00]);
        return;
    }
    let need_pad = (stripped[0] & 0x80) != 0;
    out.push(0x02);
    encode_der_len(stripped.len() + usize::from(need_pad), out);
    if need_pad {
        out.push(0x00);
    }
    out.extend_from_slice(stripped);
}

fn encode_rsa_public_key_der(n: &[u8], e: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(n.len() + e.len() + 16);
    encode_der_uint(n, &mut body);
    encode_der_uint(e, &mut body);
    let mut out = Vec::with_capacity(body.len() + 8);
    out.push(0x30);
    encode_der_len(body.len(), &mut out);
    out.extend_from_slice(&body);
    out
}

pub(super) fn p1363_to_der_es256(sig: &[u8]) -> Result<Vec<u8>> {
    if sig.len() != 64 {
        return Err(auth_error("JWT ES256 signature must be exactly 64 bytes"));
    }
    let (r, s) = sig.split_at(32);
    if r.iter().all(|&b| b == 0) || s.iter().all(|&b| b == 0) {
        return Err(auth_error("JWT ES256 signature components must be non-zero"));
    }
    let mut body = Vec::with_capacity(70);
    encode_der_uint(r, &mut body);
    encode_der_uint(s, &mut body);
    let mut out = Vec::with_capacity(body.len() + 4);
    out.push(0x30);
    encode_der_len(body.len(), &mut out);
    out.extend_from_slice(&body);
    Ok(out)
}
