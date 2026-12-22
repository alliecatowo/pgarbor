//! `citext`: text compared after folding both sides to lower case.

use super::{arg, text, Output};
use crate::compare::{cmp_datums, pg_hash_bytes, pg_hash_bytes_extended};
use crate::context::TypeEnv;
use crate::datum::Datum;
use crate::text::encoding::server_bytes;
use crate::text::locale::Ctype;
use crate::{oids, TypeId};
use pgarbor_common::{PgError, Result};
use std::cmp::Ordering;

/// What decides equality and order.
/// `str_tolower` under the default collation, whose classes `ctype` are those of the database.
pub(super) fn fold(ctype: Ctype, s: &str) -> String {
    ctype.lower(s)
}

fn folded(env: &dyn TypeEnv, args: &[Datum], i: usize) -> Result<String> {
    Ok(fold(env.database_text().ctype, text(args, i)?))
}

/// `citext_cmp`: the folded strings under the input collation, which `env` carries.
pub(super) fn compare(env: &dyn TypeEnv, a: &str, b: &str) -> Result<Ordering> {
    cmp_datums(env, TypeId::of(oids::TEXT), &Datum::text(a), &Datum::text(b))
}

pub(super) fn call(env: &dyn TypeEnv, symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    let one = |d| Ok(Some(Output::Scalar(d)));
    if symbol == "citext_hash" {
        return one(Datum::Int4(pg_hash_bytes(&server_bytes(env.database_text().encoding, &folded(env, args, 0)?))? as i32));
    }
    if symbol == "citext_hash_extended" {
        let &Datum::Int8(seed) = arg(args, 1)? else {
            return Err(PgError::internal("hash seed is not int8"));
        };
        return one(Datum::Int8(pg_hash_bytes_extended(&server_bytes(env.database_text().encoding, &folded(env, args, 0)?), seed as u64)? as i64));
    }
    let (a, b) = (folded(env, args, 0)?, folded(env, args, 1)?);
    // `text_pattern_ops` order: by bytes, not by collation.
    if let Some(op) = symbol.strip_prefix("citext_pattern_") {
        let encoding = env.database_text().encoding;
        let o = server_bytes(encoding, &a).cmp(&server_bytes(encoding, &b));
        return one(match op {
            "lt" => Datum::Bool(o.is_lt()),
            "le" => Datum::Bool(o.is_le()),
            "gt" => Datum::Bool(o.is_gt()),
            "ge" => Datum::Bool(o.is_ge()),
            "cmp" => Datum::Int4(o as i32),
            _ => return Ok(None),
        });
    }
    match symbol {
        // Equality is of the folded bytes, whatever the collation.
        "citext_eq" => one(Datum::Bool(a == b)),
        "citext_ne" => one(Datum::Bool(a != b)),
        "citext_lt" => one(Datum::Bool(compare(env, &a, &b)?.is_lt())),
        "citext_le" => one(Datum::Bool(compare(env, &a, &b)?.is_le())),
        "citext_gt" => one(Datum::Bool(compare(env, &a, &b)?.is_gt())),
        "citext_ge" => one(Datum::Bool(compare(env, &a, &b)?.is_ge())),
        "citext_cmp" => one(Datum::Int4(compare(env, &a, &b)? as i32)),
        "citext_smaller" => one(arg(args, usize::from(!compare(env, &a, &b)?.is_lt()))?.clone()),
        "citext_larger" => one(arg(args, usize::from(!compare(env, &a, &b)?.is_gt()))?.clone()),
        _ => Ok(None),
    }
}
