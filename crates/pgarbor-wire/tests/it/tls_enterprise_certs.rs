// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Ephemeral X.509 CA, server/client certificate, and CRL generators for `tls_enterprise`.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rcgen::{
    date_time_ymd, BasicConstraints, Certificate, CertificateParams,
    CertificateRevocationListParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyIdMethod, KeyPair, KeyUsagePurpose, RevocationReason, RevokedCertParams, SanType,
    SerialNumber, SignatureAlgorithm, PKCS_ECDSA_P256_SHA256,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

pub(super) struct GeneratedCa {
    pub(super) cert: Certificate,
    pub(super) key: KeyPair,
    pub(super) pem: String,
    pub(super) serial: u64,
}

pub(super) struct GeneratedCert {
    pub(super) pem: String,
    pub(super) key_pem: String,
    pub(super) der: Vec<u8>,
    pub(super) serial_dec: String,
}

pub(super) fn write_pem(dir: &Path, name: &str, content: &str, secret: bool) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).expect("write pem");
    if secret {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod 0600");
        }
    }
    path
}

fn cert_serial_dec(der: &[u8]) -> String {
    let ([], parsed) = x509_parser::parse_x509_certificate(der).expect("parse x509 cert") else {
        panic!("trailing bytes in certificate DER");
    };
    parsed.serial.to_string()
}

pub(super) fn generate_ca(cn: &str, alg: &'static SignatureAlgorithm, serial: u64) -> GeneratedCa {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("ca params");
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params.serial_number = Some(SerialNumber::from(serial));
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    params.distinguished_name = dn;
    let key = KeyPair::generate_for(alg).expect("ca key");
    let cert = params.self_signed(&key).expect("ca cert");
    let pem = cert.pem();
    GeneratedCa { cert, key, pem, serial }
}

pub(super) fn generate_intermediate_ca(parent: &GeneratedCa, cn: &str, serial: u64) -> GeneratedCa {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("inter params");
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params.serial_number = Some(SerialNumber::from(serial));
    params.use_authority_key_identifier_extension = true;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    params.distinguished_name = dn;
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("inter key");
    let cert = params
        .signed_by(&key, &parent.cert, &parent.key)
        .expect("inter cert");
    let pem = cert.pem();
    GeneratedCa { cert, key, pem, serial }
}

pub(super) fn issue_server_cert(
    ca: &GeneratedCa,
    cn: &str,
    alg: &'static SignatureAlgorithm,
    serial: u64,
) -> GeneratedCert {
    let mut params = CertificateParams::new(vec!["localhost".to_string()]).expect("srv params");
    params
        .subject_alt_names
        .push(SanType::IpAddress("127.0.0.1".parse::<IpAddr>().expect("ip")));
    params.serial_number = Some(SerialNumber::from(serial));
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, cn);
    params.distinguished_name = dn;
    let key = KeyPair::generate_for(alg).expect("srv key");
    let cert = params.signed_by(&key, &ca.cert, &ca.key).expect("srv cert");
    let der = cert.der().to_vec();
    let serial_dec = cert_serial_dec(&der);
    GeneratedCert {
        pem: cert.pem(),
        key_pem: key.serialize_pem(),
        der,
        serial_dec,
    }
}

pub(super) fn generate_self_signed_server_cert(alg: &'static SignatureAlgorithm) -> GeneratedCert {
    let mut params = CertificateParams::new(vec!["localhost".to_string()]).expect("srv params");
    params
        .subject_alt_names
        .push(SanType::IpAddress("127.0.0.1".parse::<IpAddr>().expect("ip")));
    params.is_ca = IsCa::NoCa;
    params.serial_number = Some(SerialNumber::from(100u64));
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "localhost");
    params.distinguished_name = dn;
    let key = KeyPair::generate_for(alg).expect("srv key");
    let cert = params.self_signed(&key).expect("srv cert");
    let der = cert.der().to_vec();
    let serial_dec = cert_serial_dec(&der);
    GeneratedCert {
        pem: cert.pem(),
        key_pem: key.serialize_pem(),
        der,
        serial_dec,
    }
}

