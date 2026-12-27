//! Objects of the `refint` extension.

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("check_primary_key", &[], "trigger", false, "check_primary_key", false, b'v', false, b'u'),
        f("check_foreign_key", &[], "trigger", false, "check_foreign_key", false, b'v', false, b'u'),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
