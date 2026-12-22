//! Objects of the `xml2` extension.

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[
    Script {
        versions: (0, 1),
        types: &[],
        functions: &[
            f("xml_valid", &[("text", "", b'i')], "bool", false, "xml_is_well_formed", true, b's', true, b's'),
            f("xml_encode_special_chars", &[("text", "", b'i')], "text", false, "xml_encode_special_chars", false, b'i', true, b's'),
            f("xpath_string", &[("text", "", b'i'), ("text", "", b'i')], "text", false, "xpath_string", false, b'i', true, b's'),
            f("xpath_nodeset", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i')], "text", false, "xpath_nodeset", false, b'i', true, b's'),
            f("xpath_number", &[("text", "", b'i'), ("text", "", b'i')], "float4", false, "xpath_number", false, b'i', true, b's'),
            f("xpath_bool", &[("text", "", b'i'), ("text", "", b'i')], "bool", false, "xpath_bool", false, b'i', true, b's'),
            f("xpath_list", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i')], "text", false, "xpath_list", false, b'i', true, b's'),
            f("xpath_table", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i')], "record", true, "xpath_table", false, b's', true, b's'),
            f("xslt_process", &[("text", "", b'i'), ("text", "", b'i'), ("text", "", b'i')], "text", false, "xslt_process", false, b'v', true, b's'),
            f("xslt_process", &[("text", "", b'i'), ("text", "", b'i')], "text", false, "xslt_process", false, b'i', true, b's'),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
];
