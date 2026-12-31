//! jsonb ordering, containment, concatenation, and deletion helpers for `json::ops`.
use super::{
    array_view, find_key, jb_count, jsonb_key_cmp_in, key_position, resolve_index, strtoint,
    Jsonb,
};
use pgarbor_common::{PgError, Result, SqlState};
use std::cmp::Ordering;

/// PG value-type rank: Null < String < Numeric < Bool < Array < Object (jbvType order).
fn rank(j: &Jsonb) -> u8 {
    match j {
        Jsonb::Null => 0,
        Jsonb::String(_) => 1,
        Jsonb::Number(_) => 2,
        Jsonb::Bool(_) => 3,
        Jsonb::Array(_) => 4,
        Jsonb::Object(_) => 5,
    }
}

/// Ordering of two nested (non-top-level) values, as `compareJsonbContainers` sees them token by token.
pub(super) fn cmp_nested(a: &Jsonb, b: &Jsonb) -> Ordering {
    let (ra, rb) = (rank(a), rank(b));
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (Jsonb::Null, Jsonb::Null) => Ordering::Equal,
        (Jsonb::String(x), Jsonb::String(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Jsonb::Number(x), Jsonb::Number(y)) => x.pg_cmp(y),
        (Jsonb::Bool(x), Jsonb::Bool(y)) => x.cmp(y),
        (Jsonb::Array(x), Jsonb::Array(y)) => cmp_seq(x, y),
        (Jsonb::Object(x), Jsonb::Object(y)) => cmp_object(x, y),
        _ => Ordering::Equal,
    }
}

