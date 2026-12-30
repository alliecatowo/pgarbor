//! Objects of the `fuzzystrmatch` extension.

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[
    Script {
        versions: (0, 1),
        types: &[],
        functions: &[
            f("levenshtein", &[("text", "", b'i'), ("text", "", b'i')], "int4", "levenshtein", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("levenshtein", &[("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i'), ("int4", "", b'i'), ("int4", "", b'i')], "int4", "levenshtein_with_costs", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("levenshtein_less_equal", &[("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i')], "int4", "levenshtein_less_equal", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("levenshtein_less_equal", &[("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i'), ("int4", "", b'i'), ("int4", "", b'i'), ("int4", "", b'i')], "int4", "levenshtein_less_equal_with_costs", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("metaphone", &[("text", "", b'i'), ("int4", "", b'i')], "text", "metaphone", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("soundex", &[("text", "", b'i')], "text", "soundex", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("text_soundex", &[("text", "", b'i')], "text", "soundex", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("difference", &[("text", "", b'i'), ("text", "", b'i')], "int4", "difference", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("dmetaphone", &[("text", "", b'i')], "text", "dmetaphone", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("dmetaphone_alt", &[("text", "", b'i')], "text", "dmetaphone_alt", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
    Script {
        versions: (1, 1),
        types: &[],
        functions: &[
            f("daitch_mokotoff", &[("text", "", b'i')], "_text", "daitch_mokotoff", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
];
