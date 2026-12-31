//! Helper utilities and keyword validators for `pg_jsonschema`.

use std::cmp::Ordering;

use pgarbor_common::Result;

use super::{invalid_schema, validate};
use crate::json::Jsonb;
use crate::numeric::arith::{modulo, trunc};
use crate::numeric::Numeric;
use crate::text::locale::Ctype;
use crate::text::regex::{self, RegexFlags};

pub(super) fn obj_get<'a>(pairs: &'a [(String, Jsonb)], key: &str) -> Option<&'a Jsonb> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

pub(super) fn numeric_is_integer(n: &Numeric) -> bool {
    if !n.is_finite() {
        return false;
    }
    match trunc(n, 0) {
        Ok(t) => n.pg_cmp(&t) == Ordering::Equal,
        Err(_) => false,
    }
}

pub(super) fn numeric_to_nonneg_usize(n: &Numeric) -> Option<usize> {
    if !numeric_is_integer(n) || n.pg_cmp(&Numeric::zero()) == Ordering::Less {
        return None;
    }
    let s = n.as_decimal()?.normalized().to_plain_string();
    s.parse::<usize>().ok()
}

/// JSON Schema equality (`1 == 1.0`, `true != 1`, objects compared independent of key order).
pub(super) fn json_eq(a: &Jsonb, b: &Jsonb) -> bool {
    match (a, b) {
        (Jsonb::Null, Jsonb::Null) => true,
        (Jsonb::Bool(x), Jsonb::Bool(y)) => x == y,
        (Jsonb::Number(x), Jsonb::Number(y)) => x.pg_cmp(y) == Ordering::Equal,
        (Jsonb::String(x), Jsonb::String(y)) => x == y,
        (Jsonb::Array(xs), Jsonb::Array(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys.iter()).all(|(x, y)| json_eq(x, y))
        }
        (Jsonb::Object(xa), Jsonb::Object(xb)) => {
            xa.len() == xb.len()
                && xa.iter().all(|(k, vx)| obj_get(xb, k).is_some_and(|vy| json_eq(vx, vy)))
        }
        _ => false,
    }
}

pub(super) fn matches_type_name(instance: &Jsonb, ty: &str) -> bool {
    match ty {
        "null" => matches!(instance, Jsonb::Null),
        "boolean" => matches!(instance, Jsonb::Bool(_)),
        "object" => matches!(instance, Jsonb::Object(_)),
        "array" => matches!(instance, Jsonb::Array(_)),
        "number" => matches!(instance, Jsonb::Number(_)),
        "string" => matches!(instance, Jsonb::String(_)),
        "integer" => match instance {
            Jsonb::Number(n) => numeric_is_integer(n),
            _ => false,
        },
        _ => false,
    }
}

