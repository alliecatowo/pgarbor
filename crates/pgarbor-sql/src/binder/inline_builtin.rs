//! The bodies of PostgreSQL's built-in functions that are written in SQL. They run natively here; the planner puts the
//! bodies in place of the calls as PostgreSQL does, which shows in plans and decides what an index matches.
use pgarbor_catalog::model::{ArgMode, FuncArg, FuncKind, FuncVolatility, Function};
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::Oid;
use pgarbor_types::catalog_data::{builtin_proc, Volatility};

/// By OID. Those that read a table are missing: such a body never takes the place of a call.
const BODIES: &[(Oid, &str)] = &[
    // lpad(text, integer)
    (879, "select pg_catalog.lpad($1, $2, ' '::pg_catalog.text)"),
    // rpad(text, integer)
    (880, "select pg_catalog.rpad($1, $2, ' '::pg_catalog.text)"),
    // timestamptz(date, time without time zone)
    (1176, "select ($1 operator(pg_catalog.+) $2)::timestamptz"),
    // quote_literal(anyelement)
    (1285, "select pg_catalog.quote_literal($1::pg_catalog.text)"),
    // quote_nullable(anyelement)
    (1290, "select pg_catalog.quote_nullable($1::pg_catalog.text)"),
    // timedate_pl(time without time zone, date)
    (1296, "select $2 operator(pg_catalog.+) $1"),
    // timetzdate_pl(time with time zone, date)
    (1298, "select $2 operator(pg_catalog.+) $1"),
    // overlaps(timestamp with time zone, interval, timestamp with time zone, interval)
    (1305, "select ($1, $1 operator(pg_catalog.+) $2) overlaps ($3, $3 operator(pg_catalog.+) $4)"),
    // overlaps(timestamp with time zone, timestamp with time zone, timestamp with time zone, interval)
    (1306, "select ($1, $2) overlaps ($3, $3 operator(pg_catalog.+) $4)"),
    // overlaps(timestamp with time zone, interval, timestamp with time zone, timestamp with time zone)
    (1307, "select ($1, $1 operator(pg_catalog.+) $2) overlaps ($3, $4)"),
    // overlaps(time without time zone, interval, time without time zone, interval)
    (1309, "select ($1, $1 operator(pg_catalog.+) $2) overlaps ($3, $3 operator(pg_catalog.+) $4)"),
    // overlaps(time without time zone, time without time zone, time without time zone, interval)
    (1310, "select ($1, $2) overlaps ($3, $3 operator(pg_catalog.+) $4)"),
    // overlaps(time without time zone, interval, time without time zone, time without time zone)
    (1311, "select ($1, $1 operator(pg_catalog.+) $2) overlaps ($3, $4)"),
    // date_part(text, date)
    (1384, "select pg_catalog.date_part($1, $2::timestamp)"),
    // age(timestamp with time zone)
    (1386, "select pg_catalog.age(current_date::timestamptz, $1)"),
    // path_contain_pt(path, point)
    (1426, "select pg_catalog.on_ppath($2, $1)"),
    // log10(numeric)
    (1481, "select pg_catalog.log(10::numeric, $1)"),
    // polygon(circle)
    (1544, "select pg_catalog.polygon(12, $1)"),
    // round(numeric)
    (1708, "select pg_catalog.round($1, 0)"),
    // trunc(numeric)
    (1710, "select pg_catalog.trunc($1, 0)"),
    // log(numeric)
    (1741, "select pg_catalog.log(10::numeric, $1)"),
    // bit_length(bytea)
    (1810, "select pg_catalog.octet_length($1) operator(pg_catalog.*) 8"),
    // bit_length(text)
    (1811, "select pg_catalog.octet_length($1) operator(pg_catalog.*) 8"),
    // bit_length(bit)
    (1812, "select pg_catalog.length($1)"),
    // interval_pl_time(interval, time without time zone)
    (1848, "select $2 operator(pg_catalog.+) $1"),
    // textanycat(text, anynonarray)
    (2003, "select $1 operator(pg_catalog.||) $2::pg_catalog.text"),
    // anytextcat(anynonarray, text)
    (2004, "select $1::pg_catalog.text operator(pg_catalog.||) $2"),
    // overlaps(timestamp without time zone, interval, timestamp without time zone, interval)
    (2042, "select ($1, $1 operator(pg_catalog.+) $2) overlaps ($3, $3 operator(pg_catalog.+) $4)"),
    // overlaps(timestamp without time zone, timestamp without time zone, timestamp without time zone, interval)
    (2043, "select ($1, $2) overlaps ($3, $3 operator(pg_catalog.+) $4)"),
    // overlaps(timestamp without time zone, interval, timestamp without time zone, timestamp without time zone)
    (2044, "select ($1, $1 operator(pg_catalog.+) $2) overlaps ($3, $4)"),
    // age(timestamp without time zone)
    (2059, "select pg_catalog.age(current_date::timestamp, $1)"),
    // substring(text, text, text)
    (2074, r#"select pg_catalog."substring"($1, pg_catalog.similar_to_escape($2, $3))"#),
    // pg_relation_size(regclass)
    (2325, "select pg_catalog.pg_relation_size($1, 'main'::pg_catalog.text)"),
    // interval_pl_date(interval, date)
    (2546, "select $2 operator(pg_catalog.+) $1"),
    // interval_pl_timetz(interval, time with time zone)
    (2547, "select $2 operator(pg_catalog.+) $1"),
    // interval_pl_timestamp(interval, timestamp without time zone)
    (2548, "select $2 operator(pg_catalog.+) $1"),
    // interval_pl_timestamptz(interval, timestamp with time zone)
    (2549, "select $2 operator(pg_catalog.+) $1"),
    // integer_pl_date(integer, date)
    (2550, "select $2 operator(pg_catalog.+) $1"),
    // int8pl_inet(bigint, inet)
    (2631, "select $2 operator(pg_catalog.+) $1"),
    // xpath(text, xml)
    (2932, "select pg_catalog.xpath($1, $2, '{}'::pg_catalog.text[])"),
    // xpath_exists(text, xml)
    (3050, "select pg_catalog.xpath_exists($1, $2, '{}'::pg_catalog.text[])"),
    // pg_sleep_for(interval)
    (3935, "select pg_catalog.pg_sleep((extract(epoch from pg_catalog.clock_timestamp() operator(pg_catalog.+) $1) operator(pg_catalog.-) extract(epoch from pg_catalog.clock_timestamp()))::float8)"),
    // pg_sleep_until(timestamp with time zone)
    (3936, "select pg_catalog.pg_sleep((extract(epoch from $1) operator(pg_catalog.-) extract(epoch from pg_catalog.clock_timestamp()))::float8)"),
    // numeric_pl_pg_lsn(numeric, pg_lsn)
    (5023, "select $2 operator(pg_catalog.+) $1"),
];

pub fn is_builtin_with_body(oid: Oid) -> bool {
    BODIES.binary_search_by_key(&oid, |b| b.0).is_ok()
}

/// The built-in function `oid` as one written in SQL, if PostgreSQL has it as one that can be inlined.
pub fn builtin_with_body(env: &CatalogEnv, oid: Oid) -> Option<Function> {
    let (_, body) = BODIES.get(BODIES.binary_search_by_key(&oid, |b| b.0).ok()?)?;
    let p = builtin_proc(oid)?;
    let arg = |ty: &Oid| FuncArg { name: String::new(), type_oid: *ty, mode: ArgMode::In, default: None };
    Some(Function {
        probin: None,
        oid,
        name: p.name.to_string(),
        namespace: p.namespace,
        owner: pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER,
        kind: FuncKind::Function,
        language: super::inline::LANG_SQL,
        args: p.arg_types.iter().map(arg).collect(),
        ret: p.ret,
        retset: false,
        volatility: match p.volatility {
            Volatility::Immutable => FuncVolatility::Immutable,
            Volatility::Stable => FuncVolatility::Stable,
            Volatility::Volatile => FuncVolatility::Volatile,
        },
        strict: p.strict,
        security_definer: false,
        leakproof: false,
        parallel: b's',
        cost: 1.0,
        rows: 0.0,
        support: 0,
        body: body.to_string(),
        sql_body: None,
        extensions: Vec::new(),
        config: Vec::new(),
        acl: env.snapshot().builtin_routine_acl(oid),
        depends_on: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_are_sorted_and_name_functions() {
        assert!(BODIES.windows(2).all(|w| w[0].0 < w[1].0));
        assert!(BODIES.iter().all(|(oid, _)| builtin_proc(*oid).is_some() && is_builtin_with_body(*oid)));
    }
}
