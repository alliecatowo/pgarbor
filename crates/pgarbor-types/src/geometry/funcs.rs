//! SQL-callable geometry routines, keyed by `pg_proc.prosrc`.
use super::math::*;
use super::ops::{self, Circle, Line, Seg, box_from, pt};
use super::{Geo, GeoBox, Point};
use crate::catalog_data::BuiltinProc;
use crate::context::FuncCtx;
use crate::datum::{Datum, type_mismatch};
use crate::func::{FuncImpl, ScalarFn};
use pgarbor_common::{PgError, Result, SqlState};

fn geo(args: &[Datum], i: usize) -> Result<&Geo> {
    super::io::value(args.get(i).ok_or_else(|| PgError::internal("missing geometric argument"))?)
}

macro_rules! getter {
    ($name:ident, $out:ty, $label:literal, $pattern:pat => $value:expr) => {
        fn $name(args: &[Datum], i: usize) -> Result<$out> {
            match geo(args, i)? {
                $pattern => Ok($value),
                _ => Err(type_mismatch($label, &args[i])),
            }
        }
    };
}
getter!(point, Point, "point", Geo::Point(p) => *p);
getter!(line, Line, "line", Geo::Line { a, b, c } => Line { a: *a, b: *b, c: *c });
getter!(lseg, Seg, "lseg", Geo::Lseg(s) => *s);
getter!(boxv, GeoBox, "box", Geo::Box(b) => *b);
getter!(circle, Circle, "circle", Geo::Circle { center, radius } => Circle { center: *center, radius: *radius });

fn path(args: &[Datum], i: usize) -> Result<(&[Point], bool)> {
    match geo(args, i)? {
        Geo::Path { closed, points } => Ok((points, *closed)),
        _ => Err(type_mismatch("path", &args[i])),
    }
}

fn polygon(args: &[Datum], i: usize) -> Result<&[Point]> {
    match geo(args, i)? {
        Geo::Polygon(points) => Ok(points),
        _ => Err(type_mismatch("polygon", &args[i])),
    }
}

fn float(args: &[Datum], i: usize) -> Result<f64> {
    match args.get(i) {
        Some(Datum::Float8(v)) => Ok(*v),
        _ => Err(PgError::internal("geometry: expected float8 argument")),
    }
}

fn value(g: Geo) -> Datum {
    Datum::Geo(Box::new(g))
}

fn out_point(p: Point) -> Result<Datum> {
    Ok(value(Geo::Point(p)))
}

fn out_maybe_point(p: Option<Point>) -> Result<Datum> {
    Ok(p.map_or(Datum::Null, |p| value(Geo::Point(p))))
}

fn out_lseg(a: Point, b: Point) -> Result<Datum> {
    Ok(value(Geo::Lseg([a, b])))
}

/// A closest point is NULL when its distance is undefined.
fn out_closest((p, distance): (Point, f64)) -> Result<Datum> {
    out_maybe_point((!distance.is_nan()).then_some(p))
}

fn out_box(b: GeoBox) -> Result<Datum> {
    Ok(value(Geo::Box(b)))
}

fn out_circle(center: Point, radius: f64) -> Result<Datum> {
    Ok(value(Geo::Circle { center, radius }))
}

fn out_path(closed: bool, points: Vec<Point>) -> Result<Datum> {
    Ok(value(Geo::Path { closed, points }))
}

fn out_bool(b: bool) -> Result<Datum> {
    Ok(Datum::Bool(b))
}

fn out_float(v: f64) -> Result<Datum> {
    Ok(Datum::Float8(v))
}

fn out_maybe_float(v: Option<f64>) -> Result<Datum> {
    Ok(v.map_or(Datum::Null, Datum::Float8))
}

fn out_count(n: usize) -> Result<Datum> {
    i32::try_from(n)
        .map(Datum::Int4)
        .map_err(|_| PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "too many points requested"))
}

fn map_points(args: &[Datum], f: fn(Point, Point) -> Result<Point>) -> Result<Datum> {
    let (points, closed) = path(args, 0)?;
    let by = point(args, 1)?;
    out_path(closed, points.iter().map(|&p| f(p, by)).collect::<Result<_>>()?)
}

