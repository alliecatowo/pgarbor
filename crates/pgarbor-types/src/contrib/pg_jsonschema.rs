//! Pure-Rust, zero-dependency `pg_jsonschema` extension (v0.3.3).
//!
//! Validates `json` and `jsonb` instances against JSON Schema Draft 4, Draft 7, and Draft 2020-12
//! schemas using PGArbor's native `Jsonb` tree, exact `Numeric` arithmetic, and built-in ARE
//! regular expression engine (`crate::text::regex`). Fully synchronous and `wasm32`-clean.

use std::cmp::Ordering;

use pgarbor_common::{PgError, Result, SqlState};

use super::{arg, boolean, scalar, Output, Session};
use crate::datum::Datum;
use crate::json::parse::parse_jsonb_in;
use crate::json::Jsonb;
use crate::numeric::arith::{modulo, trunc};
use crate::numeric::Numeric;
use crate::text::locale::Ctype;
use crate::text::regex::{self, RegexFlags};

const MAX_REF_DEPTH: usize = 64;

fn invalid_schema(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg)
}

/// Dispatch `pg_jsonschema` extension functions by `pg_proc.prosrc` symbol.
pub fn call(session: &Session, symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    let encoding = session.env.database_text().encoding;
    let stack_kb = 2048;
    match symbol {
        "json_matches_schema" => {
            let schema_text = arg(args, 0)?.as_str().ok_or_else(|| {
                PgError::internal("json_matches_schema schema argument is not json")
            })?;
            let inst_text = arg(args, 1)?.as_str().ok_or_else(|| {
                PgError::internal("json_matches_schema instance argument is not json")
            })?;
            let schema = parse_jsonb_in(encoding, stack_kb, schema_text)?;
            let instance = parse_jsonb_in(encoding, stack_kb, inst_text)?;
            boolean(matches_schema_checked(&schema, &instance, session.check_interrupts)?)
        }
        "jsonb_matches_schema" => {
            let schema_text = arg(args, 0)?.as_str().ok_or_else(|| {
                PgError::internal("jsonb_matches_schema schema argument is not json")
            })?;
            let instance = match arg(args, 1)? {
                Datum::Jsonb(j) => j,
                _ => {
                    return Err(PgError::internal(
                        "jsonb_matches_schema instance argument is not jsonb",
                    ))
                }
            };
            let schema = parse_jsonb_in(encoding, stack_kb, schema_text)?;
            boolean(matches_schema_checked(&schema, instance, session.check_interrupts)?)
        }
        "jsonschema_is_valid" => {
            let schema_text = arg(args, 0)?.as_str().ok_or_else(|| {
                PgError::internal("jsonschema_is_valid schema argument is not json")
            })?;
            let ok = match parse_jsonb_in(encoding, stack_kb, schema_text) {
                Ok(s) => match validate_schema_node(&s, &s, 0) {
                    Ok(()) => true,
                    Err(e) if e.sqlstate == SqlState::FEATURE_NOT_SUPPORTED => return Err(e),
                    Err(_) => false,
                },
                Err(_) => false,
            };
            scalar(Datum::Bool(ok))
        }
        _ => Ok(None),
    }
}

/// Validate `instance` against `schema` (Draft 4 / Draft 7 / Draft 2020-12 subset).
pub fn matches_schema(schema: &Jsonb, instance: &Jsonb) -> Result<bool> {
    matches_schema_checked(schema, instance, &|| Ok(()))
}

fn matches_schema_checked(
    schema: &Jsonb,
    instance: &Jsonb,
    check_interrupts: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    validate_schema_node(schema, schema, 0)?;
    validate(schema, schema, instance, 0, check_interrupts)
}

/// Recursively validate that `schema` is a well-formed JSON Schema within the supported subset.
pub fn is_valid_schema(schema: &Jsonb) -> bool {
    validate_schema_node(schema, schema, 0).is_ok()
}

fn is_known_type_name(ty: &str) -> bool {
    matches!(ty, "null" | "boolean" | "object" | "array" | "number" | "string" | "integer")
}

