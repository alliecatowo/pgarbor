//! Objects of the `unaccent` extension. Its template and dictionary are statements of
//! `contrib_sql::UNACCENT`.

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("unaccent", &[("regdictionary", "", b'i'), ("text", "", b'i')], "text", false, "unaccent_dict", false, b's', true, b's'),
        f("unaccent", &[("text", "", b'i')], "text", false, "unaccent_dict", false, b's', true, b's'),
        f("unaccent_init", &[("internal", "", b'i')], "internal", false, "unaccent_init", false, b'v', false, b's'),
        f("unaccent_lexize", &[("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i'), ("internal", "", b'i')], "internal", false, "unaccent_lexize", false, b'v', false, b's'),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
