// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
use super::*;

// Throwaway test-only RSA fixtures (never used outside unit/wire tests).
pub(super) const TEST_RSA_A_PRIV_PKCS8_B64: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDlScJVaRYkCnlNSx8lMpQ+e2lY5Shpet1K0WkrAnYVxzzSwhqnqvvkQCsot62PVLP1jqdT07zbk8tkMifb3TPjdznlNsiDN1CwHW2kbS5/WH8xVTePfuBBHkFyIu4nmUvlnz3yrql333DIKEHb1xcZjdwXGOW70AgterlUkClfaHCC4ClTs4zfw9SJlxvJ9tRCfw3FLvDepNuH4prOrSmBcpX0BIVq1T+osWoZ7VggmACmeExq/AMG5IvOp/Dijh3kvAEUecw55DIy+wSWKgZHKsgYbjcVYIvotQ2fi0elvK96tUXkANYiyEBN46rsxs77UMhOfP8b+C0CRSwXrt8lAgMBAAECggEABQSIAZexVows7jMYDsrvkZQT0LbOTpigu4cGEF0XOamViPgBROzdL4Tz+aOJyc3M7mSQmg+gXdHH+eMn5vJztNhvTOo8Mxrq/VLd8ZY64t1ZIAd0YtCGlp/TemyNqt76jGwStMfiIrxu2s9LhnflJB441DL4SOCBluhm1XuEj3dObvaMi4EGAYHCqBSaHUcO3Zjb+zxyJX79V1BzFcQE7JAbZo3ePf/EBH9hbv7ENP2nqH/e+hfPoZT/1ZKEnpJGfYIoSVNkcPOSp/lfXo/mINPtZqPL5eyH6gR66suvVh3EXTHT5fgMNzn4smsA3RpxvqTpax2uHdaBZNCAEfPXIQKBgQD3iziwiTx5czh65Hvi7h2woE9sTUEr/gq0FtlKT4klcZki1m3WNu8nX9aHN7+YZcbZ4a9RuxqofhPsBqVNsIAxdmxlPtwYoqS3OSiv8CCo3Rhkkfvg9v+8mkZw+MADEzqXs8ZYF4hZ//pPjLqkkyGmSJvh2SeWB60Du5th+4r6iQKBgQDtHuQR7n3Nrg8EEPqzb6X9/x/2ancbh6++3BCPwM8SM7jBbdQWgS+9WNlBokbhgks8BJeqMQHIPWB0MouwUSGwoyxWtKbGahX17xIr0fhkPvkJf06l68BVndQUxCyYrgOPYHEkvZf5do6x485w5Mgr5SzpBhOuot9zXdC47dqovQKBgHGf4/uUYr/UlX5DVmJJrjMewpYRt/J7f2o+eqrTaz5WsFX/WxdSy9+k7BHREw7e2LG2GAVJ/uiMRpS2UDYi6BTMKOEoQ1rDfRvlDroDXNpl8gZnw9f1SFnH7sF4TJqcvu5XRJm24418I+dTz3AvYOi0t2iphrQk/dOSz7XgAmERAoGBAKyBMq8Q8Bj4LhhpOdncucgFGP2uCqTOm76gXrQWMw8s7ZZbDlao+VApGTU0l5hrr8wkEypPqNpCPK+MLi/Bdl8I9rLFjib++qcGnBOhF7HmVkrggRkYX75pqebJqSASSKjAIs/11mA4LiugbYmYB0BX48pLD3qXJzTI5ZYEBHWJAoGBAK1bEpo40VKrPiODn95tM5ZfF+NIWsjdeAO/esXZmgFw3Cfdl881C7x1i9rRkXxItub93IbntKp2294yC7EVBdeOs6jsyzh8NCN6hPYDNL1z6r1bIu+4fT4o15sU7fHybbdC6iikAj+OsrQn4t01raCFCHp+g8RDmAdG/t82JSy8";
const TEST_RSA_A_PUB_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA5UnCVWkWJAp5TUsfJTKU\nPntpWOUoaXrdStFpKwJ2Fcc80sIap6r75EArKLetj1Sz9Y6nU9O825PLZDIn290z\n43c55TbIgzdQsB1tpG0uf1h/MVU3j37gQR5BciLuJ5lL5Z898q6pd99wyChB29cX\nGY3cFxjlu9AILXq5VJApX2hwguApU7OM38PUiZcbyfbUQn8NxS7w3qTbh+Kazq0p\ngXKV9ASFatU/qLFqGe1YIJgApnhMavwDBuSLzqfw4o4d5LwBFHnMOeQyMvsElioG\nRyrIGG43FWCL6LUNn4tHpbyverVF5ADWIshATeOq7MbO+1DITnz/G/gtAkUsF67f\nJQIDAQAB\n-----END PUBLIC KEY-----\n";
const TEST_RSA_A_CERT_PEM: &str = "-----BEGIN CERTIFICATE-----\nMIIC5jCCAc6gAwIBAgIUQk9ThoMNSeQ17DmIekz70tNTXvowDQYJKoZIhvcNAQEL\nBQAwEzERMA8GA1UEAwwIdGVzdC1yc2EwHhcNMjYxMjI5MTMyNzEwWhcNMzYxMjI2\nMTMyNzEwWjATMREwDwYDVQQDDAh0ZXN0LXJzYTCCASIwDQYJKoZIhvcNAQEBBQAD\nggEPADCCAQoCggEBAOVJwlVpFiQKeU1LHyUylD57aVjlKGl63UrRaSsCdhXHPNLC\nGqeq++RAKyi3rY9Us/WOp1PTvNuTy2QyJ9vdM+N3OeU2yIM3ULAdbaRtLn9YfzFV\nN49+4EEeQXIi7ieZS+WfPfKuqXffcMgoQdvXFxmN3BcY5bvQCC16uVSQKV9ocILg\nKVOzjN/D1ImXG8n21EJ/DcUu8N6k24fims6tKYFylfQEhWrVP6ixahntWCCYAKZ4\nTGr8Awbki86n8OKOHeS8ARR5zDnkMjL7BJYqBkcqyBhuNxVgi+i1DZ+LR6W8r3q1\nReQA1iLIQE3jquzGzvtQyE58/xv4LQJFLBeu3yUCAwEAAaMyMDAwHQYDVR0OBBYE\nFDBaI58fuDpM9N3PgM3hWIh6QhuKMA8GA1UdEwEB/wQFMAMBAf8wDQYJKoZIhvcN\nAQELBQADggEBAJP9iHDKby4b29NCaXMcZlVrxjPgndhNwe6VvVCQ2brewHIlt+zh\nB1kN0upvGSBQZeTdscxoteP3EbnvMSjbhXNBhx3QwucHl5BG8FnXfrbOweOgLz4p\noYv1LNgFMgs+m1K4MRjguHRSKKbEgMbkoOCaEWoFszksdCxAzBA7B0sMvdNWHoH5\nkk4B3Py/CN+SgtqTcAKOFckwmMQ0gBRDuBkVNBaR6DSQsa/x/ss7wF/2H3tZdDMS\na7TAALgeW7slG1yzyQO66bIMee1EbbRRUQDoN7KEu15Oj1a7XXHfJY2YgqMwWAUO\nDBumHdRQAvXe11J4lx702MUipeS4sBhKGdA=\n-----END CERTIFICATE-----\n";
pub(super) const TEST_RSA_A_N: &str = "5UnCVWkWJAp5TUsfJTKUPntpWOUoaXrdStFpKwJ2Fcc80sIap6r75EArKLetj1Sz9Y6nU9O825PLZDIn290z43c55TbIgzdQsB1tpG0uf1h_MVU3j37gQR5BciLuJ5lL5Z898q6pd99wyChB29cXGY3cFxjlu9AILXq5VJApX2hwguApU7OM38PUiZcbyfbUQn8NxS7w3qTbh-Kazq0pgXKV9ASFatU_qLFqGe1YIJgApnhMavwDBuSLzqfw4o4d5LwBFHnMOeQyMvsElioGRyrIGG43FWCL6LUNn4tHpbyverVF5ADWIshATeOq7MbO-1DITnz_G_gtAkUsF67fJQ";
pub(super) const TEST_RSA_A_E: &str = "AQAB";