pub(super) fn issue_client_cert(
    ca: &GeneratedCa,
    cn: Option<&str>,
    org: Option<&str>,
    serial: u64,
    eku: ExtendedKeyUsagePurpose,
) -> GeneratedCert {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("cli params");
    params.is_ca = IsCa::NoCa;
    params.serial_number = Some(SerialNumber::from(serial));
    params.extended_key_usages = vec![eku];
    params.use_authority_key_identifier_extension = true;
    let mut dn = DistinguishedName::new();
    if let Some(c) = cn {
        dn.push(DnType::CommonName, c);
    }
    if let Some(o) = org {
        dn.push(DnType::OrganizationName, o);
    }
    params.distinguished_name = dn;
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("cli key");
    let cert = params.signed_by(&key, &ca.cert, &ca.key).expect("cli cert");
    let der = cert.der().to_vec();
    let serial_dec = cert_serial_dec(&der);
    GeneratedCert {
        pem: cert.pem(),
        key_pem: key.serialize_pem(),
        der,
        serial_dec,
    }
}

pub(super) fn make_crl_pem(
    issuer: &GeneratedCa,
    revoked_serials: &[u64],
    this_offset: (bool, Duration),
    next_offset: (bool, Duration),
) -> String {
    let now = date_time_ymd(1970, 1, 1)
        + SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock after epoch");
    let this_update = if this_offset.0 {
        now + this_offset.1
    } else {
        now - this_offset.1
    };
    let next_update = if next_offset.0 {
        now + next_offset.1
    } else {
        now - next_offset.1
    };
    let revoked_certs = revoked_serials
        .iter()
        .map(|&serial| RevokedCertParams {
            serial_number: SerialNumber::from(serial),
            revocation_time: this_update,
            reason_code: Some(RevocationReason::KeyCompromise),
            invalidity_date: None,
        })
        .collect();
    CertificateRevocationListParams {
        this_update,
        next_update,
        crl_number: SerialNumber::from(1u64),
        issuing_distribution_point: None,
        revoked_certs,
        key_identifier_method: KeyIdMethod::Sha256,
    }
    .signed_by(&issuer.cert, &issuer.key)
    .expect("sign crl")
    .pem()
    .expect("crl pem")
}

pub(super) fn make_current_crl_pem(issuer: &GeneratedCa, revoked_serials: &[u64]) -> String {
    make_crl_pem(
        issuer,
        revoked_serials,
        (false, Duration::from_secs(3600)),
        (true, Duration::from_secs(86_400)),
    )
}

pub(super) fn make_expired_crl_pem(issuer: &GeneratedCa) -> String {
    CertificateRevocationListParams {
        this_update: date_time_ymd(2000, 1, 1),
        next_update: date_time_ymd(2000, 1, 2),
        crl_number: SerialNumber::from(1u64),
        issuing_distribution_point: None,
        revoked_certs: Vec::new(),
        key_identifier_method: KeyIdMethod::Sha256,
    }
    .signed_by(&issuer.cert, &issuer.key)
    .expect("expired crl")
    .pem()
    .expect("expired crl pem")
}

pub(super) fn generate_openssl_rsa_cert(dir: &Path, name: &str, digest_flag: &str) -> (PathBuf, PathBuf, String, Vec<u8>) {
    let cert_path = dir.join(format!("{name}.crt"));
    let key_path = dir.join(format!("{name}.key"));
    let cnf_path = dir.join(format!("{name}.cnf"));
    std::fs::write(
        &cnf_path,
        "[req]\n\
         distinguished_name = dn\n\
         x509_extensions = v3_ext\n\
         prompt = no\n\
         \n\
         [dn]\n\
         CN = localhost\n\
         \n\
         [v3_ext]\n\
         basicConstraints = critical,CA:FALSE\n\
         subjectAltName = DNS:localhost,IP:127.0.0.1\n",
    )
    .expect("write minimal openssl config");
    let output = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            digest_flag,
            "-nodes",
            "-days",
            "1",
            "-set_serial",
            "1",
            "-config",
        ])
        .arg(&cnf_path)
        .arg("-out")
        .arg(&cert_path)
        .arg("-keyout")
        .arg(&key_path)
        .output()
        .expect("run openssl to generate ephemeral RSA test cert");
    assert!(
        output.status.success(),
        "openssl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod rsa key");
    }
    let cert_pem = std::fs::read_to_string(&cert_path).expect("read rsa cert pem");
    let der = load_certs(&cert_pem)
        .into_iter()
        .next()
        .expect("rsa leaf der")
        .to_vec();
    (cert_path, key_path, cert_pem, der)
}

pub(super) fn load_certs(pem: &str) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("parse cert pem")
}

pub(super) fn load_key(pem: &str) -> PrivateKeyDer<'static> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).expect("parse key pem")
}