/// Element-count first, then element-wise.
fn cmp_seq(x: &[Jsonb], y: &[Jsonb]) -> Ordering {
    if x.len() != y.len() {
        return x.len().cmp(&y.len());
    }
    for (p, q) in x.iter().zip(y.iter()) {
        let o = cmp_nested(p, q);
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

/// Pair-count first, then pair-by-pair in storage order: key (bytewise), then value.
pub(super) fn cmp_object(x: &[(String, Jsonb)], y: &[(String, Jsonb)]) -> Ordering {
    if x.len() != y.len() {
        return x.len().cmp(&y.len());
    }
    for ((ka, va), (kb, vb)) in x.iter().zip(y.iter()) {
        let o = ka.as_bytes().cmp(kb.as_bytes());
        if o != Ordering::Equal {
            return o;
        }
        let o = cmp_nested(va, vb);
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

/// Equality of two scalars (`equalsJsonbScalarValue`): same type and same value.
fn scalar_eq(a: &Jsonb, b: &Jsonb) -> bool {
    match (a, b) {
        (Jsonb::Null, Jsonb::Null) => true,
        (Jsonb::String(x), Jsonb::String(y)) => x == y,
        (Jsonb::Number(x), Jsonb::Number(y)) => x.pg_cmp(y) == Ordering::Equal,
        (Jsonb::Bool(x), Jsonb::Bool(y)) => x == y,
        _ => false,
    }
}

/// One member of a template object: scalars compare by value, containers recurse.
fn contained_value(encoding: i32, lhs: &Jsonb, tmpl: &Jsonb) -> bool {
    match (lhs.is_scalar(), tmpl.is_scalar()) {
        (true, true) => scalar_eq(lhs, tmpl),
        (false, false) => deep_contains(encoding, lhs, tmpl),
        _ => false,
    }
}

/// PG `JsonbDeepContains` (both sides already known to agree on object-ness at the top level).
pub(super) fn deep_contains(encoding: i32, val: &Jsonb, tmpl: &Jsonb) -> bool {
    match (val, tmpl) {
        (Jsonb::Object(_), Jsonb::Object(tp)) => {
            if jb_count(val) < tp.len() {
                return false;
            }
            tp.iter().all(|(k, tv)| match find_key(encoding, val, k) {
                Some(lv) => contained_value(encoding, lv, tv),
                None => false,
            })
        }
        (Jsonb::Object(_), _) | (_, Jsonb::Object(_)) => false,
        _ => {
            let (vraw, velems) = array_view(val);
            let (traw, telems) = array_view(tmpl);
            if vraw && !traw {
                return false;
            }
            telems.iter().all(|t| {
                if t.is_scalar() {
                    velems.iter().any(|v| scalar_eq(v, t))
                } else {
                    velems.iter().any(|v| !v.is_scalar() && deep_contains(encoding, v, t))
                }
            })
        }
    }
}

/// `jsonb || jsonb` (PG `jsonb_concat` / `IteratorConcat`).
pub(super) fn concat(encoding: i32, a: &Jsonb, b: &Jsonb) -> Jsonb {
    match (a, b) {
        (Jsonb::Object(pa), Jsonb::Object(pb)) => Jsonb::Object(merge_objects(encoding, pa, pb)),
        (Jsonb::Object(_), _) => {
            let mut out = vec![a.clone()];
            out.extend(array_view(b).1.iter().cloned());
            Jsonb::Array(out)
        }
        (_, Jsonb::Object(_)) => {
            let mut out: Vec<Jsonb> = array_view(a).1.to_vec();
            out.push(b.clone());
            Jsonb::Array(out)
        }
        _ => {
            let mut out: Vec<Jsonb> = array_view(a).1.to_vec();
            out.extend(array_view(b).1.iter().cloned());
            Jsonb::Array(out)
        }
    }
}

/// Merge two storage-ordered pair lists; on equal keys the right-hand value wins.
fn merge_objects(encoding: i32, pa: &[(String, Jsonb)], pb: &[(String, Jsonb)]) -> Vec<(String, Jsonb)> {
    let mut out = Vec::with_capacity(pa.len() + pb.len());
    let (mut i, mut j) = (0, 0);
    while i < pa.len() && j < pb.len() {
        match jsonb_key_cmp_in(encoding, &pa[i].0, &pb[j].0) {
            Ordering::Less => {
                out.push(pa[i].clone());
                i += 1;
            }
            Ordering::Greater => {
                out.push(pb[j].clone());
                j += 1;
            }
            Ordering::Equal => {
                out.push(pb[j].clone());
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&pa[i..]);
    out.extend_from_slice(&pb[j..]);
    out
}

/// Does a top-level key or string element equal `key` (PG `findJsonbValueFromContainer` with
/// JB_FOBJECT | JB_FARRAY)?
pub(super) fn exists_key(encoding: i32, j: &Jsonb, key: &str) -> bool {
    fn is_str_eq(v: &Jsonb, key: &str) -> bool {
        matches!(v, Jsonb::String(s) if s.as_str() == key)
    }
    match j {
        Jsonb::Object(_) => find_key(encoding, j, key).is_some(),
        Jsonb::Array(items) => items.iter().any(|v| is_str_eq(v, key)),
        other => is_str_eq(other, key),
    }
}

/// Remove every top-level object pair (by key) or string array element matching `pred`.
/// Scalars are rejected by the callers before this runs.
pub(super) fn delete_where<F: Fn(&str) -> bool>(j: &Jsonb, pred: F) -> Jsonb {
    match j {
        Jsonb::Object(pairs) => Jsonb::Object(pairs.iter().filter(|(k, _)| !pred(k.as_str())).cloned().collect()),
        Jsonb::Array(items) => Jsonb::Array(
            items
                .iter()
                .filter(|v| !matches!(v, Jsonb::String(s) if pred(s.as_str())))
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    }
}

/// PG `setPath` with `JB_PATH_DELETE`: remove the element addressed by `path` (`#-`).
/// The NULL-element check happens on entry to every level, matching PG's `setPath`.
pub(super) fn delete_path_rec(encoding: i32, node: &Jsonb, path: &[Option<&str>], level: usize) -> Result<Jsonb> {
    let Some(elem) = path[level] else {
        return Err(PgError::new(
            SqlState::NULL_VALUE_NOT_ALLOWED,
            format!("path element at position {} is null", level + 1),
        ));
    };
    let last = level + 1 == path.len();
    match node {
        Jsonb::Array(items) => {
            let idx = strtoint(elem).ok_or_else(|| {
                PgError::new(
                    SqlState::INVALID_TEXT_REPRESENTATION,
                    format!("path element at position {} is not an integer: \"{}\"", level + 1, elem),
                )
            })?;
            let Some(target) = resolve_index(idx, items.len()).filter(|t| *t < items.len()) else {
                return Ok(node.clone());
            };
            let mut out = Vec::with_capacity(items.len());
            for (i, v) in items.iter().enumerate() {
                if i != target {
                    out.push(v.clone());
                } else if !last {
                    out.push(delete_path_rec(encoding, v, path, level + 1)?);
                }
            }
            Ok(Jsonb::Array(out))
        }
        Jsonb::Object(pairs) => {
            let Some(pos) = key_position(encoding, pairs, elem) else {
                return Ok(node.clone());
            };
            let mut out = pairs.clone();
            if last {
                out.remove(pos);
            } else {
                out[pos].1 = delete_path_rec(encoding, &pairs[pos].1, path, level + 1)?;
            }
            Ok(Jsonb::Object(out))
        }
        _ => Ok(node.clone()),
    }
}
