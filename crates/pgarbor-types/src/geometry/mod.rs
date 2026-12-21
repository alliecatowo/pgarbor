//! Geometric types: `point`, `line`, `lseg`, `box`, `path`, `polygon`, `circle`
//! (PG18 `utils/adt/geo_ops.c` behavior).
//!
//! All seven share one `Datum::Geo` payload; the SQL type travels next to it as usual.

mod funcs;
mod io;
mod math;
mod ops;

pub(crate) use funcs::lookup;
pub use io::{input, output, recv, send};
pub use ops::bounding_box;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// An axis-aligned box. Constructors keep `high` >= `low` on both axes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GeoBox {
    pub high: Point,
    pub low: Point,
}

/// The payload of a geometric value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Geo {
    Point(Point),
    /// `Ax + By + C = 0`.
    Line { a: f64, b: f64, c: f64 },
    Lseg([Point; 2]),
    Box(GeoBox),
    Path { closed: bool, points: Vec<Point> },
    /// Never empty; the bounding box is derived with [`Geo::bounding_box`].
    Polygon(Vec<Point>),
    Circle { center: Point, radius: f64 },
}

impl Geo {
    /// The SQL type of this shape.
    pub fn type_oid(&self) -> pgarbor_common::Oid {
        use crate::oids;
        match self {
            Geo::Point(_) => oids::POINT,
            Geo::Line { .. } => oids::LINE,
            Geo::Lseg(_) => oids::LSEG,
            Geo::Box(_) => oids::BOX,
            Geo::Path { .. } => oids::PATH,
            Geo::Polygon(_) => oids::POLYGON,
            Geo::Circle { .. } => oids::CIRCLE,
        }
    }

    /// The SQL type name of this shape.
    pub fn type_name(&self) -> &'static str {
        match self {
            Geo::Point(_) => "point",
            Geo::Line { .. } => "line",
            Geo::Lseg(_) => "lseg",
            Geo::Box(_) => "box",
            Geo::Path { .. } => "path",
            Geo::Polygon(_) => "polygon",
            Geo::Circle { .. } => "circle",
        }
    }

    /// PostgreSQL's in-memory size of the value, as `pg_column_size` reports it.
    pub fn datum_size(&self) -> usize {
        match self {
            Geo::Point(_) => 16,
            Geo::Lseg(_) | Geo::Box(_) => 32,
            Geo::Line { .. } | Geo::Circle { .. } => 24,
            // varlena header, npts, closed, dummy
            Geo::Path { points, .. } => 16 + 16 * points.len(),
            // varlena header, npts, bounding box
            Geo::Polygon(points) => 40 + 16 * points.len(),
        }
    }
}
