use crate::ddl::ext_spec::DefVal;
use super::*;

/// `DefVal` of a plain string, for tests.
fn option(name: &str, value: &str) -> DefItem {
    DefItem { name: name.into(), value: Some(DefVal::Str(value.into())), pos: None, arg_pos: None }
}

#[test]
fn connection_strings_are_checked_like_libpq() {
    let e = check_conninfo("testconn").unwrap_err();
    assert_eq!(e.message, "invalid connection string syntax: missing \"=\" after \"testconn\" in connection info string\n");
    assert!(check_conninfo("dbname=db i_dont_exist=x").is_err());
    assert_eq!(check_conninfo("port=-1 password='a b'").unwrap(), (Some("-1".into()), true));
}

#[test]
fn libpq_18_options_parse_and_only_the_safe_ones_may_connect() {
    // PG `PQconninfoOptions` knows these, so the string is valid; `sslkeylogfile` is not proxy-safe.
    assert!(check_conninfo("dbname=db sslkeylogfile=./log oauth_client_id=abcd").is_ok());
    let e = check_proxy_conninfo("password=foo sslkeylogfile=./noexist/log").unwrap_err();
    assert_eq!(e.message, "permission denied to set connection option \"sslkeylogfile\"");
    assert_eq!(e.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
    let e = check_proxy_conninfo("password=foo oauth_client_id=abcd").unwrap_err();
    assert_eq!(e.message, "permission denied to set connection option \"oauth_client_id\"");
    assert!(check_proxy_conninfo("host=h port=5432 sslmode=require").is_ok());
    assert!(check_conninfo("postgresql://u@h/db?sslkeylogfile=x").is_ok());
    assert!(check_conninfo("postgresql://u@h/db?bogus=x").is_err());
}

#[test]
fn a_missing_slot_needs_the_subscription_disabled() {
    let e = create_options(&[option("slot_name", "none")]).unwrap_err();
    assert_eq!(e.message, "subscription with slot_name = NONE must also set enabled = false");
    assert!(check_slot_name("s; DROP TABLE x; --").is_err());
}
