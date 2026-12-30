//! Objects of the `moddatetime` extension.

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("moddatetime", &[], "trigger", "moddatetime", FnAttrs { retset: false, internal: false, volatility: b'v', strict: false, parallel: b'u' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