fn box_points(args: &[Datum], f: fn(Point, Point) -> Result<Point>) -> Result<Datum> {
    let b = boxv(args, 0)?;
    let by = point(args, 1)?;
    out_box(box_from(f(b.high, by)?, f(b.low, by)?))
}

fn circle_dist(a: Circle, b: Circle) -> Result<f64> {
    ops::distance(a.center, b.center)
}

fn circles(args: &[Datum], f: fn(Circle, Circle) -> Result<bool>) -> Result<Datum> {
    out_bool(f(circle(args, 0)?, circle(args, 1)?)?)
}

fn areas(args: &[Datum], f: fn(f64, f64) -> bool) -> Result<Datum> {
    out_bool(f(ops::circle_area(circle(args, 0)?)?, ops::circle_area(circle(args, 1)?)?))
}

fn box_areas(args: &[Datum], f: fn(f64, f64) -> bool) -> Result<Datum> {
    out_bool(f(ops::box_area(boxv(args, 0)?)?, ops::box_area(boxv(args, 1)?)?))
}

fn boxes(args: &[Datum], f: fn(GeoBox, GeoBox) -> bool) -> Result<Datum> {
    out_bool(f(boxv(args, 0)?, boxv(args, 1)?))
}

/// Polygon position predicates compare the bounding boxes exactly.
fn polygon_bounds(args: &[Datum], f: fn(GeoBox, GeoBox) -> bool) -> Result<Datum> {
    out_bool(f(ops::bounding_box(polygon(args, 0)?), ops::bounding_box(polygon(args, 1)?)))
}

fn points(args: &[Datum], f: fn(Point, Point) -> bool) -> Result<Datum> {
    out_bool(f(point(args, 0)?, point(args, 1)?))
}

fn segs(args: &[Datum], f: fn(f64, f64) -> bool) -> Result<Datum> {
    out_bool(f(ops::seg_length(lseg(args, 0)?)?, ops::seg_length(lseg(args, 1)?)?))
}

fn point_circle_distance(p: Point, c: Circle) -> Result<Datum> {
    out_float(max(mi(ops::distance(p, c.center)?, c.radius)?, 0.0))
}

fn point_outline_distance(args: &[Datum], p: usize, shape: usize) -> Result<Datum> {
    let (points, closed) = path(args, shape)?;
    out_float(ops::outline_distance(point(args, p)?, points, closed)?.unwrap_or(0.0))
}

fn circle_polygon_distance(c: Circle, points: &[Point]) -> Result<Datum> {
    out_float(max(mi(ops::polygon_distance_to_point(points, c.center)?, c.radius)?, 0.0))
}

pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let function: ScalarFn = lookup_point(proc.prosrc)
        .or_else(|| lookup_line(proc.prosrc))
        .or_else(|| lookup_lseg(proc.prosrc))
        .or_else(|| lookup_close_dist(proc.prosrc))
        .or_else(|| lookup_on_inter(proc))
        .or_else(|| lookup_box(proc.prosrc))
        .or_else(|| lookup_path(proc.prosrc))
        .or_else(|| lookup_poly(proc.prosrc))
        .or_else(|| lookup_circle(proc))?;
    Some(FuncImpl::Scalar(function))
}

fn lookup_point(prosrc: &str) -> Option<ScalarFn> {
    // Points.
    let function: ScalarFn = match prosrc {
        "point_add" => |a, _| out_point(ops::point_add(point(a, 0)?, point(a, 1)?)?),
        "point_sub" => |a, _| out_point(ops::point_sub(point(a, 0)?, point(a, 1)?)?),
        "point_mul" => |a, _| out_point(ops::point_mul(point(a, 0)?, point(a, 1)?)?),
        "point_div" => |a, _| out_point(ops::point_div(point(a, 0)?, point(a, 1)?)?),
        "point_left" => |a, _| points(a, |p, q| flt(p.x, q.x)),
        "point_right" => |a, _| points(a, |p, q| fgt(p.x, q.x)),
        "point_above" => |a, _| points(a, |p, q| fgt(p.y, q.y)),
        "point_below" => |a, _| points(a, |p, q| flt(p.y, q.y)),
        "point_horiz" => |a, _| points(a, |p, q| feq(p.y, q.y)),
        "point_vert" => |a, _| points(a, |p, q| feq(p.x, q.x)),
        "point_eq" => |a, _| points(a, ops::point_eq),
        "point_ne" => |a, _| points(a, |p, q| !ops::point_eq(p, q)),
        "point_distance" => |a, _| out_float(ops::distance(point(a, 0)?, point(a, 1)?)?),
        "point_slope" => |a, _| out_float(ops::slope(point(a, 0)?, point(a, 1)?)?),
        "construct_point" => |a, _| out_point(pt(float(a, 0)?, float(a, 1)?)),
        "points_box" => |a, _| out_box(box_from(point(a, 0)?, point(a, 1)?)),
        "point_box" => |a, _| out_box(box_from(point(a, 0)?, point(a, 0)?)),
        _ => return None,
    };
    Some(function)
}

