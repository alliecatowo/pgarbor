//! The C functions of the bundled extensions (PostgreSQL's `contrib` modules), looked up by the
//! symbol their `pg_proc.prosrc` names. A symbol not listed here is not implemented.
//!
//! The values of an extension's base type are held as text ([`Datum::Text`]) in the canonical form
//! its output function prints, so equal texts are equal values.

pub mod bloom;
pub mod btree_gist;
pub mod citext;
pub mod cube;
mod daitch_mokotoff_table;
mod dmetaphone;
pub mod earthdistance;
pub mod fuzzystrmatch;
pub mod hstore;
pub mod intagg;
pub mod intarray;
pub mod isn;
pub mod ltree;
pub mod pg_jsonschema;
pub mod pgcrypto;
pub mod pg_trgm;
pub mod seg;
pub mod supabase;
pub mod uuid_ossp;
pub mod vector;
pub mod xml2;

use crate::text::locale::Ctype;
use crate::array::Array;
use crate::context::{IoConfig, TypeEnv};
use crate::datum::Datum;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::cmp::Ordering;

const LEASE: &str = "CAT-EXT-05";

/// What an extension function returns.
pub enum Output {
    Scalar(Datum),
    Set(Vec<Datum>),
}

/// What an extension function can see of the session.
pub struct Session<'a> {
    pub env: &'a dyn TypeEnv,
    pub io: &'a IoConfig,
    /// The value of a setting, if it is set.
    pub setting: &'a dyn Fn(&str) -> Option<String>,
    /// Changes a setting for the session.
    pub set_setting: &'a dyn Fn(&str, &str) -> Result<()>,
    pub notice: &'a dyn Fn(PgError),
    /// Fails when the statement is to stop: for functions that loop as often as their argument says.
    pub check_interrupts: &'a dyn Fn() -> Result<()>,
}

/// The I/O functions of the extension types whose values are canonical text.
const IO_SYMBOLS: &[&str] = &[
    "_intbig_in", "_intbig_out",
    "bqarr_in", "bqarr_out",
    "cube_in", "cube_out", "cube_recv", "cube_send",
    "ean13_in", "ean13_out",
    "gbtreekey_in", "gbtreekey_out",
    "ghstore_in", "ghstore_out",
    "gtrgm_in", "gtrgm_out",
    "halfvec_in", "halfvec_out", "halfvec_recv", "halfvec_send",
    "hstore_in", "hstore_out", "hstore_recv", "hstore_send",
    "isbn13_in", "isbn13_out", "isbn_in", "isbn_out",
    "ismn13_in", "ismn13_out", "ismn_in", "ismn_out",
    "isn_out",
    "issn13_in", "issn13_out", "issn_in", "issn_out",
    "lquery_in", "lquery_out", "lquery_recv", "lquery_send",
    "ltree_gist_in", "ltree_gist_out",
    "ltree_in", "ltree_out", "ltree_recv", "ltree_send",
    "ltxtq_in", "ltxtq_out", "ltxtq_recv", "ltxtq_send",
    "seg_in", "seg_out",
    "sparsevec_in", "sparsevec_out", "sparsevec_recv", "sparsevec_send",
    "upc_in", "upc_out",
    "vector_in", "vector_out", "vector_recv", "vector_send",
];

/// The `TypeInfo` I/O name of an extension type's I/O symbol.
pub fn io_name(symbol: &str) -> Option<&'static str> {
    IO_SYMBOLS.iter().copied().find(|n| *n == symbol)
}

/// The value written as `s` for the type named `type_name` whose input function is `symbol`.
pub fn input(symbol: &str, type_name: &str, s: &str) -> Result<Datum> {
    Ok(Datum::Text(match symbol {
        "bqarr_in" => intarray::QueryInt::parse(s)?.to_text(),
        "cube_in" => cube::Cube::parse(s)?.to_text(1)?,
        "halfvec_in" => vector::Halfvec::parse(s)?.to_text(),
        "hstore_in" => hstore::Hstore::parse(s)?.to_text(),
        "ltree_in" => ltree::parse_ltree(s)?,
        "lquery_in" => ltree::Lquery::parse(s)?.to_text(),
        "ltxtq_in" => ltree::Ltxtquery::parse(s)?.to_text(),
        "seg_in" => seg::Seg::parse(s)?.encode(),
        "sparsevec_in" => vector::Sparsevec::parse(s)?.to_text(),
        "vector_in" => vector::Vector::parse(s)?.to_text(),
        "ean13_in" | "isbn13_in" | "ismn13_in" | "issn13_in" | "isbn_in" | "ismn_in" | "issn_in" | "upc_in" => {
            isn::encode(isn::parse(symbol, s, false)?)
        }
        // Index key types: no values outside an index.
        _ => {
            return Err(PgError::new(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot accept a value of type {type_name}"),
            ))
        }
    }))
}

