//! Objects of the `uuid-ossp` extension (`uuid-ossp--1.1.sql`).

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[
    Script {
        versions: (0, 0),
        types: &[],
        functions: &[
            f("uuid_nil", &[], "uuid", "uuid_nil", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("uuid_ns_dns", &[], "uuid", "uuid_ns_dns", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("uuid_ns_url", &[], "uuid", "uuid_ns_url", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("uuid_ns_oid", &[], "uuid", "uuid_ns_oid", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("uuid_ns_x500", &[], "uuid", "uuid_ns_x500", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("uuid_generate_v1", &[], "uuid", "uuid_generate_v1", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b's' }),
            f("uuid_generate_v1mc", &[], "uuid", "uuid_generate_v1mc", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b's' }),
            f("uuid_generate_v3", &[("uuid", "namespace", b'i'), ("text", "name", b'i')], "uuid", "uuid_generate_v3", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
            f("uuid_generate_v4", &[], "uuid", "uuid_generate_v4", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b's' }),
            f("uuid_generate_v5", &[("uuid", "namespace", b'i'), ("text", "name", b'i')], "uuid", "uuid_generate_v5", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        ],
        aggregates: &[],
        operators: &[],
        casts: &[],
        opclasses: &[],
    },
];