fn lookup_line(prosrc: &str) -> Option<ScalarFn> {
    // Lines.
    let function: ScalarFn = match prosrc {
        "line_construct_pp" => |a, _| {
            let (p, q) = (point(a, 0)?, point(a, 1)?);
            if ops::point_eq(p, q) {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "invalid line specification: must be two distinct points",
                ));
            }
            Ok(value(ops::line_through(p, q)?))
        },
        "line_intersect" => |a, _| out_bool(ops::line_intersection(line(a, 0)?, line(a, 1)?)?.is_some()),
        "line_parallel" => |a, _| out_bool(ops::line_intersection(line(a, 0)?, line(a, 1)?)?.is_none()),
        "line_perp" => |a, _| out_bool(ops::line_perpendicular(line(a, 0)?, line(a, 1)?)?),
        "line_vertical" => |a, _| out_bool(fzero(line(a, 0)?.b)),
        "line_horizontal" => |a, _| out_bool(fzero(line(a, 0)?.a)),
        "line_eq" => |a, _| out_bool(ops::line_eq(line(a, 0)?, line(a, 1)?)?),
        "line_distance" => |a, _| out_float(ops::line_distance(line(a, 0)?, line(a, 1)?)?),
        "line_interpt" => |a, _| out_maybe_point(ops::line_intersection(line(a, 0)?, line(a, 1)?)?),
        _ => return None,
    };
    Some(function)
}

fn lookup_lseg(prosrc: &str) -> Option<ScalarFn> {
    // Segments.
    let function: ScalarFn = match prosrc {
        "lseg_construct" => |a, _| out_lseg(point(a, 0)?, point(a, 1)?),
        "lseg_length" => |a, _| out_float(ops::seg_length(lseg(a, 0)?)?),
        "lseg_center" => |a, _| {
            let [p, q] = lseg(a, 0)?;
            out_point(ops::midpoint(p, q)?)
        },
        "lseg_intersect" => |a, _| out_bool(ops::seg_intersection(lseg(a, 0)?, lseg(a, 1)?)?.is_some()),
        "lseg_interpt" => |a, _| out_maybe_point(ops::seg_intersection(lseg(a, 0)?, lseg(a, 1)?)?),
        "lseg_parallel" => |a, _| out_bool(ops::seg_parallel(lseg(a, 0)?, lseg(a, 1)?)?),
        "lseg_perp" => |a, _| out_bool(ops::seg_perpendicular(lseg(a, 0)?, lseg(a, 1)?)?),
        "lseg_vertical" => |a, _| {
            let [p, q] = lseg(a, 0)?;
            out_bool(feq(p.x, q.x))
        },
        "lseg_horizontal" => |a, _| {
            let [p, q] = lseg(a, 0)?;
            out_bool(feq(p.y, q.y))
        },
        "lseg_eq" => |a, _| {
            let (s, t) = (lseg(a, 0)?, lseg(a, 1)?);
            out_bool(ops::point_eq(s[0], t[0]) && ops::point_eq(s[1], t[1]))
        },
        "lseg_ne" => |a, _| {
            let (s, t) = (lseg(a, 0)?, lseg(a, 1)?);
            out_bool(!ops::point_eq(s[0], t[0]) || !ops::point_eq(s[1], t[1]))
        },
        "lseg_lt" => |a, _| segs(a, flt),
        "lseg_le" => |a, _| segs(a, fle),
        "lseg_gt" => |a, _| segs(a, fgt),
        "lseg_ge" => |a, _| segs(a, fge),
        "lseg_distance" => |a, _| out_float(ops::closest_seg_to_seg(lseg(a, 0)?, lseg(a, 1)?)?.1),
        _ => return None,
    };
    Some(function)
}