/// The text form of the canonical text `value`.
pub fn output(symbol: &str, value: &str, io: &IoConfig) -> Result<String> {
    if symbol == "cube_in" && io.extra_float_digits < 1 {
        return cube::Cube::parse(value)?.to_text(io.extra_float_digits);
    }
    if symbol == "seg_in" {
        return Ok(seg::Seg::decode(value)?.show());
    }
    if matches!(symbol, "ean13_in" | "isbn13_in" | "ismn13_in" | "issn13_in" | "isbn_in" | "ismn_in" | "issn_in" | "upc_in" | "isn_in") {
        return isn::format_for_input(symbol, value);
    }
    Ok(value.to_string())
}

/// The value in `buf`, the binary format of the type whose input function is `symbol`.
pub fn recv(symbol: &str, type_name: &str, buf: &[u8]) -> Result<Datum> {
    match symbol {
        "cube_in" => Ok(Datum::Text(cube::Cube::receive(buf)?.to_text(1)?)),
        "halfvec_in" => Ok(Datum::Text(vector::Halfvec::receive(buf)?.to_text())),
        "hstore_in" => Ok(Datum::Text(hstore::Hstore::receive(buf)?.to_text())),
        "sparsevec_in" => Ok(Datum::Text(vector::Sparsevec::receive(buf)?.to_text())),
        "vector_in" => Ok(Datum::Text(vector::Vector::receive(buf)?.to_text())),
        "ltree_in" | "lquery_in" | "ltxtq_in" => {
            let kind = match symbol {
                "ltree_in" => "ltree",
                "lquery_in" => "lquery",
                _ => "ltxtquery",
            };
            let (version, text) = buf.split_first().ok_or_else(|| {
                PgError::new(SqlState(*b"08P01"), "no data left in message")
            })?;
            if *version != 1 {
                return Err(PgError::internal(format!("unsupported {kind} version number {version}")));
            }
            input(symbol, type_name, &crate::text::io::text_from_wire(text)?)
        }
        _ => Err(PgError::unimplemented(LEASE, format!("binary format of type {type_name}"))),
    }
}

/// The binary format of the canonical text `value`.
pub fn send(symbol: &str, type_name: &str, value: &str) -> Result<Vec<u8>> {
    match symbol {
        "cube_in" => Ok(cube::Cube::parse(value)?.send()),
        "halfvec_in" => Ok(vector::Halfvec::parse(value)?.send()),
        "hstore_in" => Ok(hstore::Hstore::parse(value)?.send()),
        "sparsevec_in" => Ok(vector::Sparsevec::parse(value)?.send()),
        "vector_in" => Ok(vector::Vector::parse(value)?.send()),
        "ltree_in" | "lquery_in" | "ltxtq_in" => Ok([&[1u8], value.as_bytes()].concat()),
        _ => Err(PgError::unimplemented(LEASE, format!("binary format of type {type_name}"))),
    }
}

/// How the values of an extension type compare: the comparison function of its default btree
/// operator class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    Citext,
    Cube,
    Halfvec,
    Hstore,
    Isn,
    Ltree,
    Seg,
    Sparsevec,
    Vector,
}

impl Order {
    /// The order that the C comparison function `symbol` defines.
    pub fn from_symbol(symbol: &str) -> Option<Order> {
        Some(match symbol {
            "citext_cmp" => Order::Citext,
            "cube_cmp" => Order::Cube,
            "halfvec_cmp" => Order::Halfvec,
            "hstore_cmp" => Order::Hstore,
            "isn_cmp" => Order::Isn,
            "ltree_cmp" => Order::Ltree,
            "seg_cmp" => Order::Seg,
            "sparsevec_cmp" => Order::Sparsevec,
            "vector_cmp" => Order::Vector,
            _ => return None,
        })
    }

