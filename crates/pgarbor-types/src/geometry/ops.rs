//! Geometry algorithms.
use super::math::*;
use super::{Geo, GeoBox, Point};
use pgarbor_common::{PgError, Result, SqlState};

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

// --- paths and polygons ------------------------------------------------------------------------

/// Sides of a point list; an open list omits the closing side.
pub fn sides(points: &[Point], closed: bool) -> impl Iterator<Item = Seg> + '_ {
    let n = points.len();
    let start = usize::from(!closed);
    (start..n).map(move |i| [points[if i == 0 { n - 1 } else { i - 1 }], points[i]])
}

/// Winding-number test: is `p` inside or on the outline?
pub fn inside(p: Point, points: &[Point]) -> Result<bool> {
    let mut relative = Vec::with_capacity(points.len() + 1);
    for q in points {
        relative.push(pt(mi(q.x, p.x)?, mi(q.y, p.y)?));
    }
    let Some(&first) = relative.first() else { return Ok(false) };
    relative.push(first);
    let mut total = 0i64;
    for pair in relative.windows(2) {
        match crossing(pair[1], pair[0])? {
            Some(n) => total += i64::from(n),
            None => return Ok(true),
        }
    }
    Ok(total != 0)
}

/// Contribution of one side to the winding number; `None` when the origin is on the side.
fn crossing(p: Point, prev: Point) -> Result<Option<i32>> {
    let Point { x, y } = p;
    if fzero(y) {
        if fzero(x) {
            return Ok(None);
        }
        if fgt(x, 0.0) {
            if fzero(prev.y) {
                return Ok(fgt(prev.x, 0.0).then_some(0));
            }
            return Ok(Some(if flt(prev.y, 0.0) { 1 } else { -1 }));
        }
        if fzero(prev.y) {
            return Ok(flt(prev.x, 0.0).then_some(0));
        }
        return Ok(Some(0));
    }
    let sign = if fgt(y, 0.0) { 1 } else { -1 };
    if fzero(prev.y) {
        return Ok(Some(if flt(prev.x, 0.0) { 0 } else { sign }));
    }
    if (sign < 0 && flt(prev.y, 0.0)) || (sign > 0 && fgt(prev.y, 0.0)) {
        return Ok(Some(0));
    }
    if fge(x, 0.0) && fgt(prev.x, 0.0) {
        return Ok(Some(2 * sign));
    }
    if flt(x, 0.0) && fle(prev.x, 0.0) {
        return Ok(Some(0));
    }
    let z = mi(mul(mi(x, prev.x)?, y)?, mul(mi(y, prev.y)?, x)?)?;
    if fzero(z) {
        return Ok(None);
    }
    Ok(Some(if (sign < 0 && flt(z, 0.0)) || (sign > 0 && fgt(z, 0.0)) { 0 } else { 2 * sign }))
}

/// Is `p` on the path? A closed path includes its interior.
pub fn on_path(p: Point, points: &[Point], closed: bool) -> Result<bool> {
    if closed {
        return inside(p, points);
    }
    for side in sides(points, false) {
        if seg_contains(side, p)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Distance from a point to the outline; `None` if there is no side.
pub fn outline_distance(p: Point, points: &[Point], closed: bool) -> Result<Option<f64>> {
    let mut best: Option<f64> = None;
    for side in sides(points, closed) {
        let d = closest_on_seg(side, p)?.1;
        if best.is_none_or(|b| lt(d, b)) {
            best = Some(d);
        }
    }
    Ok(best)
}

pub fn polygon_distance_to_point(points: &[Point], p: Point) -> Result<f64> {
    if inside(p, points)? {
        return Ok(0.0);
    }
    Ok(outline_distance(p, points, true)?.unwrap_or(0.0))
}

/// Work bound for the pairwise side algorithms on user-supplied outlines.
fn check_pairs(a: usize, b: usize) -> Result<()> {
    if a.saturating_mul(b) > 50_000_000 {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "too many points requested"));
    }
    Ok(())
}

/// Distance between two outlines; `None` if either has no side.
pub fn outlines_distance(a: &[Point], a_closed: bool, b: &[Point], b_closed: bool) -> Result<Option<f64>> {
    check_pairs(a.len(), b.len())?;
    let mut best: Option<f64> = None;
    for s in sides(a, a_closed) {
        for t in sides(b, b_closed) {
            let d = closest_seg_to_seg(s, t)?.1;
            if best.is_none_or(|m| lt(d, m)) {
                best = Some(d);
            }
        }
    }
    Ok(best)
}

