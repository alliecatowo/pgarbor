//! The box tests of PostgreSQL's GiST consistent functions (`gistproc.c`).
use super::math::{feq, fge, fgt, fle, flt};
use super::ops::{bounding_box, box_contains, box_overlap};
use super::{Geo, GeoBox, Point};

/// Whether the consistent function lets a GiST search with the operator `strategy` and the operand `query`
/// get to the leaf entry of `key`. For a point key `strategy` is one of the point operator class; for a
/// polygon or circle key it is an R-tree strategy. False for some rows the operator accepts, where a
/// coordinate is NaN.
pub fn gist_reaches(strategy: i16, key: &Geo, query: &Geo) -> bool {
    if let Geo::Point(p) = key {
        return match query {
            // `gist_point_consistent_internal`, RTSame.
            Geo::Point(q) => feq(p.x, q.x) && feq(p.y, q.y),
            _ => box_of(query).is_none_or(|q| box_overlap(GeoBox { high: *p, low: *p }, q)),
        };
    }
    match (box_of(key), box_of(query)) {
        (Some(k), Some(q)) => rtree(strategy, k, q),
        _ => true,
    }
}

/// The bounding box of a polygon or circle, which is what GiST keeps and searches for.
fn box_of(v: &Geo) -> Option<GeoBox> {
    match v {
        Geo::Polygon(points) => Some(bounding_box(points)),
        &Geo::Circle { center, radius } => Some(GeoBox {
            high: Point { x: center.x + radius, y: center.y + radius },
            low: Point { x: center.x - radius, y: center.y - radius },
        }),
        _ => None,
    }
}

/// `rtree_internal_consistent`, with the box operators it calls written out.
fn rtree(strategy: i16, k: GeoBox, q: GeoBox) -> bool {
    match strategy {
        1 => !fge(k.low.x, q.low.x),
        2 => !fgt(k.low.x, q.high.x),
        3 | 8 => box_overlap(k, q),
        4 => !flt(k.high.x, q.low.x),
        5 => !fle(k.high.x, q.high.x),
        6 | 7 => box_contains(k, q),
        9 => !fgt(k.low.y, q.high.y),
        10 => !fge(k.low.y, q.low.y),
        11 => !fle(k.high.y, q.high.y),
        12 => !flt(k.high.y, q.low.y),
        _ => true,
    }
}
