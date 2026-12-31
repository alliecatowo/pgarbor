//! Geometry algorithms.
use super::math::*;
use super::{Geo, GeoBox, Point};
use pgarbor_common::Result;

#[path = "ops_poly.rs"]
mod ops_poly;
pub use ops_poly::{
    circle_area, circle_polygon, inside, on_path, outline_distance, outlines_cross, outlines_distance,
    path_length, polygon_circle, polygon_contains, polygon_distance_to_point, polygon_overlap,
    same_vertices, shoelace_area,
};

pub type Seg = [Point; 2];

#[derive(Clone, Copy)]
pub struct Line {
    pub a: f64,
    pub b: f64,
    pub c: f64,
}

#[derive(Clone, Copy)]
pub struct Circle {
    pub center: Point,
    pub radius: f64,
}

pub fn pt(x: f64, y: f64) -> Point {
    Point { x, y }
}

// --- points ------------------------------------------------------------------------------------

pub fn point_add(a: Point, b: Point) -> Result<Point> {
    Ok(pt(pl(a.x, b.x)?, pl(a.y, b.y)?))
}

pub fn point_sub(a: Point, b: Point) -> Result<Point> {
    Ok(pt(mi(a.x, b.x)?, mi(a.y, b.y)?))
}

/// Complex multiplication.
pub fn point_mul(a: Point, b: Point) -> Result<Point> {
    Ok(pt(mi(mul(a.x, b.x)?, mul(a.y, b.y)?)?, pl(mul(a.x, b.y)?, mul(a.y, b.x)?)?))
}

/// Complex division.
pub fn point_div(a: Point, b: Point) -> Result<Point> {
    let d = pl(mul(b.x, b.x)?, mul(b.y, b.y)?)?;
    let x = div(pl(mul(a.x, b.x)?, mul(a.y, b.y)?)?, d)?;
    let y = div(mi(mul(a.y, b.x)?, mul(a.x, b.y)?)?, d)?;
    Ok(pt(x, y))
}

pub fn point_eq(a: Point, b: Point) -> bool {
    if a.x.is_nan() || a.y.is_nan() || b.x.is_nan() || b.y.is_nan() {
        exact_eq(a.x, b.x) && exact_eq(a.y, b.y)
    } else {
        feq(a.x, b.x) && feq(a.y, b.y)
    }
}

pub fn distance(a: Point, b: Point) -> Result<f64> {
    hypot(mi(a.x, b.x)?, mi(a.y, b.y)?)
}

/// Slope of the segment from `a` to `b`.
pub fn slope(a: Point, b: Point) -> Result<f64> {
    if feq(a.x, b.x) {
        Ok(f64::INFINITY)
    } else if feq(a.y, b.y) {
        Ok(0.0)
    } else {
        div(mi(a.y, b.y)?, mi(a.x, b.x)?)
    }
}

/// Slope of the perpendicular to the segment from `a` to `b`.
fn inverse_slope(a: Point, b: Point) -> Result<f64> {
    if feq(a.x, b.x) {
        Ok(0.0)
    } else if feq(a.y, b.y) {
        Ok(f64::INFINITY)
    } else {
        div(mi(a.x, b.x)?, mi(b.y, a.y)?)
    }
}

// --- lines -------------------------------------------------------------------------------------

fn line_from(p: Point, m: f64) -> Result<Line> {
    Ok(if m.is_infinite() {
        Line { a: -1.0, b: 0.0, c: p.x }
    } else if m == 0.0 {
        Line { a: 0.0, b: -1.0, c: p.y }
    } else {
        let c = mi(p.y, mul(m, p.x)?)?;
        // Turns -0 into 0.
        Line { a: m, b: -1.0, c: if c == 0.0 { 0.0 } else { c } }
    })
}

pub fn line_through(p: Point, q: Point) -> Result<Geo> {
    let l = line_from(p, slope(p, q)?)?;
    Ok(Geo::Line { a: l.a, b: l.b, c: l.c })
}

pub fn line_contains(l: Line, p: Point) -> Result<bool> {
    Ok(fzero(pl(pl(mul(l.a, p.x)?, mul(l.b, p.y)?)?, l.c)?))
}

/// Intersection of two lines, `None` if they are parallel.
pub fn line_intersection(l1: Line, l2: Line) -> Result<Option<Point>> {
    let (l1, l2) = if !fzero(l1.b) {
        (l1, l2)
    } else if !fzero(l2.b) {
        (l2, l1)
    } else {
        return Ok(None);
    };
    if feq(l2.a, mul(l1.a, div(l2.b, l1.b)?)?) {
        return Ok(None);
    }
    let x = div(
        mi(mul(l1.b, l2.c)?, mul(l2.b, l1.c)?)?,
        mi(mul(l1.a, l2.b)?, mul(l2.a, l1.b)?)?,
    )?;
    let y = div(-pl(mul(l1.a, x)?, l1.c)?, l1.b)?;
    Ok(Some(pt(if x == 0.0 { 0.0 } else { x }, if y == 0.0 { 0.0 } else { y })))
}

