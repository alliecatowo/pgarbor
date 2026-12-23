//! The bodies of the builtin SQL-standard functions (`prosqlbody`, PostgreSQL 18.6), as
//! `pg_get_functiondef` prints them after the header: `RETURN <expr>` or `BEGIN ATOMIC ... END`.
//! Generated from the oracle with `COPY (select p.oid, pg_get_functiondef(p.oid) from pg_proc p
//! where p.prolang = 14 and p.prosqlbody is not null order by 1) TO STDOUT WITH (FORMAT csv)`,
//! keeping the text from the `RETURN` or `BEGIN ATOMIC` line on.

use pgarbor_common::Oid;

/// (oid, body text), sorted by oid.
const SQL_BODIES: &[(Oid, &str)] = &[
    (879, "RETURN lpad($1, $2, ' '::text)\n"),
    (880, "RETURN rpad($1, $2, ' '::text)\n"),
    (1176, "RETURN (($1 + $2))::timestamp with time zone\n"),
    (1215, "BEGIN ATOMIC\n SELECT pg_description.description\n    FROM pg_description\n   WHERE ((pg_description.objoid = $1) AND (pg_description.classoid = ( SELECT pg_class.oid\n            FROM pg_class\n           WHERE ((pg_class.relname = $2) AND (pg_class.relnamespace = ('pg_catalog'::regnamespace)::oid)))) AND (pg_description.objsubid = 0));\nEND\n"),
    (1216, "BEGIN ATOMIC\n SELECT pg_description.description\n    FROM pg_description\n   WHERE ((pg_description.objoid = $1) AND (pg_description.classoid = ('pg_class'::regclass)::oid) AND (pg_description.objsubid = $2));\nEND\n"),
    (1296, "RETURN ($2 + $1)\n"),
    (1298, "RETURN ($2 + $1)\n"),
    (1305, "RETURN (($1, ($1 + $2)) OVERLAPS ($3, ($3 + $4)))\n"),
    (1306, "RETURN (($1, $2) OVERLAPS ($3, ($3 + $4)))\n"),
    (1307, "RETURN (($1, ($1 + $2)) OVERLAPS ($3, $4))\n"),
    (1309, "RETURN (($1, ($1 + $2)) OVERLAPS ($3, ($3 + $4)))\n"),
    (1310, "RETURN (($1, $2) OVERLAPS ($3, ($3 + $4)))\n"),
    (1311, "RETURN (($1, ($1 + $2)) OVERLAPS ($3, $4))\n"),
    (1348, "BEGIN ATOMIC\n SELECT pg_description.description\n    FROM pg_description\n   WHERE ((pg_description.objoid = $1) AND (pg_description.objsubid = 0));\nEND\n"),
    (1384, "RETURN date_part($1, ($2)::timestamp without time zone)\n"),
    (1386, "RETURN age((CURRENT_DATE)::timestamp with time zone, $1)\n"),
    (1426, "RETURN on_ppath($2, $1)\n"),
    (1481, "RETURN log((10)::numeric, $1)\n"),
    (1544, "RETURN polygon(12, $1)\n"),
    (1708, "RETURN round($1, 0)\n"),
    (1710, "RETURN trunc($1, 0)\n"),
    (1741, "RETURN log((10)::numeric, $1)\n"),
    (1810, "RETURN (octet_length($1) * 8)\n"),
    (1811, "RETURN (octet_length($1) * 8)\n"),
    (1812, "RETURN length($1)\n"),
    (1848, "RETURN ($2 + $1)\n"),
    (1993, "BEGIN ATOMIC\n SELECT pg_shdescription.description\n    FROM pg_shdescription\n   WHERE ((pg_shdescription.objoid = $1) AND (pg_shdescription.classoid = ( SELECT pg_class.oid\n            FROM pg_class\n           WHERE ((pg_class.relname = $2) AND (pg_class.relnamespace = ('pg_catalog'::regnamespace)::oid)))));\nEND\n"),
    (2042, "RETURN (($1, ($1 + $2)) OVERLAPS ($3, ($3 + $4)))\n"),
    (2043, "RETURN (($1, $2) OVERLAPS ($3, ($3 + $4)))\n"),
    (2044, "RETURN (($1, ($1 + $2)) OVERLAPS ($3, $4))\n"),
    (2059, "RETURN age((CURRENT_DATE)::timestamp without time zone, $1)\n"),
    (2074, "RETURN \"substring\"($1, similar_to_escape($2, $3))\n"),
    (2325, "RETURN pg_relation_size($1, 'main'::text)\n"),
    (2546, "RETURN ($2 + $1)\n"),
    (2547, "RETURN ($2 + $1)\n"),
    (2548, "RETURN ($2 + $1)\n"),
    (2549, "RETURN ($2 + $1)\n"),
    (2550, "RETURN ($2 + $1)\n"),
    (2631, "RETURN ($2 + $1)\n"),
    (2932, "RETURN xpath($1, $2, '{}'::text[])\n"),
    (3050, "RETURN xpath_exists($1, $2, '{}'::text[])\n"),
    (3935, "RETURN pg_sleep(((EXTRACT(epoch FROM (clock_timestamp() + $1)) - EXTRACT(epoch FROM clock_timestamp())))::double precision)\n"),
    (3936, "RETURN pg_sleep(((EXTRACT(epoch FROM $1) - EXTRACT(epoch FROM clock_timestamp())))::double precision)\n"),
    (5023, "RETURN ($2 + $1)\n"),
    (6183, "BEGIN ATOMIC\n SELECT tt.alias,\n     tt.description,\n     parse.token,\n     ARRAY( SELECT (m.mapdict)::regdictionary AS mapdict\n            FROM pg_ts_config_map m\n           WHERE ((m.mapcfg = (ts_debug.config)::oid) AND (m.maptokentype = parse.tokid))\n           ORDER BY m.mapseqno) AS dictionaries,\n     ( SELECT (m.mapdict)::regdictionary AS mapdict\n            FROM pg_ts_config_map m\n           WHERE ((m.mapcfg = (ts_debug.config)::oid) AND (m.maptokentype = parse.tokid))\n           ORDER BY (ts_lexize((m.mapdict)::regdictionary, parse.token) IS NULL), m.mapseqno\n          LIMIT 1) AS dictionary,\n     ( SELECT ts_lexize((m.mapdict)::regdictionary, parse.token) AS ts_lexize\n            FROM pg_ts_config_map m\n           WHERE ((m.mapcfg = (ts_debug.config)::oid) AND (m.maptokentype = parse.tokid))\n           ORDER BY (ts_lexize((m.mapdict)::regdictionary, parse.token) IS NULL), m.mapseqno\n          LIMIT 1) AS lexemes\n    FROM ts_parse(( SELECT pg_ts_config.cfgparser\n            FROM pg_ts_config\n           WHERE (pg_ts_config.oid = (ts_debug.config)::oid)), ts_debug.document) parse(tokid, token),\n     ts_token_type(( SELECT pg_ts_config.cfgparser\n            FROM pg_ts_config\n           WHERE (pg_ts_config.oid = (ts_debug.config)::oid))) tt(tokid, alias, description)\n   WHERE (tt.tokid = parse.tokid);\nEND\n"),
    (6184, "BEGIN ATOMIC\n SELECT ts_debug.alias,\n     ts_debug.description,\n     ts_debug.token,\n     ts_debug.dictionaries,\n     ts_debug.dictionary,\n     ts_debug.lexemes\n    FROM ts_debug(get_current_ts_config(), ts_debug.document) ts_debug(alias, description, token, dictionaries, dictionary, lexemes);\nEND\n"),
    (13295, "BEGIN ATOMIC\n SELECT (ss.a).n AS n\n    FROM ( SELECT information_schema._pg_expandarray(pg_index.indkey) AS a\n            FROM pg_index\n           WHERE (pg_index.indexrelid = $1)) ss\n   WHERE ((ss.a).x = $2);\nEND\n"),
    (13296, "RETURN CASE WHEN (($2).typtype = 'd'::\"char\") THEN ($2).typbasetype ELSE ($1).atttypid END\n"),
    (13297, "RETURN CASE WHEN (($2).typtype = 'd'::\"char\") THEN ($2).typtypmod ELSE ($1).atttypmod END\n"),
    (13298, "RETURN CASE WHEN (typmod = '-1'::integer) THEN NULL::integer WHEN (typid = ANY (ARRAY[(1042)::oid, (1043)::oid])) THEN (typmod - 4) WHEN (typid = ANY (ARRAY[(1560)::oid, (1562)::oid])) THEN typmod ELSE NULL::integer END\n"),
    (13299, "RETURN CASE WHEN (typid = ANY (ARRAY[(25)::oid, (1042)::oid, (1043)::oid])) THEN CASE WHEN (typmod = '-1'::integer) THEN (((2)::double precision ^ (30)::double precision))::integer ELSE (information_schema._pg_char_max_length(typid, typmod) * pg_encoding_max_length((SELECT pg_database.encoding FROM pg_database WHERE (pg_database.datname = current_database())))) END ELSE NULL::integer END\n"),
    (13301, "RETURN CASE typid WHEN 21 THEN 16 WHEN 23 THEN 32 WHEN 20 THEN 64 WHEN 1700 THEN CASE WHEN (typmod = '-1'::integer) THEN NULL::integer ELSE (((typmod - 4) >> 16) & 65535) END WHEN 700 THEN 24 WHEN 701 THEN 53 ELSE NULL::integer END\n"),
    (13302, "RETURN CASE WHEN (typid = ANY (ARRAY[(21)::oid, (23)::oid, (20)::oid, (700)::oid, (701)::oid])) THEN 2 WHEN (typid = (1700)::oid) THEN 10 ELSE NULL::integer END\n"),
    (13303, "RETURN CASE WHEN (typid = ANY (ARRAY[(21)::oid, (23)::oid, (20)::oid])) THEN 0 WHEN (typid = (1700)::oid) THEN CASE WHEN (typmod = '-1'::integer) THEN NULL::integer ELSE ((typmod - 4) & 65535) END ELSE NULL::integer END\n"),
    (13304, "RETURN CASE WHEN (typid = (1082)::oid) THEN 0 WHEN (typid = ANY (ARRAY[(1083)::oid, (1114)::oid, (1184)::oid, (1266)::oid])) THEN CASE WHEN (typmod < 0) THEN 6 ELSE typmod END WHEN (typid = (1186)::oid) THEN CASE WHEN ((typmod < 0) OR ((typmod & 65535) = 65535)) THEN 6 ELSE (typmod & 65535) END ELSE NULL::integer END\n"),
    (13305, "RETURN CASE WHEN (typid = (1186)::oid) THEN upper(SUBSTRING(format_type(typid, mod) SIMILAR 'interval[()0-9]* #\"%#\"'::text ESCAPE '#'::text)) ELSE NULL::text END\n"),
];