fn lookup_close_dist(prosrc: &str) -> Option<ScalarFn> {
    let function: ScalarFn = match prosrc {
        // Closest points.
        "close_pl" => |a, _| {
            let (p, distance) = ops::closest_on_line(line(a, 1)?, point(a, 0)?)?;
            out_maybe_point(p.filter(|_| !distance.is_nan()))
        },
        "close_ps" => |a, _| out_closest(ops::closest_on_seg(lseg(a, 1)?, point(a, 0)?)?),
        "close_lseg" => |a, _| {
            let (s, t) = (lseg(a, 0)?, lseg(a, 1)?);
            if ops::seg_slope(s)? == ops::seg_slope(t)? {
                return Ok(Datum::Null);
            }
            out_closest(ops::closest_seg_to_seg(t, s)?)
        },
        "close_ls" => |a, _| {
            let (l, s) = (line(a, 0)?, lseg(a, 1)?);
            // A line parallel to the segment has no single closest point.
            if ops::seg_slope(s)? == ops::line_slope(l)? {
                return Ok(Datum::Null);
            }
            out_closest(ops::closest_seg_to_line(s, l)?)
        },
        "close_pb" => |a, _| out_closest(ops::closest_on_box(boxv(a, 1)?, point(a, 0)?)?),
        "close_sb" => |a, _| out_closest(ops::closest_box_to_seg(boxv(a, 1)?, lseg(a, 0)?)?),

        // Distances.
        "dist_pl" => |a, _| out_float(ops::closest_on_line(line(a, 1)?, point(a, 0)?)?.1),
        "dist_lp" => |a, _| out_float(ops::closest_on_line(line(a, 0)?, point(a, 1)?)?.1),
        "dist_ps" => |a, _| out_float(ops::closest_on_seg(lseg(a, 1)?, point(a, 0)?)?.1),
        "dist_sp" => |a, _| out_float(ops::closest_on_seg(lseg(a, 0)?, point(a, 1)?)?.1),
        "dist_sl" => |a, _| out_float(ops::closest_seg_to_line(lseg(a, 0)?, line(a, 1)?)?.1),
        "dist_ls" => |a, _| out_float(ops::closest_seg_to_line(lseg(a, 1)?, line(a, 0)?)?.1),
        "dist_pb" => |a, _| out_float(ops::closest_on_box(boxv(a, 1)?, point(a, 0)?)?.1),
        "dist_bp" => |a, _| out_float(ops::closest_on_box(boxv(a, 0)?, point(a, 1)?)?.1),
        "dist_sb" => |a, _| out_float(ops::closest_box_to_seg(boxv(a, 1)?, lseg(a, 0)?)?.1),
        "dist_bs" => |a, _| out_float(ops::closest_box_to_seg(boxv(a, 0)?, lseg(a, 1)?)?.1),
        "dist_ppath" => |a, _| point_outline_distance(a, 0, 1),
        "dist_pathp" => |a, _| point_outline_distance(a, 1, 0),
        "dist_pc" => |a, _| point_circle_distance(point(a, 0)?, circle(a, 1)?),
        "dist_cpoint" => |a, _| point_circle_distance(point(a, 1)?, circle(a, 0)?),
        "dist_ppoly" => |a, _| out_float(ops::polygon_distance_to_point(polygon(a, 1)?, point(a, 0)?)?),
        "dist_polyp" => |a, _| out_float(ops::polygon_distance_to_point(polygon(a, 0)?, point(a, 1)?)?),
        "dist_cpoly" => |a, _| circle_polygon_distance(circle(a, 0)?, polygon(a, 1)?),
        "dist_polyc" => |a, _| circle_polygon_distance(circle(a, 1)?, polygon(a, 0)?),
        _ => return None,
    };
    Some(function)
}

