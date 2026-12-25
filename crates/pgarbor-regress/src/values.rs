//! The functions over ordinary values.

use std::cmp::Ordering;

use pgarbor_common::{PgError, Result};
use pgarbor_exec::native::{NativeCall, NativeTrigger, TriggerEvent};
use pgarbor_types::composite::Record;
use pgarbor_types::geometry::{self, Geo, Point};
use pgarbor_types::text::collate::{with_collation, TextOrder};
use pgarbor_types::{Datum, TypeEnv};

/// A call the SQL declaration cannot make with these values: a declaration with other types.
fn wrong_argument() -> PgError {
    PgError::internal("regress: the function was declared with other argument types than it takes")
}

pub(crate) fn arg<'a>(call: &'a NativeCall, i: usize) -> Result<&'a Datum> {
    call.args.get(i).ok_or_else(wrong_argument)
}

pub(crate) fn text<'a>(call: &'a NativeCall, i: usize) -> Result<&'a str> {
    arg(call, i)?.as_str().ok_or_else(wrong_argument)
}

pub(crate) fn int4(call: &NativeCall, i: usize) -> Result<i32> {
    match arg(call, i)? {
        Datum::Int4(v) => Ok(*v),
        _ => Err(wrong_argument()),
    }
}

pub(crate) fn boolean(call: &NativeCall, i: usize) -> Result<bool> {
    match arg(call, i)? {
        Datum::Bool(v) => Ok(*v),
        _ => Err(wrong_argument()),
    }
}

fn oid(call: &NativeCall, i: usize) -> Result<u32> {
    match arg(call, i)? {
        Datum::Oid(v) => Ok(*v),
        _ => Err(wrong_argument()),
    }
}

/// The bytes of a `bytea` or `text` argument.
pub(crate) fn bytes<'a>(call: &'a NativeCall, i: usize) -> Result<&'a [u8]> {
    match arg(call, i)? {
        Datum::Bytea(b) => Ok(b),
        Datum::Text(s) => Ok(s.as_bytes()),
        _ => Err(wrong_argument()),
    }
}

fn geo<'a>(call: &'a NativeCall, i: usize) -> Result<&'a Geo> {
    match arg(call, i)? {
        Datum::Geo(g) => Ok(g),
        _ => Err(wrong_argument()),
    }
}

/// The point where the first pair of segments of two paths cross.
pub(crate) fn interpt_pp(call: &mut NativeCall) -> Result<Datum> {
    let (Geo::Path { points: first, .. }, Geo::Path { points: second, .. }) = (geo(call, 0)?, geo(call, 1)?) else {
        return Err(wrong_argument());
    };
    for a in first.windows(2) {
        call.cx.check_interrupts()?;
        for b in second.windows(2) {
            if let Some(point) = geometry::seg_intersection([a[0], a[1]], [b[0], b[1]])? {
                return Ok(Datum::Geo(Box::new(Geo::Point(point))));
            }
        }
    }
    Ok(Datum::Null)
}

/// Whether the row's attribute `salary` is over 699.
pub(crate) fn overpaid(call: &mut NativeCall) -> Result<Datum> {
    let Datum::Record(row) = arg(call, 0)? else {
        return if arg(call, 0)?.is_null() { Ok(Datum::Null) } else { Err(wrong_argument()) };
    };
    let of = call.arg_types.first().ok_or_else(wrong_argument)?.oid;
    let fields = call.cx.se.env.composite_fields(of);
    let salary = fields.as_deref().and_then(|f| f.iter().position(|f| f.name == "salary" && !f.dropped));
    let Some(at) = salary else {
        return Err(PgError::internal("attribute \"salary\" does not exist"));
    };
    Ok(match row.get(at) {
        Some(Datum::Int4(v)) => Datum::Bool(*v > 699),
        Some(Datum::Null) | None => Datum::Null,
        Some(_) => return Err(wrong_argument()),
    })
}

/// `widget` is a centre and a radius, the values of a `circle`.
pub(crate) fn pt_in_widget(call: &mut NativeCall) -> Result<Datum> {
    let (Geo::Point(point), Geo::Circle { center, radius }) = (geo(call, 0)?, geo(call, 1)?) else {
        return Err(wrong_argument());
    };
    let (point, center): (Point, Point) = (*point, *center);
    Ok(Datum::Bool(geometry::distance(point, center)? < *radius))
}

/// The bytes of a `name`, backwards.
pub(crate) fn reverse_name(call: &mut NativeCall) -> Result<Datum> {
    // NAMEDATALEN - 1
    let mut bytes: Vec<u8> = text(call, 0)?.bytes().take(63).collect();
    bytes.reverse();
    String::from_utf8(bytes).map(Datum::Text).map_err(|e| {
        pgarbor_types::text::encoding::invalid_character(pgarbor_types::text::encoding::UTF8, e.as_bytes())
    })
}

/// The row the event is about: the old one, and the inserted one for an INSERT.
pub(crate) fn trigger_return_old(data: &NativeTrigger) -> Result<Option<Vec<Datum>>> {
    let row = if data.event == TriggerEvent::Insert { data.new } else { data.old };
    Ok(row.map(<[Datum]>::to_vec))
}

pub(crate) fn binary_coercible(call: &mut NativeCall) -> Result<Datum> {
    let (source, target) = (oid(call, 0)?, oid(call, 1)?);
    Ok(Datum::Bool(pgarbor_types::cast::lookup::is_binary_coercible(&call.cx.se.env, source, target)?))
}

