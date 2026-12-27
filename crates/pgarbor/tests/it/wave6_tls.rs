//! Integration tests for wave 6H: truthful `pg_stat_ssl` and `pg_stat_get_activity` SSL columns.
use pgarbor::{BranchRef, Database, SessionOptions};
use pgarbor_common::serverstats::TlsStats;

#[test]
fn pg_stat_ssl_reports_plaintext_and_active_tls_sessions_truthfully() {
    let db = Database::in_memory().expect("in-memory db");

    let mut plain = db
        .session("main", SessionOptions { client_port: Some(54322), ..SessionOptions::default() })
        .expect("plaintext session");
    let plain_out = plain
        .simple_query(
            "SELECT ssl, version, cipher, bits, client_dn, client_serial, issuer_dn \
             FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
        )
        .expect("plain pg_stat_ssl query");
    let plain_row = &plain_out[0].result.rows()[0];
    assert_eq!(plain_row[0].as_bool(), Some(false));
    for col in &plain_row[1..] {
        assert!(col.is_null(), "expected NULL for plaintext SSL detail column, got {col:?}");
    }

    let mut tls = db
        .session_on_tls(
            &BranchRef::name("main"),
            SessionOptions { client_port: Some(54321), ..SessionOptions::default() },
            TlsStats {
                version: "TLSv1.3",
                cipher: "TLS_AES_256_GCM_SHA384",
                bits: 256,
                client_dn: Some("/CN=alice".to_string()),
                client_serial: Some("123456789".to_string()),
                issuer_dn: Some("/CN=pgarbor-test-ca".to_string()),
            },
        )
        .expect("tls session");
    let tls_out = tls
        .simple_query(
            "SELECT ssl, version, cipher, bits, client_dn, client_serial::text, issuer_dn \
             FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
        )
        .expect("tls pg_stat_ssl query");
    let tls_row = &tls_out[0].result.rows()[0];
    assert_eq!(tls_row[0].as_bool(), Some(true));
    assert_eq!(tls_row[1].as_str(), Some("TLSv1.3"));
    assert_eq!(tls_row[2].as_str(), Some("TLS_AES_256_GCM_SHA384"));
    assert_eq!(tls_row[3].as_i32(), Some(256));
    assert_eq!(tls_row[4].as_str(), Some("/CN=alice"));
    assert_eq!(tls_row[5].as_str(), Some("123456789"));
    assert_eq!(tls_row[6].as_str(), Some("/CN=pgarbor-test-ca"));

    // Verify pg_stat_get_activity agrees with pg_stat_ssl.
    let act_out = tls
        .simple_query(
            "SELECT s.ssl, s.sslversion, s.sslcipher, s.sslbits, s.ssl_client_dn, s.ssl_issuer_dn \
             FROM pg_stat_get_activity(pg_backend_pid()) s(\
               datid, pid, usesysid, application_name, state, query, wait_event_type, wait_event, \
               xact_start, query_start, backend_start, state_change, client_addr, client_hostname, \
               client_port, backend_xid, backend_xmin, backend_type, ssl, sslversion, sslcipher, \
               sslbits, ssl_client_dn, ssl_client_serial, ssl_issuer_dn, gss_auth, gss_princ, \
               gss_enc, gss_delegation, leader_pid, query_id\
             )",
        )
        .expect("pg_stat_get_activity query");
    let act_row = &act_out[0].result.rows()[0];
    assert_eq!(act_row[0].as_bool(), Some(true));
    assert_eq!(act_row[1].as_str(), Some("TLSv1.3"));
    assert_eq!(act_row[2].as_str(), Some("TLS_AES_256_GCM_SHA384"));
    assert_eq!(act_row[3].as_i32(), Some(256));
    assert_eq!(act_row[4].as_str(), Some("/CN=alice"));
    assert_eq!(act_row[5].as_str(), Some("/CN=pgarbor-test-ca"));

    tls.close();
    plain.close();
}