fn lookup_on_inter(proc: &BuiltinProc) -> Option<ScalarFn> {
    // Containment and intersection across types.
    let function: ScalarFn = match proc.prosrc {
        "on_pl" => |a, _| out_bool(ops::line_contains(line(a, 1)?, point(a, 0)?)?),
        "on_ps" => |a, _| out_bool(ops::seg_contains(lseg(a, 1)?, point(a, 0)?)?),
        "on_pb" => |a, _| out_bool(ops::box_contains_point(boxv(a, 1)?, point(a, 0)?)),
        "box_contain_pt" => |a, _| out_bool(ops::box_contains_point(boxv(a, 0)?, point(a, 1)?)),
        "on_ppath" => |a, _| {
            let (points, closed) = path(a, 1)?;
            out_bool(ops::on_path(point(a, 0)?, points, closed)?)
        },
        "" if proc.oid == 1426 => |a, _| {
            let (points, closed) = path(a, 0)?;
            out_bool(ops::on_path(point(a, 1)?, points, closed)?)
        },
        "on_sl" => |a, _| {
            let ([p, q], l) = (lseg(a, 0)?, line(a, 1)?);
            out_bool(ops::line_contains(l, p)? && ops::line_contains(l, q)?)
        },
        "on_sb" => |a, _| {
            let ([p, q], b) = (lseg(a, 0)?, boxv(a, 1)?);
            out_bool(ops::box_contains_point(b, p) && ops::box_contains_point(b, q))
        },
        "inter_sl" => |a, _| out_bool(ops::seg_line_intersection(lseg(a, 0)?, line(a, 1)?)?.is_some()),
        "inter_sb" => |a, _| out_bool(ops::box_meets_seg(boxv(a, 1)?, lseg(a, 0)?)?),
        "inter_lb" => |a, _| out_bool(ops::box_meets_line(boxv(a, 1)?, line(a, 0)?)?),
        _ => return None,
    };
    Some(function)
}

fn lookup_box(prosrc: &str) -> Option<ScalarFn> {
    // Boxes.
    let function: ScalarFn = match prosrc {
        "box_same" => |a, _| boxes(a, |p, q| ops::point_eq(p.high, q.high) && ops::point_eq(p.low, q.low)),
        "box_overlap" => |a, _| boxes(a, ops::box_overlap),
        "box_contain" => |a, _| boxes(a, ops::box_contains),
        "box_contained" => |a, _| boxes(a, |p, q| ops::box_contains(q, p)),
        "box_left" => |a, _| boxes(a, |p, q| flt(p.high.x, q.low.x)),
        "box_overleft" => |a, _| boxes(a, |p, q| fle(p.high.x, q.high.x)),
        "box_right" => |a, _| boxes(a, |p, q| fgt(p.low.x, q.high.x)),
        "box_overright" => |a, _| boxes(a, |p, q| fge(p.low.x, q.low.x)),
        "box_below" => |a, _| boxes(a, |p, q| flt(p.high.y, q.low.y)),
        "box_overbelow" => |a, _| boxes(a, |p, q| fle(p.high.y, q.high.y)),
        "box_above" => |a, _| boxes(a, |p, q| fgt(p.low.y, q.high.y)),
        "box_overabove" => |a, _| boxes(a, |p, q| fge(p.low.y, q.low.y)),
        "box_below_eq" => |a, _| boxes(a, |p, q| fle(p.high.y, q.low.y)),
        "box_above_eq" => |a, _| boxes(a, |p, q| fge(p.low.y, q.high.y)),
        "box_eq" => |a, _| box_areas(a, feq),
        "box_lt" => |a, _| box_areas(a, flt),
        "box_le" => |a, _| box_areas(a, fle),
        "box_gt" => |a, _| box_areas(a, fgt),
        "box_ge" => |a, _| box_areas(a, fge),
        "box_area" => |a, _| out_float(ops::box_area(boxv(a, 0)?)?),
        "box_width" => |a, _| out_float(ops::box_width(boxv(a, 0)?)?),
        "box_height" => |a, _| out_float(ops::box_height(boxv(a, 0)?)?),
        "box_center" => |a, _| out_point(ops::box_center(boxv(a, 0)?)?),
        "box_distance" => |a, _| {
            let (p, q) = (boxv(a, 0)?, boxv(a, 1)?);
            out_float(ops::distance(ops::box_center(p)?, ops::box_center(q)?)?)
        },
        "box_diagonal" => |a, _| {
            let b = boxv(a, 0)?;
            out_lseg(b.high, b.low)
        },
        "boxes_bound_box" => |a, _| {
            let (p, q) = (boxv(a, 0)?, boxv(a, 1)?);
            out_box(ops::bounding_box(&[p.high, p.low, q.high, q.low]))
        },
        "box_intersect" => |a, _| {
            let (p, q) = (boxv(a, 0)?, boxv(a, 1)?);
            if !ops::box_overlap(p, q) {
                return Ok(Datum::Null);
            }
            out_box(GeoBox {
                high: pt(min(p.high.x, q.high.x), min(p.high.y, q.high.y)),
                low: pt(max(p.low.x, q.low.x), max(p.low.y, q.low.y)),
            })
        },
        "box_add" => |a, _| box_points(a, ops::point_add),
        "box_sub" => |a, _| box_points(a, ops::point_sub),
        "box_mul" => |a, _| box_points(a, ops::point_mul),
        "box_div" => |a, _| box_points(a, ops::point_div),
        "box_poly" => |a, _| {
            let b = boxv(a, 0)?;
            Ok(value(Geo::Polygon(vec![b.low, pt(b.low.x, b.high.y), b.high, pt(b.high.x, b.low.y)])))
        },
        "box_circle" => |a, _| {
            let b = boxv(a, 0)?;
            let center = ops::box_center(b)?;
            out_circle(center, ops::distance(center, b.high)?)
        },
        _ => return None,
    };
    Some(function)
}

