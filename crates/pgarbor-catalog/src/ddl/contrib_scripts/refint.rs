//! Objects of the `refint` extension.

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("check_primary_key", &[], "trigger", "check_primary_key", FnAttrs { retset: false, internal: false, volatility: b'v', strict: false, parallel: b'u' }),
        f("check_foreign_key", &[], "trigger", "check_foreign_key", FnAttrs { retset: false, internal: false, volatility: b'v', strict: false, parallel: b'u' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
