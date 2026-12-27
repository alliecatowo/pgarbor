//! Objects of the `uuid-ossp` extension (`uuid-ossp--1.1.sql`).

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[
    Script {
        versions: (0, 0),
        types: &[],
        functions: &[
            f("uuid_nil", &[], "uuid", false, "uuid_nil", false, b'i', true, b's'),
            f("uuid_ns_dns", &[], "uuid", false, "uuid_ns_dns", false, b'i', true, b's'),
            f("uuid_ns_url", &[], "uuid", false, "uuid_ns_url", false, b'i', true, b's'),
            f("uuid_ns_oid", &[], "uuid", false, "uuid_ns_oid", false, b'i', true, b's'),
            f("uuid_ns_x500", &[], "uuid", false, "uuid_ns_x500", false, b'i', true, b's'),
            f("uuid_generate_v1", &[], "uuid", false, "uuid_generate_v1", false, b'v', true, b's'),
            f("uuid_generate_v1mc", &[], "uuid", false, "uuid_generate_v1mc", false, b'v', true, b's'),
            f("uuid_generate_v3", &[("uuid", "namespace", b'i'), ("text", "name", b'i')], "uuid", false, "uuid_generate_v3", false, b'i', true, b's'),
            f("uuid_generate_v4", &[], "uuid", false, "uuid_generate_v4", false, b'v', true, b's'),
            f("uuid_generate_v5", &[("uuid", "namespace", b'i'), ("text", "name", b'i')], "uuid", false, "uuid_generate_v5", false, b'i', true, b's'),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
];