fn lookup_path(prosrc: &str) -> Option<ScalarFn> {
    // Paths.
    let function: ScalarFn = match prosrc {
        "path_area" => |a, _| {
            let (points, closed) = path(a, 0)?;
            out_maybe_float(if closed { Some(ops::shoelace_area(points)?) } else { None })
        },
        "path_length" => |a, _| {
            let (points, closed) = path(a, 0)?;
            out_float(ops::path_length(points, closed)?)
        },
        "path_npoints" => |a, _| out_count(path(a, 0)?.0.len()),
        "path_isclosed" => |a, _| out_bool(path(a, 0)?.1),
        "path_isopen" => |a, _| out_bool(!path(a, 0)?.1),
        "path_close" => |a, _| out_path(true, path(a, 0)?.0.to_vec()),
        "path_open" => |a, _| out_path(false, path(a, 0)?.0.to_vec()),
        "path_n_eq" => |a, _| out_bool(path(a, 0)?.0.len() == path(a, 1)?.0.len()),
        "path_n_lt" => |a, _| out_bool(path(a, 0)?.0.len() < path(a, 1)?.0.len()),
        "path_n_le" => |a, _| out_bool(path(a, 0)?.0.len() <= path(a, 1)?.0.len()),
        "path_n_gt" => |a, _| out_bool(path(a, 0)?.0.len() > path(a, 1)?.0.len()),
        "path_n_ge" => |a, _| out_bool(path(a, 0)?.0.len() >= path(a, 1)?.0.len()),
        "path_distance" => |a, _| {
            let ((p, p_closed), (q, q_closed)) = (path(a, 0)?, path(a, 1)?);
            out_maybe_float(ops::outlines_distance(p, p_closed, q, q_closed)?)
        },
        "path_inter" => |a, _| {
            let ((p, p_closed), (q, q_closed)) = (path(a, 0)?, path(a, 1)?);
            let (b, c) = (ops::bounding_box(p), ops::bounding_box(q));
            out_bool(ops::box_overlap(b, c) && ops::outlines_cross(p, p_closed, q, q_closed)?)
        },
        "path_add" => |a, _| {
            let ((p, p_closed), (q, q_closed)) = (path(a, 0)?, path(a, 1)?);
            if p_closed || q_closed {
                return Ok(Datum::Null);
            }
            out_path(false, [p, q].concat())
        },
        "path_add_pt" => |a, _| map_points(a, ops::point_add),
        "path_sub_pt" => |a, _| map_points(a, ops::point_sub),
        "path_mul_pt" => |a, _| map_points(a, ops::point_mul),
        "path_div_pt" => |a, _| map_points(a, ops::point_div),
        "path_poly" => |a, _| {
            let (points, closed) = path(a, 0)?;
            if !closed {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "open path cannot be converted to polygon",
                ));
            }
            Ok(value(Geo::Polygon(points.to_vec())))
        },
        _ => return None,
    };
    Some(function)
}

