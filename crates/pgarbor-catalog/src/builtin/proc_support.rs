//! `pg_proc.prosupport` of the builtin functions (PostgreSQL 18.6):
//! `SELECT oid, prosupport::oid FROM pg_proc WHERE prosupport <> 0 ORDER BY oid`.
use pgarbor_common::Oid;

/// (function, support function), ordered by function.
static SUPPORT: &[(Oid, Oid)] = &[
    (79, 1364), (378, 6378), (379, 6379), (669, 3097), (850, 1023), (858, 1023), (927, 1173),
    (928, 1173), (929, 1173), (930, 1173), (938, 6354), (939, 6354), (1066, 3994), (1067, 3994),
    (1068, 3995), (1069, 3995), (1200, 3918), (1238, 1024), (1240, 1024), (1254, 1364),
    (1569, 1023), (1571, 1023), (1631, 1023), (1633, 1025), (1635, 1025), (1656, 1024),
    (1658, 1364), (1660, 1025), (1687, 3158), (1703, 3157), (1961, 3917), (1967, 3917),
    (1968, 3944), (1969, 3944), (2005, 1023), (2007, 1023), (2147, 6236), (2331, 3996),
    (2803, 6236), (3100, 6233), (3101, 6234), (3102, 6235), (3103, 6306), (3104, 6307),
    (3105, 6308), (3259, 6357), (3260, 6357), (3696, 6242), (3858, 6345), (3860, 6346),
    (6179, 6380), (6274, 6354), (13294, 3996),
];

/// The planner support function of builtin function `func`, 0 when it has none.
pub fn builtin(func: Oid) -> Oid {
    SUPPORT.binary_search_by_key(&func, |r| r.0).map_or(0, |i| SUPPORT[i].1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_ordered_for_the_search() {
        assert!(SUPPORT.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(builtin(1067), 3994); // generate_series(int4, int4)
        assert_eq!(builtin(1), 0);
    }
}
