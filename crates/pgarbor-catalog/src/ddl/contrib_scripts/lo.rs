//! Objects of the `lo` extension.

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("lo_manage", &[], "trigger", false, "lo_manage", false, b'v', false, b'u'),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