fn lookup_poly(prosrc: &str) -> Option<ScalarFn> {
    // Polygons.
    let function: ScalarFn = match prosrc {
        "poly_path" => |a, _| out_path(true, polygon(a, 0)?.to_vec()),
        "poly_npoints" => |a, _| out_count(polygon(a, 0)?.len()),
        "poly_box" | "spg_poly_quad_compress" => |a, _| out_box(ops::bounding_box(polygon(a, 0)?)),
        "poly_center" => |a, _| out_point(ops::polygon_circle(polygon(a, 0)?)?.center),
        "poly_circle" => |a, _| {
            let c = ops::polygon_circle(polygon(a, 0)?)?;
            out_circle(c.center, c.radius)
        },
        "poly_left" => |a, _| polygon_bounds(a, |p, q| p.high.x < q.low.x),
        "poly_overleft" => |a, _| polygon_bounds(a, |p, q| p.high.x <= q.high.x),
        "poly_right" => |a, _| polygon_bounds(a, |p, q| p.low.x > q.high.x),
        "poly_overright" => |a, _| polygon_bounds(a, |p, q| p.low.x >= q.low.x),
        "poly_below" => |a, _| polygon_bounds(a, |p, q| p.high.y < q.low.y),
        "poly_overbelow" => |a, _| polygon_bounds(a, |p, q| p.high.y <= q.high.y),
        "poly_above" => |a, _| polygon_bounds(a, |p, q| p.low.y > q.high.y),
        "poly_overabove" => |a, _| polygon_bounds(a, |p, q| p.low.y >= q.low.y),
        "poly_same" => |a, _| out_bool(ops::same_vertices(polygon(a, 0)?, polygon(a, 1)?)),
        "poly_contain" => |a, _| out_bool(ops::polygon_contains(polygon(a, 0)?, polygon(a, 1)?)?),
        "poly_contained" => |a, _| out_bool(ops::polygon_contains(polygon(a, 1)?, polygon(a, 0)?)?),
        "poly_overlap" => |a, _| out_bool(ops::polygon_overlap(polygon(a, 0)?, polygon(a, 1)?)?),
        "poly_contain_pt" => |a, _| out_bool(ops::inside(point(a, 1)?, polygon(a, 0)?)?),
        "pt_contained_poly" => |a, _| out_bool(ops::inside(point(a, 0)?, polygon(a, 1)?)?),
        "poly_distance" => |a, _| {
            let (p, q) = (polygon(a, 0)?, polygon(a, 1)?);
            if ops::polygon_overlap(p, q)? {
                return out_float(0.0);
            }
            out_maybe_float(ops::outlines_distance(p, true, q, true)?)
        },
        _ => return None,
    };
    Some(function)
}

