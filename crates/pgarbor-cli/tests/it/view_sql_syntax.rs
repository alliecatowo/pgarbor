//! Calls written in SQL syntax print that way in a view; the text is PostgreSQL 18.6's.
use serde_json::json;
use support::*;

use crate::support;

#[test]
fn sql_syntax_calls_keep_their_form() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql(
        "main",
        "CREATE VIEW v AS SELECT overlay('foo' placing 'bar' from 2) AS o, position('a' in 'ba') AS p, \
         substring('foo' similar 'f' escape '#') AS s, trim(trailing from ' x ') AS t, \
         ('a' is normalized) AS n, substring('foo' from 'oo') AS f",
    ));
    assert_eq!(
        c.rows("main", "SELECT pg_get_viewdef('v', true)"),
        json!([[concat!(
            " SELECT OVERLAY('foo'::text PLACING 'bar'::text FROM 2) AS o,\n",
            "    POSITION(('a'::text) IN ('ba'::text)) AS p,\n",
            "    SUBSTRING('foo'::text SIMILAR 'f'::text ESCAPE '#'::text) AS s,\n",
            "    TRIM(TRAILING FROM ' x '::text) AS t,\n",
            "    ('a'::text IS NORMALIZED) AS n,\n",
            "    \"substring\"('foo'::text, 'oo'::text) AS f;"
        )]])
    );
}
