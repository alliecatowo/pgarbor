//! Objects of the `tablefunc` extension. Its row types are `contrib`'s `composites`.

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("normal_rand", &[("int4", "", b'i'), ("float8", "", b'i'), ("float8", "", b'i')], "float8", "normal_rand", FnAttrs { retset: true, internal: false, volatility: b'v', strict: true, parallel: b'u' }),
        f("crosstab", &[("text", "", b'i')], "record", "crosstab", FnAttrs { retset: true, internal: false, volatility: b's', strict: true, parallel: b'u' }),
        f("crosstab2", &[("text", "", b'i')], "tablefunc_crosstab_2", "crosstab", FnAttrs { retset: true, internal: false, volatility: b's', strict: true, parallel: b'u' }),
        f("crosstab3", &[("text", "", b'i')], "tablefunc_crosstab_3", "crosstab", FnAttrs { retset: true, internal: false, volatility: b's', strict: true, parallel: b'u' }),
        f("crosstab4", &[("text", "", b'i')], "tablefunc_crosstab_4", "crosstab", FnAttrs { retset: true, internal: false, volatility: b's', strict: true, parallel: b'u' }),
        f("crosstab", &[("text", "", b'i'), ("int4", "", b'i')], "record", "crosstab", FnAttrs { retset: true, internal: false, volatility: b's', strict: true, parallel: b'u' }),
        f("crosstab", &[("text", "", b'i'), ("text", "", b'i')], "record", "crosstab_hash", FnAttrs { retset: true, internal: false, volatility: b's', strict: true, parallel: b'u' }),
        f("connectby", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i'), ("text", "", b'i')], "record", "connectby_text", FnAttrs { retset: true, internal: false, volatility: b's', strict: true, parallel: b'u' }),
        f("connectby", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i')], "record", "connectby_text", FnAttrs { retset: true, internal: false, volatility: b's', strict: true, parallel: b'u' }),
        f("connectby", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i'), ("text", "", b'i')], "record", "connectby_text_serial", FnAttrs { retset: true, internal: false, volatility: b's', strict: true, parallel: b'u' }),
        f("connectby", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i')], "record", "connectby_text_serial", FnAttrs { retset: true, internal: false, volatility: b's', strict: true, parallel: b'u' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
