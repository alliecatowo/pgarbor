//! Objects of the `pg_jsonschema` extension (`pg_jsonschema--0.3.3.sql`).

use super::super::contrib::{f, Script};

/// Version index 0 = `"0.3.3"`.
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f(
            "json_matches_schema",
            &[("json", "schema", b'i'), ("json", "instance", b'i')],
            "bool",
            false,
            "json_matches_schema",
            false,
            b'i',
            true,
            b's',
        ),
        f(
            "jsonb_matches_schema",
            &[("json", "schema", b'i'), ("jsonb", "instance", b'i')],
            "bool",
            false,
            "jsonb_matches_schema",
            false,
            b'i',
            true,
            b's',
        ),
        f(
            "jsonschema_is_valid",
            &[("json", "schema", b'i')],
            "bool",
            false,
            "jsonschema_is_valid",
            false,
            b'i',
            true,
            b's',
        ),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
