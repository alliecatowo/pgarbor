//! Integration tests for wave 1 extension fixes: pgcrypto digests/HMACs/errors, seg, and isn.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::contrib::{isn, seg};
use pgarbor_types::Datum;
use support::{execute, rows};

fn session(db: &Database, user: &str) -> Session {
    let options = SessionOptions { user: user.into(), ..Default::default() };
    db.session("main", options).expect("session")
}

fn text(s: &mut Session, sql: &str) -> String {
    match rows(s, sql).into_iter().next().and_then(|row| row.into_iter().next()) {
        Some(Datum::Text(t)) => t,
        other => panic!("expected text, got {other:?}: {sql}"),
    }
}

fn failure(s: &mut Session, sql: &str) -> String {
    let e = s.simple_query(sql).expect_err(sql);
    format!("{} {}", e.sqlstate.code(), e.message)
}

#[test]
fn pgcrypto_extra_digests_and_hmacs_match_pg187() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE EXTENSION pgcrypto");

    let digest_cases = [
        ("sha3-224", "e642824c3f8cf24ad09234ee7d3c766fc9a3a5168d0c94ad73b46fdf"),
        ("sha3-256", "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"),
        ("sha3-384", "ec01498288516fc926459f58e2c6ad8df9b473cb0fc08c2596da7cf0e49be4b298d88cea927ac7f539f1edf228376d25"),
        ("sha3-512", "b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0"),
        ("blake2b512", "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923"),
        ("blake2s256", "508c5e8c327c14e2e1a72ba34eeb452f37458b209ed63a294d999b4c86675982"),
        ("ripemd160", "8eb208f7e05d987a9b044a8e98c6b087f15a0bfc"),
        ("ripemd-160", "8eb208f7e05d987a9b044a8e98c6b087f15a0bfc"),
        ("ripemd", "8eb208f7e05d987a9b044a8e98c6b087f15a0bfc"),
        ("rmd160", "8eb208f7e05d987a9b044a8e98c6b087f15a0bfc"),
        ("sm3", "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0"),
        ("id-rsassa-pkcs1-v1_5-with-sha3-256", "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"),
    ];
    for (alg, want) in digest_cases {
        assert_eq!(text(&mut s, &format!("SELECT encode(digest('abc', '{alg}'), 'hex')")), want, "{alg}");
    }

    let hmac_cases = [
        ("sha3-256", "09b6dbab8d11795ca7c8d82f1cf91682013c7cb980abbb25473be4ae7f7b5683"),
        ("sha3-512", "085e4e83503f40b82fef38438bc4905a55dbaa8c8878097a899db0b57ce7da57a368251c34474f60b3ebacb39b2edaca4b290456411c76ec7ab61944cfe2288e"),
        ("blake2b512", "05cc4815438d5cfe68fff446b8df57828cc96189de4b4e928e3f06d815d64e5bc15124a02ffd39859b3e2476da03bc0235ca86df623af2a5631779809e9fd04a"),
        ("blake2s256", "0018bfddc0c878b3e270c6e59b35af01e164a42d89499c9447a90b58a4d60eb3"),
        ("ripemd160", "67fdce738ebfc7372bcd38f03c023b5746724d18"),
        ("sm3", "28e63256e7c5a087b1f073265dc53092163f7b82729735d06f28f10af9d52393"),
    ];
    for (alg, want) in hmac_cases {
        assert_eq!(text(&mut s, &format!("SELECT encode(hmac('abc', 'key', '{alg}'), 'hex')")), want, "hmac {alg}");
    }

    assert_eq!(
        failure(&mut s, "SELECT digest('abc', 'sha3_256')"),
        "22023 Cannot use \"sha3_256\": No such hash algorithm"
    );
    assert_eq!(
        failure(&mut s, "SELECT digest('abc', 'blake2b')"),
        "22023 Cannot use \"blake2b\": No such hash algorithm"
    );
    assert_eq!(
        failure(&mut s, "SELECT digest('abc', 'blake2s')"),
        "22023 Cannot use \"blake2s\": No such hash algorithm"
    );
    assert_eq!(
        failure(&mut s, "SELECT digest('abc', 'shake128')"),
        "XX000 EVP_MD_CTX_size() failed"
    );
}

#[test]
fn seg_parse_show_and_compare() {
    let a = seg::Seg::parse("1.2 .. 3.4").expect("parse");
    let b = seg::Seg::parse("1.2 .. 3.5").expect("parse");
    assert_eq!(a.show(), "1.2 .. 3.4");
    assert_eq!(seg::Seg::decode(&a.encode()).expect("decode"), a);
    assert!(a.compare(&b).is_lt());
}

#[test]
fn isn_roundtrip_and_check_digit() {
    let isbn13 = isn::parse("isbn13_in", "978-0-393-04002-9", false).expect("parse isbn13");
    assert_eq!(isn::format(isbn13, false).expect("format"), "978-0-393-04002-9");
    assert_eq!(isn::format(isbn13, true).expect("format short"), "0-393-04002-X");
    assert_eq!(isn::decode(&isn::encode(isbn13)).expect("decode"), isbn13);

    let err = isn::parse("isbn_in", "0-901690-54-7", false).expect_err("bad check digit");
    assert_eq!(err.message, "invalid check digit for ISBN number: \"0-901690-54-7\", should be 6");
}
