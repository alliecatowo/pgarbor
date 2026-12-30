//! Objects of the `autoinc` extension.

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("autoinc", &[], "trigger", "autoinc", FnAttrs { retset: false, internal: false, volatility: b'v', strict: false, parallel: b'u' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
