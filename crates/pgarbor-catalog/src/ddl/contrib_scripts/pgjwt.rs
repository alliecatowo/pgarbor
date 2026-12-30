//! Objects of the `pgjwt` extension (`pgjwt--0.2.0.sql`).

use super::super::contrib::{f, f_defaults, Script, FnAttrs};

/// Version index 0 = `"0.2.0"`.
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f(
            "url_encode",
            &[("bytea", "data", b'i')],
            "text",
            "pgjwt_url_encode", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        f(
            "url_decode",
            &[("text", "data", b'i')],
            "bytea",
            "pgjwt_url_decode", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        f(
            "algorithm_sign",
            &[("text", "signables", b'i'), ("text", "secret", b'i'), ("text", "algorithm", b'i')],
            "text",
            "pgjwt_algorithm_sign", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        f_defaults(
            "sign",
            &[("json", "payload", b'i'), ("text", "secret", b'i'), ("text", "algorithm", b'i')],
            &["'HS256'"],
            "text",
            "pgjwt_sign", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        f_defaults(
            "verify",
            &[
                ("text", "token", b'i'),
                ("text", "secret", b'i'),
                ("text", "algorithm", b'i'),
                ("json", "header", b'o'),
                ("json", "payload", b'o'),
                ("bool", "valid", b'o'),
            ],
            &["'HS256'"],
            "record",
            "pgjwt_verify", FnAttrs { retset: true, internal: false, volatility: b'i', strict: true, parallel: b's' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
