//! Geometry algorithms for paths, polygons, and circles.
use super::super::math::{div, fge, fgt, fle, flt, fzero, lt, mi, mul, pl};
use super::super::Point;
use super::{
    bounding_box, box_contains, box_overlap, closest_on_seg, closest_seg_to_seg, distance, midpoint,
    point_add, point_eq, pt, seg_contains, seg_intersection, seg_length, Circle, Seg,
};
use pgarbor_common::{PgError, Result, SqlState};

// --- paths and polygons ------------------------------------------------------------------------

/// Sides of a point list; an open list omits the closing side.
fn sides(points: &[Point], closed: bool) -> impl Iterator<Item = Seg> + '_ {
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
            let (sin, cos) = super::super::trig::sin_cos(angle);
            Ok(pt(
                mi(c.center.x, mul(c.radius, cos)?)?,
                pl(c.center.y, mul(c.radius, sin)?)?,
            ))
        })
        .collect()
}
