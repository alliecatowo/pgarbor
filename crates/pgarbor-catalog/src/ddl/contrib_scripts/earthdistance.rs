//! Objects of the `earthdistance` extension.

use super::super::contrib::{f, op, Script, FnAttrs, OpMeta};

pub(crate) static SCRIPTS: &[Script] = &[
    Script {
        versions: (0, 1),
        types: &[],
        functions: &[
            f("geo_distance", &[("point", "", b'i'), ("point", "", b'i')], "float8", "geo_distance", FnAttrs { retset: false, internal: false, volatility: b'i', strict: true, parallel: b's' }),
        ],
        aggregates: &[],
        operators: &[
            op("<@>", "point", "point", "geo_distance", OpMeta { commutator: "<@>", negator: "", restrict: "", join: "", hashes: false, merges: false }),
        ],
        casts: &[],
        opclasses: &[],
    },
];