/// PG `IsCatalogTextUniqueIndexOid`: the unique indexes on a catalog's text columns.
pub(crate) fn is_catalog_text_unique_index_oid(call: &mut NativeCall) -> Result<Datum> {
    Ok(Datum::Bool(matches!(oid(call, 0)?, 6246 | 6002 | 3597 | 3593)))
}

/// PG `canonicalize_path` for a Unix path: no doubled or trailing slashes, `.` and `..` resolved as far
/// as the text allows.
fn canonical(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            ".." if absolute => {}
            other => parts.push(other),
        }
    }
    match (absolute, parts.join("/")) {
        (true, rest) => format!("/{rest}"),
        (false, rest) if rest.is_empty() => ".".to_string(),
        (false, rest) => rest,
    }
}

pub(crate) fn test_canonicalize_path(call: &mut NativeCall) -> Result<Datum> {
    Ok(Datum::Text(canonical(text(call, 0)?)))
}

/// The server process's environment, one `name=value` per element.
pub(crate) fn get_environ(_call: &mut NativeCall) -> Result<Datum> {
    let all: Vec<String> =
        std::env::vars_os().map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy())).collect();
    Ok(pgarbor_catalog::vrel::rowbuild::d::text_array(&all))
}

/// PostgreSQL checks its own atomics. PGArbor's are Rust's, so those are checked: a flag, the two
/// widths of counter with their wrapping, compare and exchange, and a lock.
pub(crate) fn test_atomic_ops(_call: &mut NativeCall) -> Result<Datum> {
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};
    let flag = AtomicBool::new(false);
    let small = AtomicU32::new(u32::MAX);
    let large = AtomicU64::new(u64::MAX);
    let lock = std::sync::Mutex::new(());
    let held = lock.try_lock();
    let ok = !flag.swap(true, SeqCst)
        && flag.swap(true, SeqCst)
        && small.fetch_add(3, SeqCst) == u32::MAX
        && small.fetch_sub(1, SeqCst) == 2
        && small.compare_exchange(1, 7, SeqCst, SeqCst) == Ok(1)
        && small.compare_exchange(1, 8, SeqCst, SeqCst) == Err(7)
        && small.fetch_or(8, SeqCst) == 7
        && small.fetch_and(3, SeqCst) == 15
        && large.fetch_add(3, SeqCst) == u64::MAX
        && large.fetch_sub(1, SeqCst) == 2
        && large.compare_exchange(1, 7, SeqCst, SeqCst) == Ok(1)
        && large.swap(0, SeqCst) == 7
        && held.is_ok()
        && lock.try_lock().is_err();
    if !ok {
        return Err(PgError::internal("atomic operations gave wrong results"));
    }
    Ok(Datum::Bool(true))
}

pub(crate) fn test_fdw_handler(_call: &mut NativeCall) -> Result<Datum> {
    Err(PgError::internal("test_fdw_handler is not implemented"))
}

pub(crate) fn nothing(_call: &mut NativeCall) -> Result<Datum> {
    Ok(Datum::Null)
}

pub(crate) fn test_pglz_compress(call: &mut NativeCall) -> Result<Datum> {
    Ok(pgarbor_types::varlena::pglz_compress(bytes(call, 0)?, true).map_or(Datum::Null, Datum::Bytea))
}

pub(crate) fn test_pglz_decompress(call: &mut NativeCall) -> Result<Datum> {
    let Ok(size) = usize::try_from(int4(call, 1)?) else {
        return Err(PgError::internal("rawsize must not be negative"));
    };
    let complete = boolean(call, 2)?;
    pgarbor_types::varlena::pglz_decompress(bytes(call, 0)?, size, complete)
        .map(Datum::Bytea)
        .ok_or_else(|| PgError::internal("pglz_decompress failed"))
}

/// The record a function with two OUT arguments returns.
pub(crate) fn pair(first: Datum, second: Datum) -> Datum {
    Datum::Record(Record::from(vec![first, second]))
}

#[cfg(test)]
mod tests {
    #[test]
    fn paths_are_canonical_as_the_reference_writes_them() {
        for (path, out) in [("/", "/"), ("/./../abc/def", "/abc/def"), ("/abc/def/../../../..", "/"), ("./abc/..", "."), ("abc/../..", "..")] {
            assert_eq!(super::canonical(path), out, "{path}");
        }
    }
}

/// PG `test_pg_locale_apis`: the comparisons and case mappings of one collation agree with each other.
pub(crate) fn test_pg_locale_apis(call: &mut NativeCall) -> Result<Datum> {
    let Datum::Oid(oid) = *arg(call, 0)? else {
        return Err(wrong_argument());
    };
    let env = &call.cx.se.env;
    let failed = |what: &str| Err(PgError::internal(format!("{what} of the collation is wrong")));
    with_collation(env, oid, |env| {
        let order = env.text_order();
        let code_points = !matches!(order, TextOrder::Icu(_));
        let less = |a, b| order.compare(a, b).map(Ordering::is_lt);
        if !order.compare("abc", "abc")?.is_eq() || !order.compare("", "")?.is_eq() {
            return failed("equality");
        }
        if code_points && !(less("abc", "abd")? && !less("abd", "abc")? && less("ab", "abc")?) {
            return failed("order");
        }
        let (lower, upper, title) = match env.open_collation(oid)? {
            Some(c) => (c.lower("AbC")?, c.upper("AbC")?, c.initcap("hello-world")?),
            None => {
                let ctype = env.collation_ctype(oid);
                (ctype.lower("AbC"), ctype.upper("AbC"), ctype.initcap("hello-world"))
            }
        };
        if lower != "abc" || upper != "ABC" || title.len() != 11 {
            return failed("case mapping");
        }
        Ok(Datum::Null)
    })
}
