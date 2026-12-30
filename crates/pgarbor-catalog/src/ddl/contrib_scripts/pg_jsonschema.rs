//! Objects of the `pg_jsonschema` extension (`pg_jsonschema--0.3.3.sql`).

use super::super::contrib::{f, Script, FnAttrs};

/// Version index 0 = `"0.3.3"`.
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f(
            "json_matches_schema",
            &[("json", "schema", b'i'), ("json", "instance", b'i')],
            "bool",
            "json_matches_schema", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        f(
            "jsonb_matches_schema",
            &[("json", "schema", b'i'), ("jsonb", "instance", b'i')],
            "bool",
            "jsonb_matches_schema", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        f(
            "jsonschema_is_valid",
            &[("json", "schema", b'i')],
            "bool",
            "jsonschema_is_valid", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