fn is_unsupported_keyword(key: &str) -> bool {
    matches!(
        key,
        "patternProperties"
            | "if"
            | "then"
            | "else"
            | "dependentRequired"
            | "dependentSchemas"
            | "dependencies"
            | "contains"
            | "minContains"
            | "maxContains"
            | "propertyNames"
            | "unevaluatedProperties"
            | "unevaluatedItems"
            | "format"
            | "$recursiveRef"
            | "$recursiveAnchor"
            | "$dynamicRef"
            | "$dynamicAnchor"
    )
}

fn validate_schema_keyword(root: &Jsonb, key: &str, val: &Jsonb, depth: usize) -> Result<()> {
    if is_unsupported_keyword(key) {
        return Err(PgError::unimplemented(
            "PG-JSONSCHEMA",
            format!("JSON Schema keyword \"{key}\" is not supported"),
        ));
    }
    match key {
        "$ref" => {
            let Jsonb::String(reference) = val else {
                return Err(invalid_schema("JSON Schema \"$ref\" must be a string"));
            };
            resolve_local_ref(root, reference)?;
        }
        "$defs" | "definitions" | "properties" => {
            let Jsonb::Object(map) = val else {
                return Err(invalid_schema(format!("JSON Schema \"{key}\" must be an object")));
            };
            for (_, sub) in map {
                validate_schema_node(root, sub, depth + 1)?;
            }
        }
        "type" => match val {
            Jsonb::String(s) if is_known_type_name(s) => {}
            Jsonb::Array(arr) if !arr.is_empty() => {
                for item in arr {
                    let Jsonb::String(s) = item else {
                        return Err(invalid_schema(
                            "JSON Schema \"type\" array entries must be strings",
                        ));
                    };
                    if !is_known_type_name(s) {
                        return Err(invalid_schema(format!(
                            "unknown JSON Schema type: \"{s}\""
                        )));
                    }
                }
            }
            _ => {
                return Err(invalid_schema(
                    "JSON Schema \"type\" must be a valid type name or non-empty array of type names",
                ))
            }
        },
        "enum" => {
            if !matches!(val, Jsonb::Array(_)) {
                return Err(invalid_schema("JSON Schema \"enum\" must be an array"));
            }
        }
        "minimum" | "maximum" => {
            if !matches!(val, Jsonb::Number(_)) {
                return Err(invalid_schema(format!("JSON Schema \"{key}\" must be a number")));
            }
        }
        "exclusiveMinimum" | "exclusiveMaximum" => {
            if !matches!(val, Jsonb::Number(_) | Jsonb::Bool(_)) {
                return Err(invalid_schema(format!(
                    "JSON Schema \"{key}\" must be a number or boolean"
                )));
            }
        }
        "multipleOf" => {
            let Jsonb::Number(factor) = val else {
                return Err(invalid_schema("JSON Schema \"multipleOf\" must be a number"));
            };
            if factor.pg_cmp(&Numeric::zero()) != Ordering::Greater {
                return Err(invalid_schema(
                    "JSON Schema \"multipleOf\" must be strictly greater than 0",
                ));
            }
        }
        "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties" | "maxProperties" => {
            let Jsonb::Number(n) = val else {
                return Err(invalid_schema(format!(
                    "JSON Schema \"{key}\" must be a non-negative integer"
                )));
            };
            if numeric_to_nonneg_usize(n).is_none() {
                return Err(invalid_schema(format!(
                    "JSON Schema \"{key}\" must be a non-negative integer"
                )));
            }
        }
        "pattern" => {
            let Jsonb::String(pat) = val else {
                return Err(invalid_schema("JSON Schema \"pattern\" must be a string"));
            };
            let flags = RegexFlags { ctype: Ctype::Unicode, ..Default::default() };
            regex::compile(pat, flags).map_err(|e| {
                invalid_schema(format!("invalid JSON Schema regex pattern: {}", e.message))
            })?;
        }
        "uniqueItems" => {
            if !matches!(val, Jsonb::Bool(_)) {
                return Err(invalid_schema("JSON Schema \"uniqueItems\" must be a boolean"));
            }
        }
        "prefixItems" | "allOf" | "anyOf" | "oneOf" => {
            let Jsonb::Array(arr) = val else {
                return Err(invalid_schema(format!("JSON Schema \"{key}\" must be an array")));
            };
            for sub in arr {
                validate_schema_node(root, sub, depth + 1)?;
            }
        }
        "items" => match val {
            Jsonb::Bool(_) | Jsonb::Object(_) => validate_schema_node(root, val, depth + 1)?,
            Jsonb::Array(arr) => {
                for sub in arr {
                    validate_schema_node(root, sub, depth + 1)?;
                }
            }
            _ => {
                return Err(invalid_schema(
                    "JSON Schema \"items\" must be a schema or array of schemas",
                ))
            }
        },
        "additionalItems" | "additionalProperties" | "not" => {
            validate_schema_node(root, val, depth + 1)?;
        }
        "required" => {
            let Jsonb::Array(arr) = val else {
                return Err(invalid_schema("JSON Schema \"required\" must be an array"));
            };
            for item in arr {
                if !matches!(item, Jsonb::String(_)) {
                    return Err(invalid_schema(
                        "JSON Schema \"required\" entries must be strings",
                    ));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_schema_node(root: &Jsonb, schema: &Jsonb, depth: usize) -> Result<()> {
    if depth > MAX_REF_DEPTH {
        return Err(invalid_schema("JSON Schema maximum recursion depth exceeded"));
    }
    let pairs = match schema {
        Jsonb::Bool(_) => return Ok(()),
        Jsonb::Object(pairs) => pairs,
        _ => return Err(invalid_schema("JSON Schema must be an object or boolean")),
    };
    for (key, val) in pairs {
        validate_schema_keyword(root, key, val, depth)?;
    }
    Ok(())
}

fn obj_get<'a>(pairs: &'a [(String, Jsonb)], key: &str) -> Option<&'a Jsonb> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn numeric_is_integer(n: &Numeric) -> bool {
    if !n.is_finite() {
        return false;
    }
    match trunc(n, 0) {
        Ok(t) => n.pg_cmp(&t) == Ordering::Equal,
        Err(_) => false,
    }
}

fn numeric_to_nonneg_usize(n: &Numeric) -> Option<usize> {
    if !numeric_is_integer(n) || n.pg_cmp(&Numeric::zero()) == Ordering::Less {
        return None;
    }
    let s = n.as_decimal()?.normalized().to_plain_string();
    s.parse::<usize>().ok()
}

/// JSON Schema equality (`1 == 1.0`, `true != 1`, objects compared independent of key order).
fn json_eq(a: &Jsonb, b: &Jsonb) -> bool {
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

fn matches_type_name(instance: &Jsonb, ty: &str) -> bool {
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
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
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
fn resolve_local_ref<'a>(root: &'a Jsonb, reference: &str) -> Result<&'a Jsonb> {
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

fn validate(
    root: &Jsonb,
    schema: &Jsonb,
    instance: &Jsonb,
    depth: usize,
    check_interrupts: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    check_interrupts()?;
    if depth > MAX_REF_DEPTH {
        return Err(invalid_schema("JSON Schema maximum recursion depth exceeded"));
    }
    let pairs = match schema {
        Jsonb::Bool(b) => return Ok(*b),
        Jsonb::Object(pairs) => pairs,
        _ => return Err(invalid_schema("JSON Schema must be an object or boolean")),
    };

    // $ref (supports Draft 2020-12 siblings alongside $ref as well as Draft 4/7 standalone $ref).
    if let Some(Jsonb::String(reference)) = obj_get(pairs, "$ref") {
        let target = resolve_local_ref(root, reference)?;
        if !validate(root, target, instance, depth + 1, check_interrupts)? {
            return Ok(false);
        }
    }

    // type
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

    // const
    if let Some(expected) = obj_get(pairs, "const") {
        if !json_eq(instance, expected) {
            return Ok(false);
        }
    }

    // enum
    if let Some(Jsonb::Array(variants)) = obj_get(pairs, "enum") {
        if !variants.iter().any(|v| json_eq(instance, v)) {
            return Ok(false);
        }
    }

    // Numeric keywords (Draft 4 boolean exclusiveMinimum/Maximum + Draft 6/7/2020-12 numeric form).
    if let Jsonb::Number(n) = instance {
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
        if let Some(Jsonb::Number(min)) = obj_get(pairs, "exclusiveMinimum") {
            if n.pg_cmp(min) != Ordering::Greater {
                return Ok(false);
            }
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
        if let Some(Jsonb::Number(max)) = obj_get(pairs, "exclusiveMaximum") {
            if n.pg_cmp(max) != Ordering::Less {
                return Ok(false);
            }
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
    }

    // String keywords.
    if let Jsonb::String(s) = instance {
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
    }

    // Array keywords.
    if let Jsonb::Array(items) = instance {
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
        if let Some(Jsonb::Bool(true)) = obj_get(pairs, "uniqueItems") {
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
                    if items.len() > tuple_schemas.len() {
                        if let Some(addl) = obj_get(pairs, "additionalItems") {
                            for elem in &items[tuple_schemas.len()..] {
                                if !validate(root, addl, elem, depth + 1, check_interrupts)? {
                                    return Ok(false);
                                }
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
    }

    // Object keywords.
    if let Jsonb::Object(inst_pairs) = instance {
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
                if let Some(val) = obj_get(inst_pairs, k) {
                    if !validate(root, sub_schema, val, depth + 1, check_interrupts)? {
                        return Ok(false);
                    }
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
    }

    // Combinators: allOf, anyOf, oneOf, not.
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
    if let Some(not_schema) = obj_get(pairs, "not") {
        if validate(root, not_schema, instance, depth + 1, check_interrupts)? {
            return Ok(false);
        }
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Jsonb {
        crate::json::parse::parse_jsonb(s).unwrap()
    }

    #[test]
    fn is_valid_schema_rejects_malformed_keywords() {
        assert!(is_valid_schema(&parse("true")));
        assert!(is_valid_schema(&parse(r#"{"type":"object","properties":{"a":{"type":"integer","minimum":0}}}"#)));
        assert!(is_valid_schema(&parse(r##"{"$ref":"#"}"##)));
        assert!(!is_valid_schema(&parse(r#"{"type":123}"#)));
        assert!(!is_valid_schema(&parse(r#"{"type":"bogus"}"#)));
        assert!(!is_valid_schema(&parse(r#"{"type":[]}"#)));
        assert!(!is_valid_schema(&parse(r#"{"type":["string",123]}"#)));
        assert!(!is_valid_schema(&parse(r#"{"pattern":"["}"#)));
        assert!(!is_valid_schema(&parse(r#"{"minimum":"abc"}"#)));
        assert!(!is_valid_schema(&parse(r#"{"multipleOf":0}"#)));
        assert!(!is_valid_schema(&parse(r#"{"minLength":-1}"#)));
        assert!(!is_valid_schema(&parse(r#"{"uniqueItems":"yes"}"#)));
        assert!(!is_valid_schema(&parse(r#"{"required":[1]}"#)));
        assert!(!is_valid_schema(&parse(r#"{"properties":{"a":{"minimum":"bad"}}}"#)));
        assert!(!is_valid_schema(&parse(r#"{"$ref":42}"#)));
        assert!(!is_valid_schema(&parse(r##"{"$ref":"#/missing"}"##)));
    }

    #[test]
    fn matches_schema_rejects_malformed_and_unsupported_keywords() {
        let err = matches_schema(&parse(r#"{"minimum":"abc"}"#), &parse("1"))
            .expect_err("wrong-typed minimum must error");
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);

        let err = matches_schema(&parse(r#"{"pattern":"["}"#), &parse("1"))
            .expect_err("invalid pattern must error even on non-string instance");
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);

        for kw in [
            r#"{"patternProperties":{}}"#,
            r#"{"if":{},"then":{}}"#,
            r#"{"dependencies":{}}"#,
            r#"{"dependentRequired":{}}"#,
            r#"{"contains":{}}"#,
            r#"{"propertyNames":{}}"#,
            r#"{"unevaluatedProperties":false}"#,
            r#"{"format":"email"}"#,
        ] {
            let err = matches_schema(&parse(kw), &parse("{}"))
                .expect_err("unsupported keyword must return 0A000");
            assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED, "keyword: {kw}");
        }
    }

    #[test]
    fn matches_schema_honors_interrupt_callback() {
        let err = matches_schema_checked(&parse(r#"{"uniqueItems":true}"#), &parse("[1,2,3]"), &|| {
            Err(PgError::new(SqlState::QUERY_CANCELED, "canceling statement"))
        })
        .expect_err("interrupt must abort validation");
        assert_eq!(err.sqlstate, SqlState::QUERY_CANCELED);
    }
}