pub(super) const TEST_RSA_B_PRIV_PKCS8_B64: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDNbz+wlRmzU9M1YcUg5CpNENlLUa2Xlun2F9uO9Rl9BUV1EvRZv+PCghGgEJvzYwpSVFlAxloB+/V+I7g3O30cavCzENqiKEYOnY2cytkZA+4ywXXBQO4NKBW+nNZ5yG6XZvdYLYIr+2KFa5kraStimzFW6P6LacE88Ff1fs9M19Bya3INQsY2FCmoO8Zl/kBSL8y8wrBczN/5Sc0G5sk3BmU9GPdf7uyroTi/i89AttA688qK5+xYD9qMX9n1eYCj5Kll+PxznEz6BXmDmhgb72E9ZSx2Ilo5YVdK519209UKk+jBhLbht1Z3nI617E0Qe4+JElQqY+iHtxiTyPi9AgMBAAECggEAOKPEhpYFOPkSkXQ8Wn4t34OWtXp2hwX3yX74bOjMtzh91vJ75kbOr/EWlPAfXzJeRSa2WPKXHFbwb2+/uZKwQuaFKImsDetWrW7o/WK8CnaX9Ox73+Vb/MqhfCVXyMnnG90qsugRLLkph6mL2Hktmgk5yEGC9MMaoQeO6MOmugOD2HD137YiWt0jRc3p4P9Ss4Pdc9AX15ogEeLAC56LktGwdFLMFUxJL4ozNlhWTHbpqmr7Qhcu+vEt7WTz96IgjhTV5OOjzwrS78kjOlWBbZReKCLQCCyy6N6kX5l2VKdQwHPQhxzTDUgGxX+CpT8O9mbkBQ8qjNfg8QVQzSFcbQKBgQD1dPfse6R9pQGm7HesDEE7drbTYs4GRe4KPyra9kFN8UmGqszIDe/UwGmzPGlHuG6/qhyxyyQ86dc8lSnE8rY3GabPA2hSfbhS+vrTE+aTsGn6l0fed8JPmKYUppnmDVplfTKzGxmsiWkDO0ujVN9CZhtPufcL+Wr5LICQ/l2RUwKBgQDWQjJb63iYi2mOb92qlMXvUwqtYzpce1mInGYuzDFfbWPZOuDFqziCViL7SEmqjui6G8aYfGdk/ZWA9LDpqbAWSq3HqLBOHUv0hNBgmJRWSb9oe8ucL8EP6ylw02YrgELpcS10WBfJlPjK7tBJdR3tRlajLvbKflK4V/5FeEm7rwKBgQDPj9DS1h9b7DvAZvgvsdE7soCZslSb82h+m7nmnRTODzrouOggR8DF/MulOHGip3BnfTd0lV6Yb/mFjnFazQ+O+o8XQT9nek5zRS7zbUGvJCAKOwEYO9dBrcjLb7J2WlZVuhA0ardEMpJtnCey/2Mn5+YyfgRNyOVPvfUeJysCZwKBgQCo4mDjh4X1Z956Qb8OGFq0vFYsOYzlHO2D+xOoS5eXSphrwDcwWDggtFi6jU5TvHXBTOeLhnPRbPkNPtK8O97qk07LlDH0QK+AO7gsi9hQ86yGZR4nLJUXQRvXLSrZmy4i5+0WSeHmKSC6hOd1H3XJc6oS0pABKPV3DRUGGTy1TQKBgDNpAmAIcqZCSDLR6/Yxb0cGp/0i3qZwTmtr1Lxh/WrDiK9v8lbaDdA+BL2mP+mmfc9CY4pVnZrMDirxPzUFyEkOe2RpVIXslFMM1kPIUPcI4H+v0Xuz5riVx15f0gDAEtmpb0oLxA7DC6xcec7AMcesaeBFtVnn8hrPWdOeOdra";
pub(super) const TEST_RSA_B_N: &str = "zW8_sJUZs1PTNWHFIOQqTRDZS1Gtl5bp9hfbjvUZfQVFdRL0Wb_jwoIRoBCb82MKUlRZQMZaAfv1fiO4Nzt9HGrwsxDaoihGDp2NnMrZGQPuMsF1wUDuDSgVvpzWechul2b3WC2CK_tihWuZK2krYpsxVuj-i2nBPPBX9X7PTNfQcmtyDULGNhQpqDvGZf5AUi_MvMKwXMzf-UnNBubJNwZlPRj3X-7sq6E4v4vPQLbQOvPKiufsWA_ajF_Z9XmAo-SpZfj8c5xM-gV5g5oYG-9hPWUsdiJaOWFXSudfdtPVCpPowYS24bdWd5yOtexNEHuPiRJUKmPoh7cYk8j4vQ";
pub(super) const TEST_RSA_B_E: &str = "AQAB";

