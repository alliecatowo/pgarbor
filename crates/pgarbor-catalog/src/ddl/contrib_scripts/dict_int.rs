//! Objects of the `dict_int` extension. Its template and dictionary are statements of `contrib_sql`.

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("dintdict_init", &[("internal", "", b'i')], "internal", "dintdict_init", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'u' }),
        f("dintdict_lexize", &[("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i')], "internal", "dintdict_lexize", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'u' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
