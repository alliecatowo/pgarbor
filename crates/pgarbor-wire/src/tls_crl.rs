// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! CRL PEM loading for `ssl_crl_file` and `ssl_crl_dir`.
//!
//! Enforces one current CRL (with `lastUpdate <= now < nextUpdate`) per issuer across all loaded
//! files. `rustls` validates signatures and chain coverage during the TLS handshake.
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use pgarbor_common::{PgError, Result, SqlState};
use rustls::pki_types::{CertificateRevocationListDer, pem::PemObject};

fn invalid(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message.into())
}

fn load_crl_file(
    path: &Path,
    source_label: &str,
    now: x509_parser::time::ASN1Time,
    issuers: &mut HashSet<Vec<u8>>,
    lists: &mut Vec<CertificateRevocationListDer<'static>>,
) -> Result<usize> {
    let mut loaded = 0usize;
    let iter = CertificateRevocationListDer::pem_file_iter(path)
        .map_err(|_| invalid(format!("cannot open {source_label}")))?;
    for item in iter {
        let der = item.map_err(|_| invalid(format!("invalid PEM in {source_label}")))?;
        let Ok(([], list)) = x509_parser::parse_x509_crl(der.as_ref()) else {
            return Err(invalid(format!("invalid revocation list in {source_label}")));
        };
        if list.last_update() > now || list.next_update().is_none_or(|end| end <= now) {
            return Err(invalid(format!(
                "{source_label} requires current lists with a future nextUpdate"
            )));
        }
        if !issuers.insert(list.issuer().as_raw().to_vec()) {
            return Err(invalid(format!("duplicate issuer in {source_label}")));
        }
        lists.push(der);
        loaded += 1;
    }
    Ok(loaded)
}

/// Load CRLs from `ssl_crl_file` and/or every regular file in `ssl_crl_dir` (sorted by name).
pub(super) fn load_revocation_lists(
    crl_file: Option<&Path>,
    crl_dir: Option<&Path>,
) -> Result<Vec<CertificateRevocationListDer<'static>>> {
    let mut lists = Vec::new();
    let mut issuers = HashSet::new();
    let now = x509_parser::time::ASN1Time::now();

    if let Some(path) = crl_file {
        let count = load_crl_file(path, "ssl_crl_file", now, &mut issuers, &mut lists)?;
        if count == 0 {
            return Err(invalid("ssl_crl_file requires at least one PEM revocation list"));
        }
    }

    if let Some(dir) = crl_dir {
        let meta = std::fs::metadata(dir).map_err(|_| invalid("cannot open ssl_crl_dir"))?;
        if !meta.is_dir() {
            return Err(invalid("ssl_crl_dir must be a directory"));
        }
        let read_dir = std::fs::read_dir(dir).map_err(|_| invalid("cannot read ssl_crl_dir"))?;
        let mut files: Vec<PathBuf> = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|_| invalid("cannot read entry in ssl_crl_dir"))?;
            let path = entry.path();
            if path.is_file() {
                files.push(path);
            }
        }
        files.sort();
        let mut dir_count = 0usize;
        for path in files {
            let label = match path.file_name().and_then(|n| n.to_str()) {
                Some(name) => format!("ssl_crl_dir ({name})"),
                None => "ssl_crl_dir".to_string(),
            };
            let count = load_crl_file(&path, &label, now, &mut issuers, &mut lists)?;
            if count == 0 {
                return Err(invalid(format!("{label} requires at least one PEM revocation list")));
            }
            dir_count += count;
        }
        if dir_count == 0 {
            return Err(invalid("ssl_crl_dir requires at least one PEM revocation list"));
        }
    }

    Ok(lists)
}