const TEST_RSA_1024_PUB_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDpwt4bHuvS+rg6Zn+94o+wvb3y\nlCYmTJqGaV3DrISdxbK5ekOchtMzqf/Q3WeFiBo1OHCjeFudTkn0azCMi4rFZbH+\ndst1K3C3LOKTzIElhCs5DlzbDQnzBrJ2qCrT1VpeCcNs6XOlXttPv1AMMEelBHra\nLMdGv3XAC/RgKdV7ZQIDAQAB\n-----END PUBLIC KEY-----\n";
const TEST_RSA_1024_N: &str = "6cLeGx7r0vq4OmZ_veKPsL298pQmJkyahmldw6yEncWyuXpDnIbTM6n_0N1nhYgaNThwo3hbnU5J9GswjIuKxWWx_nbLdStwtyzik8yBJYQrOQ5c2w0J8waydqgq09VaXgnDbOlzpV7bT79QDDBHpQR62izHRr91wAv0YCnVe2U";
const TEST_RSA_1024_E: &str = "AQAB";

pub(super) fn sign_rs256(priv_pkcs8_b64: &str, header_json: &str, payload_json: &str) -> String {
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    let priv_der = base64::engine::general_purpose::STANDARD
        .decode(priv_pkcs8_b64.as_bytes())
        .expect("decode test rsa pkcs8");
    let signing_key = rustls::crypto::aws_lc_rs::sign::any_supported_type(
        &PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(priv_der)),
    )
    .expect("load test rsa signing key");
    let signer = signing_key
        .choose_scheme(&[rustls::SignatureScheme::RSA_PKCS1_SHA256])
        .expect("choose rsa pkcs1 sha256");
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
        URL_SAFE_NO_PAD.encode(payload_json.as_bytes()),
    );
    let sig = signer.sign(input.as_bytes()).expect("sign rs256");
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(&sig))
}