pub fn line_perpendicular(l1: Line, l2: Line) -> Result<bool> {
    Ok(if fzero(l1.a) {
        fzero(l2.b)
    } else if fzero(l2.a) {
        fzero(l1.b)
    } else if fzero(l1.b) {
        fzero(l2.a)
    } else if fzero(l2.b) {
        fzero(l1.a)
    } else {
        feq(div(mul(l1.a, l2.a)?, mul(l1.b, l2.b)?)?, -1.0)
    })
}

pub fn line_eq(l1: Line, l2: Line) -> Result<bool> {
    if [l1.a, l1.b, l1.c, l2.a, l2.b, l2.c].iter().any(|v| v.is_nan()) {
        return Ok(exact_eq(l1.a, l2.a) && exact_eq(l1.b, l2.b) && exact_eq(l1.c, l2.c));
    }
    let ratio = if !fzero(l2.a) {
        div(l1.a, l2.a)?
    } else if !fzero(l2.b) {
        div(l1.b, l2.b)?
    } else if !fzero(l2.c) {
        div(l1.c, l2.c)?
    } else {
        1.0
    };
    Ok(feq(l1.a, mul(ratio, l2.a)?) && feq(l1.b, mul(ratio, l2.b)?) && feq(l1.c, mul(ratio, l2.c)?))
}

pub fn line_distance(l1: Line, l2: Line) -> Result<f64> {
    if line_intersection(l1, l2)?.is_some() {
        return Ok(0.0);
    }
    let usable = |v: f64| !fzero(v) && !v.is_nan();
    let ratio = if usable(l1.a) && usable(l2.a) {
        div(l1.a, l2.a)?
    } else if usable(l1.b) && usable(l2.b) {
        div(l1.b, l2.b)?
    } else {
        1.0
    };
    div(mi(l1.c, mul(ratio, l2.c)?)?.abs(), hypot(l1.a, l1.b)?)
}

pub fn line_slope(l: Line) -> Result<f64> {
    if fzero(l.a) {
        Ok(0.0)
    } else if fzero(l.b) {
        Ok(f64::INFINITY)
    } else {
        div(l.a, -l.b)
    }
}

fn line_inverse_slope(l: Line) -> Result<f64> {
    if fzero(l.a) {
        Ok(f64::INFINITY)
    } else if fzero(l.b) {
        Ok(0.0)
    } else {
        div(l.b, l.a)
    }
}

/// Point of `l` closest to `p` and its distance (NaN when undefined).
pub fn closest_on_line(l: Line, p: Point) -> Result<(Option<Point>, f64)> {
    let perpendicular = line_from(p, line_inverse_slope(l)?)?;
    match line_intersection(perpendicular, l)? {
        Some(q) => Ok((Some(q), distance(p, q)?)),
        _ => Ok((None, f64::NAN)),
    }
}

// --- segments ----------------------------------------------------------------------------------

pub fn seg_slope(s: Seg) -> Result<f64> {
    slope(s[0], s[1])
}

pub fn seg_parallel(a: Seg, b: Seg) -> Result<bool> {
    Ok(feq(seg_slope(a)?, seg_slope(b)?))
}

pub fn seg_perpendicular(a: Seg, b: Seg) -> Result<bool> {
    Ok(feq(seg_slope(a)?, inverse_slope(b[0], b[1])?))
}

pub fn seg_length(s: Seg) -> Result<f64> {
    distance(s[0], s[1])
}

pub fn seg_contains(s: Seg, p: Point) -> Result<bool> {
    Ok(feq(pl(distance(p, s[0])?, distance(p, s[1])?)?, seg_length(s)?))
}

pub fn midpoint(a: Point, b: Point) -> Result<Point> {
    Ok(pt(div(pl(a.x, b.x)?, 2.0)?, div(pl(a.y, b.y)?, 2.0)?))
}

/// Where the segment crosses the line, snapped to an endpoint when it matches one.
pub fn seg_line_intersection(s: Seg, l: Line) -> Result<Option<Point>> {
    let own = line_from(s[0], seg_slope(s)?)?;
    let Some(p) = line_intersection(own, l)? else { return Ok(None) };
    if !seg_contains(s, p)? {
        return Ok(None);
    }
    Ok(Some(if point_eq(s[0], p) {
        s[0]
    } else if point_eq(s[1], p) {
        s[1]
    } else {
        p
    }))
}

pub fn seg_intersection(a: Seg, b: Seg) -> Result<Option<Point>> {
    let line = line_from(b[0], seg_slope(b)?)?;
    match seg_line_intersection(a, line)? {
        Some(p) if seg_contains(b, p)? => Ok(Some(p)),
        _ => Ok(None),
    }
}

/// Point of the segment closest to `p` and its distance.
pub fn closest_on_seg(s: Seg, p: Point) -> Result<(Point, f64)> {
    let perpendicular = line_from(p, inverse_slope(s[0], s[1])?)?;
    let q = closest_seg_to_line(s, perpendicular)?.0;
    Ok((q, distance(q, p)?))
}

