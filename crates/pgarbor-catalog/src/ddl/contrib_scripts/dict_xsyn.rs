//! Objects of the `dict_xsyn` extension. Its template and dictionary are statements of `contrib_sql`.

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("dxsyn_init", &[("internal", "", b'i')], "internal", "dxsyn_init", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'u' }),
        f("dxsyn_lexize", &[("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i')], "internal", "dxsyn_lexize", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'u' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
