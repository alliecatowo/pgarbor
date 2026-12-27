//! The statements that finish installing a bundled extension: functions whose bodies are SQL, and
//! the types built on them. The executor runs them after the objects of `contrib_scripts` exist, with
//! the extension's schema first in the search path and that of each required extension after it.

pub(super) static CITEXT: &[&str] = &[
    "CREATE FUNCTION regexp_match(string citext, pattern citext) RETURNS text[]
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN pg_catalog.regexp_match(string::text, pattern::text, 'i')",
    "CREATE FUNCTION regexp_match(string citext, pattern citext, flags text) RETURNS text[]
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN pg_catalog.regexp_match(string::text, pattern::text,
         CASE WHEN pg_catalog.strpos(flags, 'c') = 0 THEN flags || 'i' ELSE flags END)",
    "CREATE FUNCTION regexp_matches(string citext, pattern citext) RETURNS SETOF text[]
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT ROWS 1
     RETURN pg_catalog.regexp_matches(string::text, pattern::text, 'i')",
    "CREATE FUNCTION regexp_matches(string citext, pattern citext, flags text) RETURNS SETOF text[]
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT ROWS 10
     RETURN pg_catalog.regexp_matches(string::text, pattern::text,
         CASE WHEN pg_catalog.strpos(flags, 'c') = 0 THEN flags || 'i' ELSE flags END)",
    "CREATE FUNCTION regexp_replace(string citext, pattern citext, replacement text) RETURNS text
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN pg_catalog.regexp_replace(string::text, pattern::text, replacement, 'i')",
    "CREATE FUNCTION regexp_replace(string citext, pattern citext, replacement text, flags text) RETURNS text
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN pg_catalog.regexp_replace(string::text, pattern::text, replacement,
         CASE WHEN pg_catalog.strpos(flags, 'c') = 0 THEN flags || 'i' ELSE flags END)",
    "CREATE FUNCTION regexp_split_to_array(string citext, pattern citext) RETURNS text[]
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN pg_catalog.regexp_split_to_array(string::text, pattern::text, 'i')",
    "CREATE FUNCTION regexp_split_to_array(string citext, pattern citext, flags text) RETURNS text[]
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN pg_catalog.regexp_split_to_array(string::text, pattern::text,
         CASE WHEN pg_catalog.strpos(flags, 'c') = 0 THEN flags || 'i' ELSE flags END)",
    "CREATE FUNCTION regexp_split_to_table(string citext, pattern citext) RETURNS SETOF text
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN pg_catalog.regexp_split_to_table(string::text, pattern::text, 'i')",
    "CREATE FUNCTION regexp_split_to_table(string citext, pattern citext, flags text) RETURNS SETOF text
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN pg_catalog.regexp_split_to_table(string::text, pattern::text,
         CASE WHEN pg_catalog.strpos(flags, 'c') = 0 THEN flags || 'i' ELSE flags END)",
    "CREATE FUNCTION strpos(citext, citext) RETURNS integer
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN pg_catalog.strpos(pg_catalog.lower($1::text), pg_catalog.lower($2::text))",
    r"CREATE FUNCTION replace(citext, citext, citext) RETURNS text
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN pg_catalog.regexp_replace($1::text,
         pg_catalog.regexp_replace($2::text, '([^a-zA-Z_0-9])', '\\\1', 'g'), $3::text, 'gi')",
    r"CREATE FUNCTION split_part(citext, citext, integer) RETURNS text
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN (pg_catalog.regexp_split_to_array($1::text,
         pg_catalog.regexp_replace($2::text, '([^a-zA-Z_0-9])', '\\\1', 'g'), 'i'))[$3]",
    "CREATE FUNCTION translate(citext, citext, text) RETURNS text
     LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN pg_catalog.translate(
         pg_catalog.translate($1::text, pg_catalog.lower($2::text), $3), pg_catalog.upper($2::text), $3)",
];

pub(super) static EARTHDISTANCE: &[&str] = &[
    // The radius of the Earth in meters: every distance follows from it.
    "CREATE FUNCTION earth() RETURNS float8 LANGUAGE sql IMMUTABLE PARALLEL SAFE
     RETURN '6378168'::float8",
    "CREATE DOMAIN earth AS cube
     CONSTRAINT not_point CHECK (cube_is_point(VALUE))
     CONSTRAINT not_3d CHECK (cube_dim(VALUE) <= 3)
     CONSTRAINT on_surface CHECK (abs(cube_distance(VALUE, '(0)'::cube) / earth() - '1'::float8) < '10e-7'::float8)",
    "CREATE FUNCTION sec_to_gc(float8) RETURNS float8 LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN CASE
         WHEN $1 < '0'::float8 THEN '0'::float8
         WHEN $1 / ('2'::float8 * earth()) > '1'::float8 THEN pi() * earth()
         ELSE '2'::float8 * earth() * asin($1 / ('2'::float8 * earth()))
     END",
    "CREATE FUNCTION gc_to_sec(float8) RETURNS float8 LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN CASE
         WHEN $1 < '0'::float8 THEN '0'::float8
         WHEN $1 / earth() > pi() THEN '2'::float8 * earth()
         ELSE '2'::float8 * earth() * sin($1 / ('2'::float8 * earth()))
     END",
    "CREATE FUNCTION ll_to_earth(float8, float8) RETURNS earth LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN cube(cube(cube(earth() * cos(radians($1)) * cos(radians($2))),
                      earth() * cos(radians($1)) * sin(radians($2))),
                 earth() * sin(radians($1)))::earth",
    "CREATE FUNCTION latitude(earth) RETURNS float8 LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN CASE
         WHEN cube_ll_coord($1::cube, 3) / earth() < '-1'::float8 THEN '-90'::float8
         WHEN cube_ll_coord($1::cube, 3) / earth() > '1'::float8 THEN '90'::float8
         ELSE degrees(asin(cube_ll_coord($1::cube, 3) / earth()))
     END",
    "CREATE FUNCTION longitude(earth) RETURNS float8 LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN degrees(atan2(cube_ll_coord($1::cube, 2), cube_ll_coord($1::cube, 1)))",
    "CREATE FUNCTION earth_distance(earth, earth) RETURNS float8 LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN sec_to_gc(cube_distance($1::cube, $2::cube))",
    "CREATE FUNCTION earth_box(earth, float8) RETURNS cube LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN cube_enlarge($1::cube, gc_to_sec($2), 3)",
];

