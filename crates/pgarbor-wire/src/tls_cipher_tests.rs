// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
use super::cipher_stats;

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
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    for suite in provider.cipher_suites {
        let (name, bits) = cipher_stats(suite.suite())
            .unwrap_or_else(|err| panic!("default suite {:?} failed to map: {err}", suite.suite()));
        assert!(!name.is_empty());
        assert!(matches!(bits, 128 | 256));
    }
}
