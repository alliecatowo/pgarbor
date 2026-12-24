//! Objects of the `file_fdw` extension. Its wrapper is made by the statement in `contrib::CONTROLS`.

use super::super::contrib::{f, Script};

pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f("file_fdw_handler", &[], "fdw_handler", false, "file_fdw_handler", false, b'v', true, b'u'),
        f("file_fdw_validator", &[("_text", "", b'i'), ("oid", "", b'i')], "void", false, "file_fdw_validator", false, b'v', true, b'u'),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];
