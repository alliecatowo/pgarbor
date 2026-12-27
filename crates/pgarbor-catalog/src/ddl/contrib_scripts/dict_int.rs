//! Objects of the `dict_int` extension. Its template and dictionary are statements of `contrib_sql`.

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("dintdict_init", &[("internal", "", b'i')], "internal", false, "dintdict_init", false, b'v', true, b'u'),
        f("dintdict_lexize", &[("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i')], "internal", false, "dintdict_lexize", false, b'v', true, b'u'),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
