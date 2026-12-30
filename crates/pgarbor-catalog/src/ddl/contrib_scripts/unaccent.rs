//! Objects of the `unaccent` extension. Its template and dictionary are statements of
//! `contrib_sql::UNACCENT`.

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("unaccent", &[("regdictionary", "", b'i'), ("text", "", b'i')], "text", "unaccent_dict", FnAttrs { retset: false, internal: false, volatility: b's', strict: true, parallel: b's' }),
        f("unaccent", &[("text", "", b'i')], "text", "unaccent_dict", FnAttrs { retset: false, internal: false, volatility: b's', strict: true, parallel: b's' }),
        f("unaccent_init", &[("internal", "", b'i')], "internal", "unaccent_init", FnAttrs { retset: false, internal: false, volatility: b'v', strict: false, parallel: b's' }),
        f("unaccent_lexize", &[("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i')], "internal", "unaccent_lexize", FnAttrs { retset: false, internal: false, volatility: b'v', strict: false, parallel: b's' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
