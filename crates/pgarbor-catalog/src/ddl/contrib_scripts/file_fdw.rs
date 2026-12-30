//! Objects of the `file_fdw` extension. Its wrapper is made by the statement in `contrib::CONTROLS`.

use super::super::contrib::{f, Script, FnAttrs};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("file_fdw_handler", &[], "fdw_handler", "file_fdw_handler", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'u' }),
        f("file_fdw_validator", &[("_text", "", b'i'), ("oid", "", b'i')], "void", "file_fdw_validator", FnAttrs { retset: false, internal: false, volatility: b'v', strict: true, parallel: b'u' }),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