pub(super) static XML2: &[&str] = &[
    "CREATE FUNCTION xpath_list(text, text) RETURNS text LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN xpath_list($1, $2, ',')",
    "CREATE FUNCTION xpath_nodeset(text, text) RETURNS text LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN xpath_nodeset($1, $2, '', '')",
    "CREATE FUNCTION xpath_nodeset(text, text, text) RETURNS text LANGUAGE sql IMMUTABLE PARALLEL SAFE STRICT
     RETURN xpath_nodeset($1, $2, '', $3)",
];

/// The comments of intarray's install script.
pub(super) static INTARRAY: &[&str] = &[
    "COMMENT ON FUNCTION boolop(int4[], query_int) IS 'boolean operation with array'",
    "COMMENT ON FUNCTION rboolop(query_int, int4[]) IS 'boolean operation with array'",
    "COMMENT ON FUNCTION _int_contains(int4[], int4[]) IS 'contains'",
    "COMMENT ON FUNCTION _int_contained(int4[], int4[]) IS 'contained in'",
    "COMMENT ON FUNCTION _int_overlap(int4[], int4[]) IS 'overlaps'",
    "COMMENT ON FUNCTION _int_same(int4[], int4[]) IS 'same as'",
    "COMMENT ON FUNCTION _int_different(int4[], int4[]) IS 'different'",
];

pub(super) const UNACCENT: &[&str] = &[
    "CREATE TEXT SEARCH TEMPLATE unaccent (INIT = unaccent_init, LEXIZE = unaccent_lexize)",
    "CREATE TEXT SEARCH DICTIONARY unaccent (TEMPLATE = unaccent, RULES = 'unaccent')",
];

pub(super) const DICT_INT: &[&str] = &[
    "CREATE TEXT SEARCH TEMPLATE intdict_template (LEXIZE = dintdict_lexize, INIT = dintdict_init)",
    "CREATE TEXT SEARCH DICTIONARY intdict (TEMPLATE = intdict_template)",
    "COMMENT ON TEXT SEARCH DICTIONARY intdict IS 'dictionary for integers'",
];

pub(super) const DICT_XSYN: &[&str] = &[
    "CREATE TEXT SEARCH TEMPLATE xsyn_template (LEXIZE = dxsyn_lexize, INIT = dxsyn_init)",
    "CREATE TEXT SEARCH DICTIONARY xsyn (TEMPLATE = xsyn_template)",
    "COMMENT ON TEXT SEARCH DICTIONARY xsyn IS 'eXtended synonym dictionary'",
];

pub(super) const LO: &[&str] = &[
    "CREATE DOMAIN lo AS pg_catalog.oid",
    "CREATE FUNCTION lo_oid(lo) RETURNS pg_catalog.oid LANGUAGE SQL STRICT IMMUTABLE PARALLEL SAFE \
     RETURN (SELECT $1::pg_catalog.oid)",
];

pub(super) static DBLINK: &[&str] = &[
    "ALTER FUNCTION dblink_connect_u(text) SECURITY DEFINER",
    "ALTER FUNCTION dblink_connect_u(text, text) SECURITY DEFINER",
    "REVOKE ALL ON FUNCTION dblink_connect_u(text) FROM public",
    "REVOKE ALL ON FUNCTION dblink_connect_u(text, text) FROM public",
    "CREATE FOREIGN DATA WRAPPER dblink_fdw VALIDATOR dblink_fdw_validator",
];

pub(super) static PG_STAT_STATEMENTS: &[&str] = &[
    "CREATE VIEW pg_stat_statements AS SELECT * FROM pg_stat_statements(true)",
    "GRANT SELECT ON pg_stat_statements TO PUBLIC",
    "CREATE VIEW pg_stat_statements_info AS SELECT * FROM pg_stat_statements_info()",
    "GRANT SELECT ON pg_stat_statements_info TO PUBLIC",
    "REVOKE ALL ON FUNCTION pg_stat_statements_reset(oid, oid, bigint, boolean) FROM PUBLIC",
];
