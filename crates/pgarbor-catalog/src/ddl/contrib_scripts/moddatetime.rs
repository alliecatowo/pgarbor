//! Objects of the `moddatetime` extension.

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("moddatetime", &[], "trigger", false, "moddatetime", false, b'v', false, b'u'),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
