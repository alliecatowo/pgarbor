//! Geometric types: `point`, `line`, `lseg`, `box`, `path`, `polygon`, `circle`
//! (PG18 `utils/adt/geo_ops.c` behavior).
//!
//! All seven share one `Datum::Geo` payload; the SQL type travels next to it as usual.

mod funcs;
mod gist;
mod io;
mod math;
mod ops;
mod trig;

pub(crate) use funcs::lookup;
pub use gist::gist_reaches;
pub use io::{input, output, recv, send};
pub use ops::{bounding_box, distance, seg_intersection};

use crate::datum::Datum;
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

    /// Zero-based subscript of the fixed-length array view; NULL outside it.
    pub fn component(&self, index: i32) -> Datum {
        let point = |p: &Point| Datum::Geo(Box::new(Geo::Point(*p)));
        match (self, index) {
            (Geo::Point(p), 0) => Datum::Float8(p.x),
            (Geo::Point(p), 1) => Datum::Float8(p.y),
            (Geo::Line { a, .. }, 0) => Datum::Float8(*a),
            (Geo::Line { b, .. }, 1) => Datum::Float8(*b),
            (Geo::Line { c, .. }, 2) => Datum::Float8(*c),
            (Geo::Lseg([p, _]), 0) | (Geo::Box(GeoBox { high: p, .. }), 0) => point(p),
            (Geo::Lseg([_, p]), 1) | (Geo::Box(GeoBox { low: p, .. }), 1) => point(p),
            _ => Datum::Null,
        }
    }

    /// Replace one element of the fixed-length array view with a value of its element type. False
    /// when `index` is outside the view or `value` has another type. Nothing is re-normalized: a box
    /// keeps the corners as assigned, as PostgreSQL does.
    pub fn set_component(&mut self, index: i32, value: &Datum) -> bool {
        let slot = match (self, index, value) {
            (Geo::Point(p), 0, Datum::Float8(v)) => (&mut p.x, *v),
            (Geo::Point(p), 1, Datum::Float8(v)) => (&mut p.y, *v),
            (Geo::Line { a, .. }, 0, Datum::Float8(v)) => (a, *v),
            (Geo::Line { b, .. }, 1, Datum::Float8(v)) => (b, *v),
            (Geo::Line { c, .. }, 2, Datum::Float8(v)) => (c, *v),
            (shape, _, Datum::Geo(new)) => {
                let Geo::Point(new) = new.as_ref() else { return false };
                let end = match (shape, index) {
                    (Geo::Lseg([p, _]), 0) | (Geo::Box(GeoBox { high: p, .. }), 0) => p,
                    (Geo::Lseg([_, p]), 1) | (Geo::Box(GeoBox { low: p, .. }), 1) => p,
                    _ => return false,
                };
                *end = *new;
                return true;
            }
            _ => return false,
        };
        *slot.0 = slot.1;
        true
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

#[cfg(test)]
mod tests {
    #[test]
    fn distance_rounds_as_the_reference_does() {
        // PostgreSQL 18.6: '(1,2)'::point <-> '(-1.5,3)'::point = 2.692582403567252
        assert_eq!(super::math::hypot(2.5, -1.0).unwrap(), 2.692582403567252);
        // '(5.1,34.5)'::point <-> '(-3,4)'::point
        assert_eq!(super::math::hypot(8.1, 30.5).unwrap(), 31.55724956329369);
    }

    use super::*;
    use crate::context::{IoConfig, IoCtx};
    use crate::datum::TypeId;
    use crate::oids;
    use crate::registry::builtin_env;
    use crate::tuple::{decode_columns, decode_row, encode_row};

    const SAMPLES: [(pgarbor_common::Oid, &str); 8] = [
        (oids::POINT, "(1.5,-2)"),
        (oids::LINE, "{1,-1,0}"),
        (oids::LSEG, "[(0,0),(1,1)]"),
        (oids::BOX, "(1,1),(0,0)"),
        (oids::PATH, "[(0,0),(1,1),(2,0)]"),
        (oids::PATH, "((0,0),(1,1))"),
        (oids::POLYGON, "((0,0),(1,1),(2,0))"),
        (oids::CIRCLE, "<(1,2),3>"),
    ];

    #[test]
    fn text_binary_and_row_encodings_round_trip() {
        let config = IoConfig::default();
        let ctx = IoCtx::new(builtin_env(), &config);
        for (oid, text) in SAMPLES {
            let ty = TypeId::of(oid);
            let value = crate::io::input(&ctx, ty, text).unwrap();
            assert_eq!(crate::io::output(&ctx, ty, &value).unwrap(), text);
            let wire = crate::io::send(&ctx, ty, &value).unwrap();
            assert_eq!(crate::io::recv(&ctx, ty, &wire).unwrap(), value, "{text}");
            assert!(crate::io::recv(&ctx, ty, &wire[..wire.len() - 1]).is_err(), "{text}");
            let row = encode_row(&[value.clone(), Datum::Int4(7)]).unwrap();
            assert_eq!(decode_row(&row).unwrap(), [value, Datum::Int4(7)]);
            assert_eq!(decode_columns(&row, &[1], 2).unwrap(), [Datum::Null, Datum::Int4(7)]);
            assert!(decode_row(&row[..row.len() - 1]).is_err(), "{text}");
        }
    }

    /// Forms PostgreSQL 18.6 accepts or rejects beyond the recorded cases.
    #[test]
    fn parenthesis_forms() {
        let config = IoConfig::default();
        let ctx = IoCtx::new(builtin_env(), &config);
        let read = |oid, text: &str| {
            let ty = TypeId::of(oid);
            crate::io::input(&ctx, ty, text).and_then(|v| crate::io::output(&ctx, ty, &v))
        };
        assert_eq!(read(oids::PATH, "((1,2),3,4)").unwrap(), "((1,2),(3,4))");
        assert_eq!(read(oids::PATH, "1,2,3,4").unwrap(), "((1,2),(3,4))");
        assert!(read(oids::PATH, "(((1,2),(3,4)))").is_err());
        assert!(read(oids::PATH, "[(1,2),(3,4)").is_err());
        assert!(read(oids::PATH, "1,,2").is_err());
    }
}