pub fn outlines_cross(a: &[Point], a_closed: bool, b: &[Point], b_closed: bool) -> Result<bool> {
    check_pairs(a.len(), b.len())?;
    for s in sides(a, a_closed) {
        for t in sides(b, b_closed) {
            if seg_intersection(s, t)?.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub fn path_length(points: &[Point], closed: bool) -> Result<f64> {
    sides(points, closed).try_fold(0.0, |sum, s| pl(sum, seg_length(s)?))
}

pub fn shoelace_area(points: &[Point]) -> Result<f64> {
    let n = points.len();
    let mut area = 0.0;
    for i in 0..n {
        let (p, q) = (points[i], points[(i + 1) % n]);
        area = pl(area, mul(p.x, q.y)?)?;
        area = mi(area, mul(p.y, q.x)?)?;
    }
    div(area.abs(), 2.0)
}

/// Same vertices in the same cyclic order, in either direction.
pub fn same_vertices(a: &[Point], b: &[Point]) -> bool {
    let n = a.len();
    if n != b.len() {
        return false;
    }
    let Some(&first) = a.first() else { return true };
    (0..n).filter(|&i| point_eq(b[i], first)).any(|i| {
        (1..n).all(|k| point_eq(a[k], b[(i + k) % n])) || (1..n).all(|k| point_eq(a[k], b[(i + n - k) % n]))
    })
}

/// Recursion state for polygon containment: a step budget keeps adversarial outlines bounded.
struct Containment<'a> {
    outline: &'a [Point],
    budget: u32,
}

impl Containment<'_> {
    /// Does the segment `t` lie within the polygon, considering sides from `start` on?
    fn segment(&mut self, t: Seg, start: usize, depth: u32) -> Result<bool> {
        let n = self.outline.len();
        if depth > 2_000 {
            return Err(PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded"));
        }
        let mut result = true;
        let mut crossed = false;
        let mut previous = self.outline[if start == 0 { n - 1 } else { start - 1 }];
        let mut i = start;
        while i < n && result {
            self.budget = self.budget.checked_sub(1).ok_or_else(|| {
                PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "too many points requested")
            })?;
            let side = [previous, self.outline[i]];
            if seg_contains(side, t[0])? {
                if seg_contains(side, t[1])? {
                    return Ok(true);
                }
                result = self.touching(t[0], t[1], side, i + 1, depth)?;
            } else if seg_contains(side, t[1])? {
                result = self.touching(t[1], t[0], side, i + 1, depth)?;
            } else if let Some(p) = seg_intersection(t, side)? {
                crossed = true;
                result = self.segment([t[0], p], i + 1, depth + 1)?;
                if result {
                    result = self.segment([t[1], p], i + 1, depth + 1)?;
                }
            }
            previous = side[1];
            i += 1;
        }
        if result && !crossed {
            result = inside(midpoint(t[0], t[1])?, self.outline)?;
        }
        Ok(result)
    }

    /// `a` lies on `side`; `b` does not.
    fn touching(&mut self, a: Point, b: Point, side: Seg, start: usize, depth: u32) -> Result<bool> {
        let t = [a, b];
        let next = if point_eq(a, side[0]) {
            seg_contains(t, side[1])?.then_some(side[1])
        } else if point_eq(a, side[1]) {
            seg_contains(t, side[0])?.then_some(side[0])
        } else if seg_contains(t, side[0])? {
            Some(side[0])
        } else if seg_contains(t, side[1])? {
            Some(side[1])
        } else {
            None
        };
        match next {
            Some(p) => self.segment([b, p], start, depth + 1),
            None => Ok(true),
        }
    }
}

pub fn polygon_contains(a: &[Point], b: &[Point]) -> Result<bool> {
    if a.is_empty() || !box_contains(bounding_box(a), bounding_box(b)) {
        return Ok(false);
    }
    check_pairs(a.len(), b.len())?;
    let mut state = Containment { outline: a, budget: 10_000_000 };
    for side in sides(b, true) {
        if !state.segment(side, 0, 0)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn polygon_overlap(a: &[Point], b: &[Point]) -> Result<bool> {
    if !box_overlap(bounding_box(a), bounding_box(b)) {
        return Ok(false);
    }
    if outlines_cross(a, true, b, true)? {
        return Ok(true);
    }
    Ok(match (a.first(), b.first()) {
        (Some(&p), Some(&q)) => inside(p, b)? || inside(q, a)?,
        _ => false,
    })
}

/// Mean vertex and mean vertex distance.
pub fn polygon_circle(points: &[Point]) -> Result<Circle> {
    let n = points.len() as f64;
    let sum = points.iter().try_fold(Point::default(), |sum, &p| point_add(sum, p))?;
    let center = pt(div(sum.x, n)?, div(sum.y, n)?);
    let total = points.iter().try_fold(0.0, |total, &p| pl(total, distance(p, center)?))?;
    Ok(Circle { center, radius: div(total, n)? })
}

// --- circles -----------------------------------------------------------------------------------

pub fn circle_area(c: Circle) -> Result<f64> {
    mul(mul(c.radius, c.radius)?, std::f64::consts::PI)
}

pub fn circle_polygon(npts: i32, c: Circle) -> Result<Vec<Point>> {
    if fzero(c.radius) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "cannot convert circle with radius zero to polygon",
        ));
    }
    if npts < 2 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "must request at least 2 points"));
    }
    if npts > 4_000_000 {
        return Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "too many points requested"));
    }
    let step = div(2.0 * std::f64::consts::PI, f64::from(npts))?;
    (0..npts)
        .map(|i| {
            let angle = mul(f64::from(i), step)?;
            let (sin, cos) = super::trig::sin_cos(angle);
            Ok(pt(
                mi(c.center.x, mul(c.radius, cos)?)?,
                pl(c.center.y, mul(c.radius, sin)?)?,
            ))
        })
        .collect()
}