/// Point of the segment closest to the line and its distance from it.
pub fn closest_seg_to_line(s: Seg, l: Line) -> Result<(Point, f64)> {
    if let Some(p) = seg_line_intersection(s, l)? {
        return Ok((p, 0.0));
    }
    let d0 = closest_on_line(l, s[0])?.1;
    let d1 = closest_on_line(l, s[1])?.1;
    Ok(if d0 < d1 { (s[0], d0) } else { (s[1], d1) })
}

/// Point of `on` closest to the segment `to`, and the distance between the segments.
pub fn closest_seg_to_seg(on: Seg, to: Seg) -> Result<(Point, f64)> {
    if let Some(p) = seg_intersection(on, to)? {
        return Ok((p, 0.0));
    }
    let (mut best, mut dist) = closest_on_seg(on, to[0])?;
    let (q, d) = closest_on_seg(on, to[1])?;
    if lt(d, dist) {
        (best, dist) = (q, d);
    }
    for end in on {
        let d = closest_on_seg(to, end)?.1;
        if lt(d, dist) {
            (best, dist) = (end, d);
        }
    }
    Ok((best, dist))
}

// --- boxes -------------------------------------------------------------------------------------

pub fn box_from(p: Point, q: Point) -> GeoBox {
    // On a tie the second point supplies `high`, which shows with signed zeros.
    let order = |a: f64, b: f64| if lt(b, a) { (a, b) } else { (b, a) };
    let ((high_x, low_x), (high_y, low_y)) = (order(p.x, q.x), order(p.y, q.y));
    GeoBox { high: pt(high_x, high_y), low: pt(low_x, low_y) }
}

/// Bounding box of a non-empty point list.
pub fn bounding_box(points: &[Point]) -> GeoBox {
    let first = points.first().copied().unwrap_or_default();
    points.iter().fold(GeoBox { high: first, low: first }, |b, &p| GeoBox {
        high: pt(max(b.high.x, p.x), max(b.high.y, p.y)),
        low: pt(min(b.low.x, p.x), min(b.low.y, p.y)),
    })
}

pub fn box_width(b: GeoBox) -> Result<f64> {
    mi(b.high.x, b.low.x)
}

pub fn box_height(b: GeoBox) -> Result<f64> {
    mi(b.high.y, b.low.y)
}

pub fn box_area(b: GeoBox) -> Result<f64> {
    mul(box_width(b)?, box_height(b)?)
}

pub fn box_center(b: GeoBox) -> Result<Point> {
    midpoint(b.high, b.low)
}

pub fn box_overlap(a: GeoBox, b: GeoBox) -> bool {
    fle(a.low.x, b.high.x) && fle(b.low.x, a.high.x) && fle(a.low.y, b.high.y) && fle(b.low.y, a.high.y)
}

pub fn box_contains(a: GeoBox, b: GeoBox) -> bool {
    fge(a.high.x, b.high.x) && fle(a.low.x, b.low.x) && fge(a.high.y, b.high.y) && fle(a.low.y, b.low.y)
}

pub fn box_contains_point(b: GeoBox, p: Point) -> bool {
    b.high.x >= p.x && b.low.x <= p.x && b.high.y >= p.y && b.low.y <= p.y
}

fn box_sides(b: GeoBox) -> [Seg; 4] {
    let top_left = pt(b.low.x, b.high.y);
    let bottom_right = pt(b.high.x, b.low.y);
    [[b.low, top_left], [b.high, top_left], [b.low, bottom_right], [b.high, bottom_right]]
}

pub fn box_meets_seg(b: GeoBox, s: Seg) -> Result<bool> {
    if !box_overlap(box_from(s[0], s[1]), b) {
        return Ok(false);
    }
    if box_contains_point(b, s[0]) || box_contains_point(b, s[1]) {
        return Ok(true);
    }
    for side in box_sides(b) {
        if seg_intersection(side, s)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn box_meets_line(b: GeoBox, l: Line) -> Result<bool> {
    for side in box_sides(b) {
        if seg_line_intersection(side, l)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn closest_on_box(b: GeoBox, p: Point) -> Result<(Point, f64)> {
    if box_contains_point(b, p) {
        return Ok((p, 0.0));
    }
    let [first, rest @ ..] = box_sides(b);
    let mut best = closest_on_seg(first, p)?;
    for side in rest {
        let candidate = closest_on_seg(side, p)?;
        if candidate.1 < best.1 {
            best = candidate;
        }
    }
    Ok(best)
}

/// Point of the box closest to the segment, and the distance between them.
pub fn closest_box_to_seg(b: GeoBox, s: Seg) -> Result<(Point, f64)> {
    if box_meets_seg(b, s)? {
        return Ok((closest_on_seg(s, box_center(b)?)?.0, 0.0));
    }
    let [first, rest @ ..] = box_sides(b);
    let mut best = closest_seg_to_seg(first, s)?;
    for side in rest {
        let candidate = closest_seg_to_seg(side, s)?;
        if candidate.1 < best.1 {
            best = candidate;
        }
    }
    Ok(best)
}
