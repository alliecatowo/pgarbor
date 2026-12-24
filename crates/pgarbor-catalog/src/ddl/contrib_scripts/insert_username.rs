//! Objects of the `insert_username` extension.

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("insert_username", &[], "trigger", false, "insert_username", false, b'v', false, b'u'),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
