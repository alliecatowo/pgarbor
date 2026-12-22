//! `earthdistance`: the distance of two (longitude, latitude) points. The functions over the `earth`
//! type are SQL (`contrib_sql` in the catalog crate).

use super::{arg, scalar, Output};
use crate::datum::Datum;
use crate::geometry::{Geo, Point};
use pgarbor_common::{PgError, Result};
use std::f64::consts::PI;

/// In statute miles.
const EARTH_RADIUS: f64 = 3958.747716;

fn point(args: &[Datum], i: usize) -> Result<Point> {
    match arg(args, i)? {
        Datum::Geo(g) => match **g {
            Geo::Point(p) => Ok(p),
            _ => Err(PgError::internal("extension function argument is not a point")),
        },
        _ => Err(PgError::internal("extension function argument is not a point")),
    }
}

/// `geo_distance`: the haversine formula.
pub(super) fn call(args: &[Datum]) -> Result<Option<Output>> {
    let radians = |degrees: f64| degrees / 360.0 * (2.0 * PI);
    let (a, b) = (point(args, 0)?, point(args, 1)?);
    let (lat1, lat2) = (radians(a.y), radians(b.y));
    let mut longitude = (radians(a.x) - radians(b.x)).abs();
    if longitude > PI {
        longitude = 2.0 * PI - longitude;
    }
    let half_latitude = ((lat1 - lat2).abs() / 2.0).sin();
    let half_longitude = (longitude / 2.0).sin();
    let sine = (half_latitude * half_latitude + lat1.cos() * lat2.cos() * half_longitude * half_longitude).sqrt();
    let sine = if sine > 1.0 { 1.0 } else { sine };
    scalar(Datum::Float8(2.0 * EARTH_RADIUS * sine.asin()))
}