fn der_asn1_int_to_fixed32(input: &[u8]) -> (&[u8], [u8; 32]) {
    assert_eq!(input[0], 0x02, "expected ASN.1 INTEGER");
    let len = input[1] as usize;
    assert!(len < 0x80, "unexpected long DER len");
    let raw = &input[2..2 + len];
    let stripped = strip_leading_zeros(raw);
    assert!(stripped.len() <= 32, "P-256 scalar exceeds 32 bytes");
    let mut out = [0u8; 32];
    out[32 - stripped.len()..].copy_from_slice(stripped);
    (&input[2 + len..], out)
}

fn der_to_p1363_es256(der: &[u8]) -> [u8; 64] {
    assert_eq!(der[0], 0x30, "expected ASN.1 SEQUENCE");
    let seq_len = der[1] as usize;
    assert_eq!(seq_len + 2, der.len());
    let (rest, r) = der_asn1_int_to_fixed32(&der[2..]);
    let (end, s) = der_asn1_int_to_fixed32(rest);
    assert!(end.is_empty());
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(&r);
    out[32..].copy_from_slice(&s);
    out
}

pub(super) fn gen_p256_pair() -> (rcgen::KeyPair, String, String, String, String) {
    let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("p256 key");
    let pub_pem = kp.public_key_pem();
    let cert_params = rcgen::CertificateParams::new(vec!["idp.pgarbor.test".into()]).expect("cert params");
    let cert_pem = cert_params.self_signed(&kp).expect("self signed").pem();
    let raw = kp.public_key_raw();
    assert_eq!(raw.len(), 65);
    assert_eq!(raw[0], 0x04);
    let x = URL_SAFE_NO_PAD.encode(&raw[1..33]);
    let y = URL_SAFE_NO_PAD.encode(&raw[33..65]);
    (kp, pub_pem, cert_pem, x, y)
}

