//! Objects of the `earthdistance` extension.

use super::super::contrib::{f, op, Script};

pub(crate) static SCRIPTS: &[Script] = &[
    Script {
        versions: (0, 1),
        types: &[],
        functions: &[
            f("geo_distance", &[("point", "", b'i'), ("point", "", b'i')], "float8", false, "geo_distance", false, b'i', true, b's'),
        ],
        aggregates: &[],
        operators: &[
            op("<@>", "point", "point", "geo_distance", "<@>", "", "", "", false, false),
        ],
        casts: &[],
        opclasses: &[],
    },
];
