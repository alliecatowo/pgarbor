//! 2D R-tree bounding rectangles, query predicates, total float ordering, and traversal stats.

use std::cmp::Ordering;

use pgarbor_types::geometry::{bounding_box, Geo};

/// PG-compatible total ordering over `f64` (NaN equals itself and sorts above everything).
#[derive(Clone, Copy, Debug)]
pub(super) struct TotalF64(pub(super) f64);

impl PartialEq for TotalF64 {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for TotalF64 {}

impl PartialOrd for TotalF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TotalF64 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .partial_cmp(&other.0)
            .unwrap_or_else(|| self.0.is_nan().cmp(&other.0.is_nan()))
    }
}

fn fmin(a: f64, b: f64) -> f64 {
    if TotalF64(b) < TotalF64(a) { b } else { a }
}

fn fmax(a: f64, b: f64) -> f64 {
    if TotalF64(b) > TotalF64(a) { b } else { a }
}

/// Axis-aligned 2D minimum bounding rectangle (MBR).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds2D {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

impl Bounds2D {
    pub fn point(x: f64, y: f64) -> Bounds2D {
        Bounds2D { min_x: x, min_y: y, max_x: x, max_y: y }
    }

    pub fn from_geo(geo: &Geo) -> Option<Bounds2D> {
        let from_box = |b: pgarbor_types::geometry::GeoBox| Bounds2D {
            min_x: b.low.x,
            min_y: b.low.y,
            max_x: b.high.x,
            max_y: b.high.y,
        };
        match geo {
            Geo::Point(p) => Some(Bounds2D::point(p.x, p.y)),
            Geo::Lseg(pts) => Some(from_box(bounding_box(pts))),
            Geo::Box(b) => Some(from_box(*b)),
            Geo::Path { points, .. } | Geo::Polygon(points) => {
                (!points.is_empty()).then(|| from_box(bounding_box(points)))
            }
            Geo::Circle { center, radius } => Some(Bounds2D {
                min_x: center.x - radius,
                min_y: center.y - radius,
                max_x: center.x + radius,
                max_y: center.y + radius,
            }),
            Geo::Line { .. } => None,
        }
    }

    pub fn has_nan(self) -> bool {
        self.min_x.is_nan() || self.min_y.is_nan() || self.max_x.is_nan() || self.max_y.is_nan()
    }

    pub fn union(self, other: Bounds2D) -> Bounds2D {
        Bounds2D {
            min_x: fmin(self.min_x, other.min_x),
            min_y: fmin(self.min_y, other.min_y),
            max_x: fmax(self.max_x, other.max_x),
            max_y: fmax(self.max_y, other.max_y),
        }
    }

    pub fn area(self) -> f64 {
        let w = (self.max_x - self.min_x).max(0.0);
        let h = (self.max_y - self.min_y).max(0.0);
        if w.is_nan() || h.is_nan() { f64::INFINITY } else { w * h }
    }

    pub fn enlargement(self, other: Bounds2D) -> f64 {
        let u = self.union(other).area();
        let a = self.area();
        let d = u - a;
        if d.is_nan() { f64::INFINITY } else { d }
    }

    pub fn intersects(self, other: Bounds2D) -> bool {
        if self.has_nan() || other.has_nan() {
            return false;
        }
        self.min_x <= other.max_x
            && self.max_x >= other.min_x
            && self.min_y <= other.max_y
            && self.max_y >= other.min_y
    }

    pub fn contains(self, other: Bounds2D) -> bool {
        if self.has_nan() || other.has_nan() {
            return false;
        }
        self.min_x <= other.min_x
            && self.max_x >= other.max_x
            && self.min_y <= other.min_y
            && self.max_y >= other.max_y
    }

    pub fn center(self) -> (f64, f64) {
        ((self.min_x + self.max_x) * 0.5, (self.min_y + self.max_y) * 0.5)
    }

    /// Squared Euclidean minimum distance from point `(qx, qy)` to this MBR (`0.0` if inside).
    pub fn min_distance_sq(self, qx: f64, qy: f64) -> f64 {
        if self.has_nan() || qx.is_nan() || qy.is_nan() {
            return f64::INFINITY;
        }
        let dx = if qx < self.min_x {
            self.min_x - qx
        } else if qx > self.max_x {
            qx - self.max_x
        } else {
            0.0
        };
        let dy = if qy < self.min_y {
            self.min_y - qy
        } else if qy > self.max_y {
            qy - self.max_y
        } else {
            0.0
        };
        dx * dx + dy * dy
    }
}

/// Box query predicate mapped from PG GiST `box_ops` / `point_ops` strategies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BoxPredicate {
    /// `&&` (overlaps): strategy 3.
    Overlaps(Bounds2D),
    /// `@>` (contains): strategy 7.
    Contains(Bounds2D),
    /// `<@` (contained by): strategy 8.
    ContainedBy(Bounds2D),
    /// `~=` (same): strategy 6.
    Same(Bounds2D),
    /// `<<` (strictly left): strategy 1.
    Left(Bounds2D),
    /// `>>` (strictly right): strategy 5.
    Right(Bounds2D),
    /// `<<|` (strictly below): strategy 10.
    Below(Bounds2D),
    /// `|>>` (strictly above): strategy 11.
    Above(Bounds2D),
}

impl BoxPredicate {
    pub fn from_strategy(strategy: i16, q: Bounds2D) -> Option<BoxPredicate> {
        match strategy {
            1 => Some(BoxPredicate::Left(q)),
            3 => Some(BoxPredicate::Overlaps(q)),
            5 => Some(BoxPredicate::Right(q)),
            6 => Some(BoxPredicate::Same(q)),
            7 => Some(BoxPredicate::Contains(q)),
            8 => Some(BoxPredicate::ContainedBy(q)),
            10 => Some(BoxPredicate::Below(q)),
            11 => Some(BoxPredicate::Above(q)),
            _ => None,
        }
    }

    /// Consistent check for an internal MBR: returns `false` only when NO descendant can match.
    pub fn internal_consistent(self, mbr: Bounds2D) -> bool {
        if mbr.has_nan() {
            return false;
        }
        match self {
            BoxPredicate::Overlaps(q) => mbr.intersects(q),
            BoxPredicate::Contains(q) | BoxPredicate::Same(q) => mbr.contains(q),
            BoxPredicate::ContainedBy(q) => mbr.intersects(q),
            BoxPredicate::Left(q) => mbr.min_x < q.min_x,
            BoxPredicate::Right(q) => mbr.max_x > q.max_x,
            BoxPredicate::Below(q) => mbr.min_y < q.min_y,
            BoxPredicate::Above(q) => mbr.max_y > q.max_y,
        }
    }

    /// Consistent check for a leaf entry MBR.
    pub fn leaf_consistent(self, box_: Bounds2D) -> bool {
        if box_.has_nan() {
            return false;
        }
        match self {
            BoxPredicate::Overlaps(q) => box_.intersects(q),
            BoxPredicate::Contains(q) => box_.contains(q),
            BoxPredicate::ContainedBy(q) => q.contains(box_),
            BoxPredicate::Same(q) => box_ == q,
            BoxPredicate::Left(q) => box_.max_x < q.min_x,
            BoxPredicate::Right(q) => box_.min_x > q.max_x,
            BoxPredicate::Below(q) => box_.max_y < q.min_y,
            BoxPredicate::Above(q) => box_.min_y > q.max_y,
        }
    }
}

/// Traversal counters proving pruned tree scans instead of full-index scans.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GistStats {
    pub internal_visited: u64,
    pub internal_pruned: u64,
    pub leaves_visited: u64,
    pub candidates: u64,
}
