//! Objects of the `tablefunc` extension. Its row types are `contrib`'s `composites`.

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("normal_rand", &[("int4", "", b'i'), ("float8", "", b'i'), ("float8", "", b'i')], "float8", true, "normal_rand", false, b'v', true, b'u'),
        f("crosstab", &[("text", "", b'i')], "record", true, "crosstab", false, b's', true, b'u'),
        f("crosstab2", &[("text", "", b'i')], "tablefunc_crosstab_2", true, "crosstab", false, b's', true, b'u'),
        f("crosstab3", &[("text", "", b'i')], "tablefunc_crosstab_3", true, "crosstab", false, b's', true, b'u'),
        f("crosstab4", &[("text", "", b'i')], "tablefunc_crosstab_4", true, "crosstab", false, b's', true, b'u'),
        f("crosstab", &[("text", "", b'i'), ("int4", "", b'i')], "record", true, "crosstab", false, b's', true, b'u'),
        f("crosstab", &[("text", "", b'i'), ("text", "", b'i')], "record", true, "crosstab_hash", false, b's', true, b'u'),
        f("connectby", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i'), ("text", "", b'i')], "record", true, "connectby_text", false, b's', true, b'u'),
        f("connectby", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i')], "record", true, "connectby_text", false, b's', true, b'u'),
        f("connectby", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i'), ("text", "", b'i')], "record", true, "connectby_text_serial", false, b's', true, b'u'),
        f("connectby", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i')], "record", true, "connectby_text_serial", false, b's', true, b'u'),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