    /// citext orders by the collation `env` carries.
    pub fn compare(self, env: &dyn TypeEnv, a: &str, b: &str) -> Result<Ordering> {
        Ok(match self {
            Order::Citext => {
                let ctype = env.database_text().ctype;
                citext::compare(env, &citext::fold(ctype, a), &citext::fold(ctype, b))?
            }
            Order::Cube => cube::Cube::parse(a)?.compare(&cube::Cube::parse(b)?),
            Order::Halfvec => vector::Halfvec::parse(a)?.compare(&vector::Halfvec::parse(b)?),
            Order::Hstore => hstore::Hstore::parse(a)?.sort_key().cmp(&hstore::Hstore::parse(b)?.sort_key()),
            Order::Isn => isn::decode(a)?.cmp(&isn::decode(b)?),
            Order::Ltree => ltree::compare(a, b),
            Order::Seg => seg::Seg::decode(a)?.compare(&seg::Seg::decode(b)?),
            Order::Sparsevec => vector::Sparsevec::parse(a)?.compare(&vector::Sparsevec::parse(b)?),
            Order::Vector => vector::Vector::parse(a)?.compare(&vector::Vector::parse(b)?),
        })
    }

    /// [`Self::compare`] where only equality matters. The `=` of citext looks at the folded bytes alone,
    /// while its order can call different ones equal under a nondeterministic collation.
    pub fn compare_equality(self, env: &dyn TypeEnv, a: &str, b: &str) -> Result<Ordering> {
        match self {
            Order::Citext => {
                let ctype = env.database_text().ctype;
                Ok(citext::fold(ctype, a).cmp(&citext::fold(ctype, b)))
            }
            _ => self.compare(env, a, b),
        }
    }

    /// Whether [`Self::key`] sorts as [`Self::compare`] does. The order of cubes with different numbers of
    /// dimensions is not transitive, so no key can express it.
    pub fn has_sort_key(self) -> bool {
        !matches!(self, Order::Cube | Order::Seg | Order::Sparsevec)
    }

    /// Bytes that are equal exactly for equal values (see [`Self::has_sort_key`]). For citext they do
    /// not depend on the collation, so `keycodec` puts its sort key in front of them.
    pub fn key(self, ctype: Ctype, value: &str) -> Result<Vec<u8>> {
        Ok(match self {
            Order::Citext => citext::fold(ctype, value).into_bytes(),
            Order::Cube => cube::Cube::parse(value)?.equality_key(),
            Order::Halfvec => vector::Halfvec::parse(value)?.sort_key(),
            Order::Hstore => hstore::Hstore::parse(value)?.sort_key(),
            Order::Isn => isn::decode(value)?.to_be_bytes().to_vec(),
            Order::Ltree => ltree::sort_key(value),
            // Equal segments differ at most in the sign of a zero.
            Order::Seg => value.replace("80000000", "00000000").into_bytes(),
            Order::Sparsevec => vector::Sparsevec::parse(value)?.to_text().into_bytes(),
            Order::Vector => vector::Vector::parse(value)?.sort_key(),
        })
    }
}

