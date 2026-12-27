//! Objects of the `dict_xsyn` extension. Its template and dictionary are statements of `contrib_sql`.

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("dxsyn_init", &[("internal", "", b'i')], "internal", false, "dxsyn_init", false, b'v', true, b'u'),
        f("dxsyn_lexize", &[("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i')], "internal", false, "dxsyn_lexize", false, b'v', true, b'u'),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