/// The body of a builtin SQL-standard function; `None` for the other builtins.
pub fn builtin_sql_body(oid: Oid) -> Option<&'static str> {
    SQL_BODIES.binary_search_by(|(o, _)| o.cmp(&oid)).ok().map(|i| SQL_BODIES[i].1)
}

/// `prosrc` of the builtin SQL-language functions that have no `prosqlbody` (oid, text), sorted by oid.
const SQL_SOURCES: &[(Oid, &str)] = &[
    (1285, "select pg_catalog.quote_literal($1::pg_catalog.text)"),
    (1290, "select pg_catalog.quote_nullable($1::pg_catalog.text)"),
    (2003, "select $1 operator(pg_catalog.||) $2::pg_catalog.text"),
    (2004, "select $1::pg_catalog.text operator(pg_catalog.||) $2"),
    (13294, "SELECT * FROM pg_catalog.unnest($1) WITH ORDINALITY"),
];

/// The `prosrc` text of a builtin SQL-language function without a body.
pub fn builtin_sql_source(oid: Oid) -> Option<&'static str> {
    SQL_SOURCES.binary_search_by(|(o, _)| o.cmp(&oid)).ok().map(|i| SQL_SOURCES[i].1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_bodies_are_sorted_and_found() {
        assert!(SQL_BODIES.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(SQL_SOURCES.windows(2).all(|w| w[0].0 < w[1].0));
        // age(timestamp with time zone) prints its body after the header (oracle 18.6).
        assert_eq!(builtin_sql_body(1386).map(|b| b.starts_with("RETURN age(")), Some(true));
        // quote_literal(text) has no body; its source text is kept.
        assert_eq!(builtin_sql_body(1285), None);
        assert_eq!(builtin_sql_source(1285), Some("select pg_catalog.quote_literal($1::pg_catalog.text)"));
        assert_eq!(builtin_sql_source(1574), None);
    }
}