fn lookup_circle(proc: &BuiltinProc) -> Option<ScalarFn> {
    // Circles.
    let function: ScalarFn = match proc.prosrc {
        "cr_circle" => |a, _| out_circle(point(a, 0)?, float(a, 1)?),
        "circle_center" => |a, _| out_point(circle(a, 0)?.center),
        "circle_radius" => |a, _| out_float(circle(a, 0)?.radius),
        "circle_diameter" => |a, _| out_float(mul(circle(a, 0)?.radius, 2.0)?),
        "circle_area" => |a, _| out_float(ops::circle_area(circle(a, 0)?)?),
        "circle_distance" => |a, _| {
            let (c, d) = (circle(a, 0)?, circle(a, 1)?);
            out_float(max(mi(circle_dist(c, d)?, pl(c.radius, d.radius)?)?, 0.0))
        },
        "circle_contain_pt" => |a, _| {
            let (c, p) = (circle(a, 0)?, point(a, 1)?);
            out_bool(ops::distance(c.center, p)? <= c.radius)
        },
        "pt_contained_circle" => |a, _| {
            let (p, c) = (point(a, 0)?, circle(a, 1)?);
            out_bool(ops::distance(c.center, p)? <= c.radius)
        },
        "circle_same" => |a, _| {
            circles(a, |c, d| {
                let radius = (c.radius.is_nan() && d.radius.is_nan()) || feq(c.radius, d.radius);
                Ok(radius && ops::point_eq(c.center, d.center))
            })
        },
        "circle_overlap" => |a, _| circles(a, |c, d| Ok(fle(circle_dist(c, d)?, pl(c.radius, d.radius)?))),
        "circle_contain" => |a, _| circles(a, |c, d| Ok(fle(circle_dist(c, d)?, mi(c.radius, d.radius)?))),
        "circle_contained" => |a, _| circles(a, |c, d| Ok(fle(circle_dist(c, d)?, mi(d.radius, c.radius)?))),
        "circle_left" => |a, _| circles(a, |c, d| Ok(flt(pl(c.center.x, c.radius)?, mi(d.center.x, d.radius)?))),
        "circle_overleft" => |a, _| circles(a, |c, d| Ok(fle(pl(c.center.x, c.radius)?, pl(d.center.x, d.radius)?))),
        "circle_right" => |a, _| circles(a, |c, d| Ok(fgt(mi(c.center.x, c.radius)?, pl(d.center.x, d.radius)?))),
        "circle_overright" => |a, _| circles(a, |c, d| Ok(fge(mi(c.center.x, c.radius)?, mi(d.center.x, d.radius)?))),
        "circle_below" => |a, _| circles(a, |c, d| Ok(flt(pl(c.center.y, c.radius)?, mi(d.center.y, d.radius)?))),
        "circle_overbelow" => |a, _| circles(a, |c, d| Ok(fle(pl(c.center.y, c.radius)?, pl(d.center.y, d.radius)?))),
        "circle_above" => |a, _| circles(a, |c, d| Ok(fgt(mi(c.center.y, c.radius)?, pl(d.center.y, d.radius)?))),
        "circle_overabove" => |a, _| circles(a, |c, d| Ok(fge(mi(c.center.y, c.radius)?, mi(d.center.y, d.radius)?))),
        "circle_eq" => |a, _| areas(a, feq),
        "circle_ne" => |a, _| areas(a, fne),
        "circle_lt" => |a, _| areas(a, flt),
        "circle_le" => |a, _| areas(a, fle),
        "circle_gt" => |a, _| areas(a, fgt),
        "circle_ge" => |a, _| areas(a, fge),
        "circle_add_pt" => |a, _| {
            let (c, p) = (circle(a, 0)?, point(a, 1)?);
            out_circle(ops::point_add(c.center, p)?, c.radius)
        },
        "circle_sub_pt" => |a, _| {
            let (c, p) = (circle(a, 0)?, point(a, 1)?);
            out_circle(ops::point_sub(c.center, p)?, c.radius)
        },
        "circle_mul_pt" => |a, _| {
            let (c, p) = (circle(a, 0)?, point(a, 1)?);
            out_circle(ops::point_mul(c.center, p)?, mul(c.radius, hypot(p.x, p.y)?)?)
        },
        "circle_div_pt" => |a, _| {
            let (c, p) = (circle(a, 0)?, point(a, 1)?);
            out_circle(ops::point_div(c.center, p)?, div(c.radius, hypot(p.x, p.y)?)?)
        },
        "circle_box" => |a, _| {
            let c = circle(a, 0)?;
            let delta = div(c.radius, std::f64::consts::SQRT_2)?;
            out_box(GeoBox {
                high: pt(pl(c.center.x, delta)?, pl(c.center.y, delta)?),
                low: pt(mi(c.center.x, delta)?, mi(c.center.y, delta)?),
            })
        },
        "circle_poly" => |a, _: &FuncCtx| {
            let npts = match a.first() {
                Some(Datum::Int4(n)) => *n,
                _ => return Err(PgError::internal("circle_poly: expected int4")),
            };
            Ok(value(Geo::Polygon(ops::circle_polygon(npts, circle(a, 1)?)?)))
        },
        // polygon(circle) is polygon(12, circle).
        "" if proc.oid == 1544 => |a, _| Ok(value(Geo::Polygon(ops::circle_polygon(12, circle(a, 0)?)?))),
        _ => return None,
    };
    Some(function)
}