fn unescape_pointer_segment(seg: &str) -> String {
    let pct_decoded = percent_decode(seg);
    let mut out = String::with_capacity(pct_decoded.len());
    let mut chars = pct_decoded.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '~' {
            match chars.peek() {
                Some('1') => {
                    chars.next();
                    out.push('/');
                }
                Some('0') => {
                    chars.next();
                    out.push('~');
                }
                _ => out.push('~'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Resolve a local JSON Pointer `$ref` (e.g. `#`, `#/$defs/Foo`, `#/definitions/Bar`).
pub(super) fn resolve_local_ref<'a>(root: &'a Jsonb, reference: &str) -> Result<&'a Jsonb> {
    if reference == "#" {
        return Ok(root);
    }
    let Some(rest) = reference.strip_prefix("#/") else {
        return Err(invalid_schema(format!(
            "unsupported JSON Schema $ref: \"{reference}\" (only local JSON pointers starting with \"#\" are supported)"
        )));
    };
    let mut cur = root;
    for raw_seg in rest.split('/') {
        let seg = unescape_pointer_segment(raw_seg);
        cur = match cur {
            Jsonb::Object(pairs) => obj_get(pairs, &seg).ok_or_else(|| {
                invalid_schema(format!("unresolved JSON Schema $ref: \"{reference}\""))
            })?,
            Jsonb::Array(items) => {
                let idx = seg.parse::<usize>().map_err(|_| {
                    invalid_schema(format!("unresolved JSON Schema $ref: \"{reference}\""))
                })?;
                items.get(idx).ok_or_else(|| {
                    invalid_schema(format!("unresolved JSON Schema $ref: \"{reference}\""))
                })?
            }
            _ => {
                return Err(invalid_schema(format!(
                    "unresolved JSON Schema $ref: \"{reference}\""
                )))
            }
        };
    }
    Ok(cur)
}

pub(super) fn validate_type(pairs: &[(String, Jsonb)], instance: &Jsonb) -> Result<bool> {
    if let Some(ty_val) = obj_get(pairs, "type") {
        let ok = match ty_val {
            Jsonb::String(s) => matches_type_name(instance, s),
            Jsonb::Array(arr) => arr.iter().any(|item| match item {
                Jsonb::String(s) => matches_type_name(instance, s),
                _ => false,
            }),
            _ => return Err(invalid_schema("JSON Schema \"type\" must be a string or array of strings")),
        };
        if !ok {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Numeric keywords (Draft 4 boolean exclusiveMinimum/Maximum + Draft 6/7/2020-12 numeric form).
pub(super) fn validate_number(pairs: &[(String, Jsonb)], n: &Numeric) -> Result<bool> {
    let excl_min_bool = matches!(obj_get(pairs, "exclusiveMinimum"), Some(Jsonb::Bool(true)));
    let excl_max_bool = matches!(obj_get(pairs, "exclusiveMaximum"), Some(Jsonb::Bool(true)));

    if let Some(Jsonb::Number(min)) = obj_get(pairs, "minimum") {
        let ord = n.pg_cmp(min);
        if excl_min_bool {
            if ord != Ordering::Greater {
                return Ok(false);
            }
        } else if ord == Ordering::Less {
            return Ok(false);
        }
    }
    if let Some(Jsonb::Number(min)) = obj_get(pairs, "exclusiveMinimum")
        && n.pg_cmp(min) != Ordering::Greater {
            return Ok(false);
        }
    if let Some(Jsonb::Number(max)) = obj_get(pairs, "maximum") {
        let ord = n.pg_cmp(max);
        if excl_max_bool {
            if ord != Ordering::Less {
                return Ok(false);
            }
        } else if ord == Ordering::Greater {
            return Ok(false);
        }
    }
    if let Some(Jsonb::Number(max)) = obj_get(pairs, "exclusiveMaximum")
        && n.pg_cmp(max) != Ordering::Less {
            return Ok(false);
        }
    if let Some(Jsonb::Number(factor)) = obj_get(pairs, "multipleOf") {
        if factor.pg_cmp(&Numeric::zero()) != Ordering::Greater {
            return Err(invalid_schema("JSON Schema \"multipleOf\" must be strictly greater than 0"));
        }
        let rem = modulo(n, factor)?;
        if rem.pg_cmp(&Numeric::zero()) != Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
}

/// String keywords.
pub(super) fn validate_string(pairs: &[(String, Jsonb)], s: &str) -> Result<bool> {
    let char_len = if obj_get(pairs, "minLength").is_some() || obj_get(pairs, "maxLength").is_some() {
        Some(s.chars().count())
    } else {
        None
    };
    if let Some(Jsonb::Number(min_n)) = obj_get(pairs, "minLength") {
        if let Some(min_len) = numeric_to_nonneg_usize(min_n) {
            if char_len.unwrap_or(0) < min_len {
                return Ok(false);
            }
        } else {
            return Err(invalid_schema("JSON Schema \"minLength\" must be a non-negative integer"));
        }
    }
    if let Some(Jsonb::Number(max_n)) = obj_get(pairs, "maxLength") {
        if let Some(max_len) = numeric_to_nonneg_usize(max_n) {
            if char_len.unwrap_or(0) > max_len {
                return Ok(false);
            }
        } else {
            return Err(invalid_schema("JSON Schema \"maxLength\" must be a non-negative integer"));
        }
    }
    if let Some(Jsonb::String(pat)) = obj_get(pairs, "pattern") {
        let flags = RegexFlags { ctype: Ctype::Unicode, ..Default::default() };
        let re = regex::compile(pat, flags)
            .map_err(|e| invalid_schema(format!("invalid JSON Schema regex pattern: {}", e.message)))?;
        if !regex::is_match(&re, s)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Array keywords.
pub(super) fn validate_array(
    root: &Jsonb,
    pairs: &[(String, Jsonb)],
    items: &[Jsonb],
    depth: usize,
    check_interrupts: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    if let Some(Jsonb::Number(min_n)) = obj_get(pairs, "minItems") {
        if let Some(min_items) = numeric_to_nonneg_usize(min_n) {
            if items.len() < min_items {
                return Ok(false);
            }
        } else {
            return Err(invalid_schema("JSON Schema \"minItems\" must be a non-negative integer"));
        }
    }
    if let Some(Jsonb::Number(max_n)) = obj_get(pairs, "maxItems") {
        if let Some(max_items) = numeric_to_nonneg_usize(max_n) {
            if items.len() > max_items {
                return Ok(false);
            }
        } else {
            return Err(invalid_schema("JSON Schema \"maxItems\" must be a non-negative integer"));
        }
    }
    if matches!(obj_get(pairs, "uniqueItems"), Some(Jsonb::Bool(true))) {
        for i in 0..items.len() {
            check_interrupts()?;
            for j in (i + 1)..items.len() {
                if json_eq(&items[i], &items[j]) {
                    return Ok(false);
                }
            }
        }
    }

    // Draft 2020-12 prefixItems + items.
    let mut prefix_len = 0usize;
    let mut had_tuple = false;
    if let Some(Jsonb::Array(prefix_schemas)) = obj_get(pairs, "prefixItems") {
        had_tuple = true;
        prefix_len = prefix_schemas.len();
        for (elem, sub_schema) in items.iter().zip(prefix_schemas.iter()) {
            if !validate(root, sub_schema, elem, depth + 1, check_interrupts)? {
                return Ok(false);
            }
        }
    }

    if let Some(items_schema) = obj_get(pairs, "items") {
        match items_schema {
            // Draft 4/7 tuple validation: "items": [s0, s1, ...] + optional "additionalItems".
            Jsonb::Array(tuple_schemas) => {
                for (elem, sub_schema) in items.iter().zip(tuple_schemas.iter()) {
                    if !validate(root, sub_schema, elem, depth + 1, check_interrupts)? {
                        return Ok(false);
                    }
                }
                if items.len() > tuple_schemas.len()
                    && let Some(addl) = obj_get(pairs, "additionalItems") {
                        for elem in &items[tuple_schemas.len()..] {
                            if !validate(root, addl, elem, depth + 1, check_interrupts)? {
                                return Ok(false);
                            }
                        }
                    }
            }
            // Single schema: applies to remaining elements after prefixItems (or all elements).
            sub_schema @ (Jsonb::Object(_) | Jsonb::Bool(_)) => {
                let start = if had_tuple { prefix_len } else { 0 };
                if start < items.len() {
                    for elem in &items[start..] {
                        if !validate(root, sub_schema, elem, depth + 1, check_interrupts)? {
                            return Ok(false);
                        }
                    }
                }
            }
            _ => return Err(invalid_schema("JSON Schema \"items\" must be a schema or array of schemas")),
        }
    }
    Ok(true)
}

/// Object keywords.
pub(super) fn validate_object(
    root: &Jsonb,
    pairs: &[(String, Jsonb)],
    inst_pairs: &[(String, Jsonb)],
    depth: usize,
    check_interrupts: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    if let Some(Jsonb::Array(req_keys)) = obj_get(pairs, "required") {
        for k in req_keys {
            let Jsonb::String(key_name) = k else {
                return Err(invalid_schema("JSON Schema \"required\" entries must be strings"));
            };
            if obj_get(inst_pairs, key_name).is_none() {
                return Ok(false);
            }
        }
    }

    if let Some(Jsonb::Number(min_n)) = obj_get(pairs, "minProperties") {
        if let Some(min_p) = numeric_to_nonneg_usize(min_n) {
            if inst_pairs.len() < min_p {
                return Ok(false);
            }
        } else {
            return Err(invalid_schema("JSON Schema \"minProperties\" must be a non-negative integer"));
        }
    }
    if let Some(Jsonb::Number(max_n)) = obj_get(pairs, "maxProperties") {
        if let Some(max_p) = numeric_to_nonneg_usize(max_n) {
            if inst_pairs.len() > max_p {
                return Ok(false);
            }
        } else {
            return Err(invalid_schema("JSON Schema \"maxProperties\" must be a non-negative integer"));
        }
    }

    let prop_schemas = match obj_get(pairs, "properties") {
        Some(Jsonb::Object(ps)) => Some(ps.as_slice()),
        Some(_) => return Err(invalid_schema("JSON Schema \"properties\" must be an object")),
        None => None,
    };

    if let Some(ps) = prop_schemas {
        for (k, sub_schema) in ps {
            if let Some(val) = obj_get(inst_pairs, k)
                && !validate(root, sub_schema, val, depth + 1, check_interrupts)? {
                    return Ok(false);
                }
        }
    }

    if let Some(addl) = obj_get(pairs, "additionalProperties") {
        for (k, val) in inst_pairs {
            let defined = prop_schemas.is_some_and(|ps| obj_get(ps, k).is_some());
            if !defined && !validate(root, addl, val, depth + 1, check_interrupts)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Combinators: allOf, anyOf, oneOf, not.
pub(super) fn validate_combinators(
    root: &Jsonb,
    pairs: &[(String, Jsonb)],
    instance: &Jsonb,
    depth: usize,
    check_interrupts: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    if let Some(Jsonb::Array(all)) = obj_get(pairs, "allOf") {
        for sub in all {
            if !validate(root, sub, instance, depth + 1, check_interrupts)? {
                return Ok(false);
            }
        }
    }
    if let Some(Jsonb::Array(any)) = obj_get(pairs, "anyOf") {
        let mut matched = false;
        for sub in any {
            if validate(root, sub, instance, depth + 1, check_interrupts)? {
                matched = true;
                break;
            }
        }
        if !matched {
            return Ok(false);
        }
    }
    if let Some(Jsonb::Array(one)) = obj_get(pairs, "oneOf") {
        let mut matches = 0usize;
        for sub in one {
            if validate(root, sub, instance, depth + 1, check_interrupts)? {
                matches += 1;
                if matches > 1 {
                    return Ok(false);
                }
            }
        }
        if matches != 1 {
            return Ok(false);
        }
    }
    if let Some(not_schema) = obj_get(pairs, "not")
        && validate(root, not_schema, instance, depth + 1, check_interrupts)? {
            return Ok(false);
        }
    Ok(true)
}
