//! Objects of the `tsm_system_time` extension (`tsm_system_time--1.0.sql`).

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[f(
        "system_time",
        &[("internal", "", b'i')],
        "tsm_handler",
        "tsm_system_time_handler", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'u' })],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
