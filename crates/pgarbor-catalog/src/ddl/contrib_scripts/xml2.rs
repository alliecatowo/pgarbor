//! Objects of the `xml2` extension.

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[
    Script {
        versions: (0, 1),
        types: &[],
        functions: &[
            f("xml_valid", &[("text", "", b'i')], "bool", "xml_is_well_formed", FnAttrs { retset: false, internal: true, volatility: b's', strict: true, parallel: b's' }),
            f("xml_encode_special_chars", &[("text", "", b'i')], "text", "xml_encode_special_chars", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("xpath_string", &[("text", "", b'i'), ("text", "", b'i')], "text", "xpath_string", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("xpath_nodeset", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i')], "text", "xpath_nodeset", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("xpath_number", &[("text", "", b'i'), ("text", "", b'i')], "float4", "xpath_number", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("xpath_bool", &[("text", "", b'i'), ("text", "", b'i')], "bool", "xpath_bool", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("xpath_list", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i')], "text", "xpath_list", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("xpath_table", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i')], "record", "xpath_table", FnAttrs { retset: true, internal: false, volatility: b's', strict: true, parallel: b's' }),
            f("xslt_process", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i')], "text", "xslt_process", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b's' }),
            f("xslt_process", &[("text", "", b'i'), ("text", "", b'i')], "text", "xslt_process", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
];
