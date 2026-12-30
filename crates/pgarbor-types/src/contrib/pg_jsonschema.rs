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
use crate::numeric::Numeric;
use crate::text::locale::Ctype;
use crate::text::regex::{self, RegexFlags};

#[path = "pg_jsonschema_rules.rs"]
mod rules;
use rules::{json_eq, numeric_to_nonneg_usize, obj_get, resolve_local_ref};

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
    if !rules::validate_type(pairs, instance)? {
        return Ok(false);
    }

    // const
    if let Some(expected) = obj_get(pairs, "const")
        && !json_eq(instance, expected) {
            return Ok(false);
        }

    // enum
    if let Some(Jsonb::Array(variants)) = obj_get(pairs, "enum")
        && !variants.iter().any(|v| json_eq(instance, v)) {
            return Ok(false);
        }

    // Type-specific keyword checks.
    match instance {
        Jsonb::Number(n) => {
            if !rules::validate_number(pairs, n)? {
                return Ok(false);
            }
        }
        Jsonb::String(s) => {
            if !rules::validate_string(pairs, s)? {
                return Ok(false);
            }
        }
        Jsonb::Array(items) => {
            if !rules::validate_array(root, pairs, items, depth, check_interrupts)? {
                return Ok(false);
            }
        }
        Jsonb::Object(inst_pairs) => {
            if !rules::validate_object(root, pairs, inst_pairs, depth, check_interrupts)? {
                return Ok(false);
            }
        }
        Jsonb::Null | Jsonb::Bool(_) => {}
    }

    // Combinators: allOf, anyOf, oneOf, not.
    rules::validate_combinators(root, pairs, instance, depth, check_interrupts)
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
