//! Statement clock: an autocommit statement starts its own transaction, so its
//! `transaction_timestamp()` and `statement_timestamp()` read the same instant.
use crate::support;
use pgarbor_types::Datum;
use support::rows;

#[test]
fn autocommit_statement_and_transaction_clocks_agree() {
    let (_db, mut s) = crate::support::open_main();
    for _ in 0..25 {
        let sql = "SELECT transaction_timestamp() = statement_timestamp(), now() = transaction_timestamp()";
        assert_eq!(rows(&mut s, sql), vec![vec![Datum::Bool(true), Datum::Bool(true)]]);
    }
}