/// An I/O function called by name.
fn call_io(session: &Session, symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    let Some((base, which)) = symbol.rsplit_once('_').filter(|_| io_name(symbol).is_some()) else { return Ok(None) };
    let of_input = format!("{base}_in");
    match which {
        "in" => {
            if matches!(symbol, "ean13_in" | "isbn13_in" | "ismn13_in" | "issn13_in" | "isbn_in" | "ismn_in" | "issn_in" | "upc_in") {
                let weak = (session.setting)("isn.weak")
                    .is_some_and(|v| v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true"));
                return scalar(Datum::Text(isn::encode(isn::parse(symbol, text(args, 0)?, weak)?)));
            }
            scalar(input(symbol, base, text(args, 0)?)?)
        }
        "out" => scalar(Datum::Text(output(&of_input, text(args, 0)?, session.io)?)),
        "send" => scalar(Datum::Bytea(send(&of_input, base, text(args, 0)?)?)),
        _ => Ok(None),
    }
}

/// Run the extension function `symbol`; strictness is the caller's.
pub fn call(session: &Session, symbol: &str, args: &[Datum]) -> Result<Output> {
    if let Some(out) = call_io(session, symbol, args)? {
        return Ok(out);
    }
    if let Some(out) = bloom::call(symbol, args)? {
        return Ok(out);
    }
    if let Some(out) = intagg::call(symbol, args)? {
        return Ok(out);
    }
    if let Some(out) = seg::call(symbol, args)? {
        return Ok(out);
    }
    if let Some(out) = isn::call(session, symbol, args)? {
        return Ok(out);
    }
    if let Some(out) = fuzzystrmatch::call(symbol, args)? {
        return Ok(out);
    }
    if let Some(out) = vector::call(symbol, args)? {
        return Ok(out);
    }
    if let Some(out) = supabase::call(session, symbol, args)? {
        return Ok(out);
    }
    if let Some(out) = pg_jsonschema::call(session, symbol, args)? {
        return Ok(out);
    }
    let found = match symbol.split_once('_') {
        Some(("hstore", _)) => hstore::call(session.env.database_text().encoding, symbol, args)?,
        Some(("citext", _)) => citext::call(session.env, symbol, args)?,
        Some(("cube", _)) | Some(("distance", _)) => cube::call(symbol, args)?,
        _ if symbol == "geo_distance" => earthdistance::call(args)?,
        Some(("pg" | "pgp", _)) => pgcrypto::call(session, symbol, args)?,
        Some(("uuid", _)) => uuid_ossp::call(session.env.database_text().encoding, symbol, args)?,
        _ => None,
    };
    let found = match found {
        Some(out) => Some(out),
        None => match intarray::call(symbol, args)? {
            Some(out) => Some(out),
            None => match ltree::call(session.env.database_text().encoding, symbol, args)? {
            Some(out) => Some(out),
            None => match pg_trgm::call(session, symbol, args)? {
                Some(out) => Some(out),
                None => match btree_gist::call(session.env, symbol, args)? {
                    Some(out) => Some(out),
                    None => xml2::call(session, symbol, args)?,
                },
            },
        },
        },
    };
    found.ok_or_else(|| PgError::unimplemented(LEASE, format!("extension function \"{symbol}\"")))
}

/// Fill `buf` with random bytes from the operating system.
fn random(buf: &mut [u8]) -> Result<()> {
    getrandom::fill(buf).map_err(|_| PgError::new(SqlState(*b"39000"), "could not generate a random number"))
}

fn arg(args: &[Datum], i: usize) -> Result<&Datum> {
    args.get(i).ok_or_else(|| PgError::internal("extension function called with too few arguments"))
}

fn text(args: &[Datum], i: usize) -> Result<&str> {
    arg(args, i)?.as_str().ok_or_else(|| PgError::internal("extension function argument is not text"))
}

fn int4(args: &[Datum], i: usize) -> Result<i32> {
    match arg(args, i)? {
        Datum::Int4(n) => Ok(*n),
        _ => Err(PgError::internal("extension function argument is not an integer")),
    }
}

fn float8(args: &[Datum], i: usize) -> Result<f64> {
    match arg(args, i)? {
        Datum::Float8(n) => Ok(*n),
        _ => Err(PgError::internal("extension function argument is not a double precision number")),
    }
}

fn array(args: &[Datum], i: usize) -> Result<&Array> {
    arg(args, i)?.as_array().ok_or_else(|| PgError::internal("extension function argument is not an array"))
}

fn array_of(elem: Oid, items: Vec<Datum>) -> Datum {
    Datum::Array(Box::new(Array::from_vec(elem, items)))
}

fn scalar(value: Datum) -> Result<Option<Output>> {
    Ok(Some(Output::Scalar(value)))
}

fn boolean(value: bool) -> Result<Option<Output>> {
    scalar(Datum::Bool(value))
}

/// The result of comparison function `suffix` (`eq`, `ne`, `lt`, `le`, `gt`, `ge` or `cmp`).
fn comparison(suffix: &str, o: Ordering) -> Option<Output> {
    Some(Output::Scalar(match suffix {
        "eq" => Datum::Bool(o.is_eq()),
        "ne" => Datum::Bool(o.is_ne()),
        "lt" => Datum::Bool(o.is_lt()),
        "le" => Datum::Bool(o.is_le()),
        "gt" => Datum::Bool(o.is_gt()),
        "ge" => Datum::Bool(o.is_ge()),
        "cmp" => Datum::Int4(o as i32),
        _ => return None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_subvector_computes_end_before_clamping() {
        let v = vector::Vector::parse("[1,2,3,4]").unwrap().to_text();
        let sub = |start: i32, count: i32| {
            vector::call("subvector", &[Datum::Text(v.clone()), Datum::Int4(start), Datum::Int4(count)])
        };
        let out = sub(0, 3).unwrap();
        assert!(matches!(out, Some(Output::Scalar(Datum::Text(s))) if s == "[1,2]"));
        assert!(sub(-5, 3).is_err());
        assert!(sub(0, 1).is_err());
        let out = sub(2, 10).unwrap();
        assert!(matches!(out, Some(Output::Scalar(Datum::Text(s))) if s == "[2,3,4]"));
        let out = sub(1, i32::MAX).unwrap();
        assert!(matches!(out, Some(Output::Scalar(Datum::Text(s))) if s == "[1,2,3,4]"));
        assert!(sub(i32::MIN, 5).is_err());
    }
}
