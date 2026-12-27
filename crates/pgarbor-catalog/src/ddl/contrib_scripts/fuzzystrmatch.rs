//! Objects of the `fuzzystrmatch` extension.

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[
    Script {
        versions: (0, 1),
        types: &[],
        functions: &[
            f("levenshtein", &[("text", "", b'i'), ("text", "", b'i')], "int4", false, "levenshtein", false, b'i', true, b's'),
            f("levenshtein", &[("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i'), ("int4", "", b'i'), ("int4", "", b'i')], "int4", false, "levenshtein_with_costs", false, b'i', true, b's'),
            f("levenshtein_less_equal", &[("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i')], "int4", false, "levenshtein_less_equal", false, b'i', true, b's'),
            f("levenshtein_less_equal", &[("text", "", b'i'), ("text", "", b'i'), ("int4", "", b'i'), ("int4", "", b'i'), ("int4", "", b'i'), ("int4", "", b'i')], "int4", false, "levenshtein_less_equal_with_costs", false, b'i', true, b's'),
            f("metaphone", &[("text", "", b'i'), ("int4", "", b'i')], "text", false, "metaphone", false, b'i', true, b's'),
            f("soundex", &[("text", "", b'i')], "text", false, "soundex", false, b'i', true, b's'),
            f("text_soundex", &[("text", "", b'i')], "text", false, "soundex", false, b'i', true, b's'),
            f("difference", &[("text", "", b'i'), ("text", "", b'i')], "int4", false, "difference", false, b'i', true, b's'),
            f("dmetaphone", &[("text", "", b'i')], "text", false, "dmetaphone", false, b'i', true, b's'),
            f("dmetaphone_alt", &[("text", "", b'i')], "text", false, "dmetaphone_alt", false, b'i', true, b's'),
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
            f("daitch_mokotoff", &[("text", "", b'i')], "_text", false, "daitch_mokotoff", false, b'i', true, b's'),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
];