pub(super) fn sign_es256(kp: &rcgen::KeyPair, header_json: &str, payload_json: &str) -> String {
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    let signing_key = rustls::crypto::aws_lc_rs::sign::any_supported_type(
        &PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(kp.serialized_der())),
    )
    .expect("load p256 signing key");
    let signer = signing_key
        .choose_scheme(&[rustls::SignatureScheme::ECDSA_NISTP256_SHA256])
        .expect("choose ecdsa p256 sha256");
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
        URL_SAFE_NO_PAD.encode(payload_json.as_bytes()),
    );
    let der_sig = signer.sign(input.as_bytes()).expect("sign es256");
    let p1363 = der_to_p1363_es256(&der_sig);
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(p1363))
}

#[test]
fn asymmetric_rs256_pem_cert_jwks_and_security_checks() {
    let cfg = OidcConfig::new(ISSUER, AUDIENCE);
    let now = now_secs();
    let payload = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now + 300);

    let spki_v = AsymmetricVerifier::from_pem(TEST_RSA_A_PUB_PEM.as_bytes(), Some("rsa-a".into())).expect("spki");
    let cert_v = AsymmetricVerifier::from_pem(TEST_RSA_A_CERT_PEM.as_bytes(), Some("rsa-a".into())).expect("cert");
    let jwks = format!(
        r#"{{"keys":[
            {{"kty":"RSA","use":"enc","kid":"enc-1","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}},
            {{"kty":"RSA","use":"sig","key_ops":["encrypt"],"kid":"no-verify","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}},
            {{"kty":"RSA","use":"sig","alg":"RS256","kid":"rsa-a","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},
            {{"kty":"RSA","use":"sig","key_ops":["verify"],"alg":"RS256","kid":"rsa-b","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}
        ]}}"#
    );
    let jwks_v = AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).expect("jwks");

    let tok_a = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256","typ":"JWT","kid":"rsa-a"}"#, &payload);
    let tok_b = sign_rs256(TEST_RSA_B_PRIV_PKCS8_B64, r#"{"alg":"RS256","typ":"JWT","kid":"rsa-b"}"#, &payload);
    let tok_no_kid = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"RS256","typ":"JWT"}"#, &payload);

    assert_eq!(cfg.verify_token(&tok_a, &spki_v, now).expect("spki verify").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_a, &cert_v, now).expect("cert verify").sub.as_deref(), Some("alice"));
    // Multi-key JWKS rotation selects by kid and rejects missing/unknown kid.
    assert_eq!(cfg.verify_token(&tok_a, &jwks_v, now).expect("jwks a").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_b, &jwks_v, now).expect("jwks b").sub.as_deref(), Some("alice"));
    assert!(cfg.verify_token(&tok_no_kid, &jwks_v, now).is_err(), "multi-key JWKS must require kid");
    assert!(cfg.verify_token(&tok_b, &spki_v, now).is_err(), "wrong key/kid rejected");

    // Tampered payload rejected.
    let parts: Vec<&str> = tok_a.split('.').collect();
    let evil_p = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"postgres","exp":{}}}"#, now + 300);
    let tampered = format!("{}.{}.{}", parts[0], URL_SAFE_NO_PAD.encode(evil_p.as_bytes()), parts[2]);
    assert!(cfg.verify_token(&tampered, &spki_v, now).is_err());

    // Algorithm confusion (HS256, ES256, RS384, none) rejected.
    assert!(!spki_v.supports_alg("ES256"));
    assert!(!spki_v.supports_alg("HS256"));
    assert!(!spki_v.supports_alg("RS384"));
    assert!(!spki_v.supports_alg("none"));
    let hs_confused = sign_token(r#"{"alg":"HS256","kid":"rsa-a"}"#, &payload, TEST_RSA_A_PUB_PEM.as_bytes());
    assert!(cfg.verify_token(&hs_confused, &spki_v, now).is_err());
    let es_confused = sign_rs256(TEST_RSA_A_PRIV_PKCS8_B64, r#"{"alg":"ES256","kid":"rsa-a"}"#, &payload);
    assert!(cfg.verify_token(&es_confused, &spki_v, now).is_err());
    let expired = sign_rs256(
        TEST_RSA_A_PRIV_PKCS8_B64,
        r#"{"alg":"RS256","kid":"rsa-a"}"#,
        &format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now - 120),
    );
    assert!(cfg.verify_token(&expired, &spki_v, now).is_err());

    // RSA < 2048-bit rejected in both PEM and JWKS.
    assert!(AsymmetricVerifier::from_pem(TEST_RSA_1024_PUB_PEM.as_bytes(), None).is_err());
    let jwks_1024 = format!(r#"{{"keys":[{{"kty":"RSA","kid":"weak","n":"{TEST_RSA_1024_N}","e":"{TEST_RSA_1024_E}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(jwks_1024.as_bytes(), None).is_err());

    // Duplicate kid, wrong alg, and leading-zero n rejected in JWKS.
    let dup_kid = format!(
        r#"{{"keys":[{{"kty":"RSA","kid":"k1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}},{{"kty":"RSA","kid":"k1","n":"{TEST_RSA_B_N}","e":"{TEST_RSA_B_E}"}}]}}"#
    );
    assert!(AsymmetricVerifier::from_jwks_json(dup_kid.as_bytes(), None).is_err());
    let bad_alg = format!(r#"{{"keys":[{{"kty":"RSA","alg":"RS384","kid":"k1","n":"{TEST_RSA_A_N}","e":"{TEST_RSA_A_E}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(bad_alg.as_bytes(), None).is_err());
    let mut padded_n = vec![0u8];
    padded_n.extend_from_slice(&URL_SAFE_NO_PAD.decode(TEST_RSA_A_N).expect("n"));
    let padded_jwks = format!(r#"{{"keys":[{{"kty":"RSA","kid":"k1","n":"{}","e":"{TEST_RSA_A_E}"}}]}}"#, URL_SAFE_NO_PAD.encode(&padded_n));
    assert!(AsymmetricVerifier::from_jwks_json(padded_jwks.as_bytes(), None).is_err());
}

#[test]
fn asymmetric_es256_pem_cert_jwks_rotation_and_edge_cases() {
    let (kp_a, pem_a, cert_a, x_a, y_a) = gen_p256_pair();
    let (kp_b, _pem_b, _cert_b, x_b, y_b) = gen_p256_pair();
    let cfg = OidcConfig::new(ISSUER, AUDIENCE);
    let now = now_secs();
    let payload = format!(r#"{{"iss":"{ISSUER}","aud":"{AUDIENCE}","sub":"alice","exp":{}}}"#, now + 300);

    let spki_v = AsymmetricVerifier::from_pem(pem_a.as_bytes(), Some("ec-a".into())).expect("ec spki");
    let cert_v = AsymmetricVerifier::from_pem(cert_a.as_bytes(), Some("ec-a".into())).expect("ec cert");
    let jwks = format!(
        r#"{{"keys":[
            {{"kty":"EC","crv":"P-256","use":"sig","alg":"ES256","kid":"ec-a","x":"{x_a}","y":"{y_a}"}},
            {{"kty":"EC","crv":"P-256","use":"sig","alg":"ES256","kid":"ec-b","x":"{x_b}","y":"{y_b}"}}
        ]}}"#
    );
    let jwks_v = AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), None).expect("ec jwks");
    let pinned_v = AsymmetricVerifier::from_jwks_json(jwks.as_bytes(), Some("ec-b".into())).expect("pinned");

    let tok_a = sign_es256(&kp_a, r#"{"alg":"ES256","typ":"JWT","kid":"ec-a"}"#, &payload);
    let tok_b = sign_es256(&kp_b, r#"{"alg":"ES256","typ":"JWT","kid":"ec-b"}"#, &payload);
    assert_eq!(cfg.verify_token(&tok_a, &spki_v, now).expect("ec spki ok").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_a, &cert_v, now).expect("ec cert ok").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_a, &jwks_v, now).expect("ec jwks a").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_b, &jwks_v, now).expect("ec jwks b").sub.as_deref(), Some("alice"));
    assert_eq!(cfg.verify_token(&tok_b, &pinned_v, now).expect("ec pinned b").sub.as_deref(), Some("alice"));
    assert!(cfg.verify_token(&tok_a, &pinned_v, now).is_err(), "pinned kid must reject other key");

    // Wrong curve (P-384) rejected in PEM and JWKS.
    let p384 = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).expect("p384");
    assert!(AsymmetricVerifier::from_pem(p384.public_key_pem().as_bytes(), None).is_err());
    let p384_jwks = format!(r#"{{"keys":[{{"kty":"EC","crv":"P-384","kid":"p384","x":"{x_a}","y":"{y_a}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(p384_jwks.as_bytes(), None).is_err());

    // Wrong length x/y and wrong JWK alg rejected.
    let short_x = URL_SAFE_NO_PAD.encode([1u8; 31]);
    let bad_xy = format!(r#"{{"keys":[{{"kty":"EC","crv":"P-256","kid":"k","x":"{short_x}","y":"{y_a}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(bad_xy.as_bytes(), None).is_err());
    let bad_alg = format!(r#"{{"keys":[{{"kty":"EC","crv":"P-256","alg":"ES384","kid":"k","x":"{x_a}","y":"{y_a}"}}]}}"#);
    assert!(AsymmetricVerifier::from_jwks_json(bad_alg.as_bytes(), None).is_err());

    // Key-type / alg confusion rejected.
    assert!(!spki_v.supports_alg("RS256"));
    let rs_confused = sign_es256(&kp_a, r#"{"alg":"RS256","kid":"ec-a"}"#, &payload);
    assert!(cfg.verify_token(&rs_confused, &spki_v, now).is_err());

    // P1363 edge cases: wrong length and zero r/s rejected.
    assert!(p1363_to_der_es256(&[1u8; 63]).is_err());
    assert!(p1363_to_der_es256(&[1u8; 65]).is_err());
    let mut zero_r = [1u8; 64];
    zero_r[..32].fill(0);
    assert!(p1363_to_der_es256(&zero_r).is_err());
    let mut zero_s = [1u8; 64];
    zero_s[32..].fill(0);
    assert!(p1363_to_der_es256(&zero_s).is_err());
}
