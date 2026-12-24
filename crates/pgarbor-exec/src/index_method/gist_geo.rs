//! What the GiST operator classes of points, polygons and circles leave out although the operator accepts it.
//!
//! PostgreSQL's consistent functions compare bounding boxes, on leaf pages too, before (or instead of) the
//! operator. A box test is false where a coordinate is NaN, while several operators are not, so an index scan
//! returns fewer rows than a sequential scan: `gist_point_consistent`, `gist_poly_consistent`,
//! `gist_circle_consistent`, `rtree_internal_consistent`. Inner pages are not modelled.
use pgarbor_catalog::model::index::IndexMethod;
use pgarbor_common::Result;
use pgarbor_types::geometry::gist_reaches;
use pgarbor_types::{oids, Datum};

use super::{Search, SearchTest};
use crate::tabledesc::IndexDesc;

const POINT_SAME: i16 = 6;
const POINT_IN_POLYGON: i16 = 48;
const POINT_IN_CIRCLE: i16 = 68;

/// The condition is one whose box test the operator does not imply.
fn tests_a_box(idx: &IndexDesc, cond: &Search) -> bool {
    let Some(key) = idx.key_cols.get(cond.column) else { return false };
    let SearchTest::Op(strategy, Datum::Geo(_)) = &cond.test else { return false };
    match key.ty.oid {
        oids::POINT => matches!(*strategy, POINT_SAME | POINT_IN_POLYGON | POINT_IN_CIRCLE),
        oids::POLYGON | oids::CIRCLE => true,
        _ => false,
    }
}

/// Whether [`reaches`] can say no for a search of `idx` with `conds`.
pub(crate) fn applies(idx: &IndexDesc, conds: &[Search]) -> bool {
    idx.method == IndexMethod::Gist && conds.iter().any(|c| tests_a_box(idx, c))
}

/// Whether a PostgreSQL search gets to the row with the index keys `keys`.
pub(crate) fn reaches(idx: &IndexDesc, conds: &[Search], keys: &[Datum]) -> Result<bool> {
    for cond in conds.iter().filter(|c| tests_a_box(idx, c)) {
        let SearchTest::Op(strategy, Datum::Geo(query)) = &cond.test else { continue };
        let Some(Datum::Geo(key)) = keys.get(cond.column) else { continue };
        let found = gist_reaches(*strategy, key, query);
        if !found {
            return Ok(false);
        }
    }
    Ok(true)
}
