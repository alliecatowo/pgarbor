//! Every place that prints the PostgreSQL release prints the same one.

#[test]
fn pg_config_and_version_name_the_server_version() {
    let (_db, mut session) = crate::support::open_main();
    let rows = session
        .simple_query(
            "SELECT setting = 'PostgreSQL ' || current_setting('server_version'), \
             starts_with(version(), setting || ' ') FROM pg_config WHERE name = 'VERSION'",
        )
        .expect("query");
    let printed = format!("{rows:?}");
    assert!(printed.contains("Bool(true), Bool(true)"), "{printed}");
}
