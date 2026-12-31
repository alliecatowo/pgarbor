//! `time` and `timetz` scalar function implementations for `datetime::time`.
use super::*;

// ---------------------------------------------------------------------------------------------
// time procs
// ---------------------------------------------------------------------------------------------

macro_rules! time_cmp_fn {
    ($name:ident, $op:tt) => {
        pub(super) fn $name(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
            let a = arg_time(args, 0)?;
            let b = arg_time(args, 1)?;
            Ok(Datum::Bool(a $op b))
        }
    };
}

time_cmp_fn!(time_eq, ==);
time_cmp_fn!(time_ne, !=);
time_cmp_fn!(time_lt, <);
time_cmp_fn!(time_le, <=);
time_cmp_fn!(time_gt, >);
time_cmp_fn!(time_ge, >=);

pub(super) fn time_cmp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg_time(args, 0)?;
    let b = arg_time(args, 1)?;
    let r: i32 = a.cmp(&b) as i32;
    Ok(Datum::Int4(r))
}

pub(super) fn time_larger(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg_time(args, 0)?;
    let b = arg_time(args, 1)?;
    Ok(Datum::Time(if a > b { a } else { b }))
}

pub(super) fn time_smaller(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg_time(args, 0)?;
    let b = arg_time(args, 1)?;
    Ok(Datum::Time(if a < b { a } else { b }))
}

pub(super) fn time_hash(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let t = arg_time(args, 0)?;
    Ok(Datum::Int4(hashint8_u32(t)? as i32))
}

pub(super) fn time_hash_extended(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let t = arg_time(args, 0)?;
    let seed = arg_int8(args, 1)?;
    Ok(Datum::Int8(hashint8_extended(t, seed)? as i64))
}

pub(super) fn time_pl_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let t = arg_time(args, 0)?;
    let span = arg_interval(args, 1)?;
    Ok(Datum::Time(shift_time(t, span, true)?))
}

pub(super) fn time_mi_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let t = arg_time(args, 0)?;
    let span = arg_interval(args, 1)?;
    Ok(Datum::Time(shift_time(t, span, false)?))
}

pub(super) fn time_mi_time(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let t1 = arg_time(args, 0)?;
    let t2 = arg_time(args, 1)?;
    Ok(Datum::Interval(Interval::new(0, 0, t1.wrapping_sub(t2))))
}

pub(super) fn time_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let t = arg_time(args, 0)?;
    Ok(Datum::Interval(Interval::new(0, 0, t)))
}

pub(super) fn time_timetz(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let t = arg_time(args, 0)?;
    let now = ctx.io_ctx().now;
    let zone = session_offset_west(&ctx.io.time_zone, now, t)?;
    Ok(Datum::TimeTz(t, zone))
}

pub(super) fn in_range_time_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let val = arg_time(args, 0)?;
    let base = arg_time(args, 1)?;
    let offset = arg_interval(args, 2)?;
    let sub = arg_bool(args, 3)?;
    let less = arg_bool(args, 4)?;
    // Month and day fields are ignored; a negative (or -infinity) offset is an error.
    if offset.micros < 0 {
        return Err(PgError::new(
            SqlState(*b"22013"),
            "invalid preceding or following size in window function",
        ));
    }
    // Non-wrapping arithmetic (PG); an overflowing sum is treated as "beyond the end".
    let sum = if sub {
        base.wrapping_sub(offset.micros)
    } else {
        match base.checked_add(offset.micros) {
            Some(s) => s,
            None => return Ok(Datum::Bool(less)),
        }
    };
    Ok(Datum::Bool(if less { val <= sum } else { val >= sum }))
}

pub(super) fn make_time(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let hour = arg_int4(args, 0)?;
    let min = arg_int4(args, 1)?;
    let sec = arg_f64(args, 2)?;
    if float_time_overflows(hour, min, sec) {
        let padded = {
            let s = c_fmt_g(sec);
            if s.len() >= 2 {
                s
            } else {
                format!("0{s}")
            }
        };
        return Err(PgError::new(
            SqlState::DATETIME_FIELD_OVERFLOW,
            format!("time field value out of range: {}:{:02}:{}", hour, min, padded),
        ));
    }
    let total = ((i64::from(hour) * 60 + i64::from(min)) * 60) * USECS_PER_SEC
        + rint(sec * USECS_PER_SEC as f64) as i64;
    Ok(Datum::Time(total))
}

pub(super) fn interval_pl_time(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let span = arg_interval(args, 0)?;
    let t = arg_time(args, 1)?;
    Ok(Datum::Time(shift_time(t, span, true)?))
}

// ---------------------------------------------------------------------------------------------
// timetz procs
// ---------------------------------------------------------------------------------------------

macro_rules! timetz_cmp_fn {
    ($name:ident, $op:tt) => {
        pub(super) fn $name(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
            let (t1, z1) = arg_timetz(args, 0)?;
            let (t2, z2) = arg_timetz(args, 1)?;
            Ok(Datum::Bool(timetz_cmp_internal(t1, z1, t2, z2) $op 0))
        }
    };
}

timetz_cmp_fn!(timetz_eq, ==);
timetz_cmp_fn!(timetz_ne, !=);
timetz_cmp_fn!(timetz_lt, <);
timetz_cmp_fn!(timetz_le, <=);
timetz_cmp_fn!(timetz_gt, >);
timetz_cmp_fn!(timetz_ge, >=);

pub(super) fn timetz_cmp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (t1, z1) = arg_timetz(args, 0)?;
    let (t2, z2) = arg_timetz(args, 1)?;
    Ok(Datum::Int4(timetz_cmp_internal(t1, z1, t2, z2)))
}

pub(super) fn timetz_larger(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (t1, z1) = arg_timetz(args, 0)?;
    let (t2, z2) = arg_timetz(args, 1)?;
    if timetz_cmp_internal(t1, z1, t2, z2) > 0 {
        Ok(Datum::TimeTz(t1, z1))
    } else {
        Ok(Datum::TimeTz(t2, z2))
    }
}

pub(super) fn timetz_smaller(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (t1, z1) = arg_timetz(args, 0)?;
    let (t2, z2) = arg_timetz(args, 1)?;
    if timetz_cmp_internal(t1, z1, t2, z2) < 0 {
        Ok(Datum::TimeTz(t1, z1))
    } else {
        Ok(Datum::TimeTz(t2, z2))
    }
}

pub(super) fn timetz_hash(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (t, z) = arg_timetz(args, 0)?;
    let h = hashint8_u32(t)? ^ compare::pg_hash_uint32(z as u32)?;
    Ok(Datum::Int4(h as i32))
}

pub(super) fn timetz_hash_extended(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (t, z) = arg_timetz(args, 0)?;
    let seed = arg_int8(args, 1)?;
    let h = hashint8_extended(t, seed)? ^ compare::pg_hash_uint32_extended(z as u32, seed as u64)?;
    Ok(Datum::Int8(h as i64))
}

pub(super) fn timetz_pl_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (t, z) = arg_timetz(args, 0)?;
    let span = arg_interval(args, 1)?;
    Ok(Datum::TimeTz(shift_time(t, span, true)?, z))
}

pub(super) fn timetz_mi_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (t, z) = arg_timetz(args, 0)?;
    let span = arg_interval(args, 1)?;
    Ok(Datum::TimeTz(shift_time(t, span, false)?, z))
}

pub(super) fn timetz_time(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (t, _z) = arg_timetz(args, 0)?;
    Ok(Datum::Time(t))
}

pub(super) fn in_range_timetz_interval(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (vt, vz) = arg_timetz(args, 0)?;
    let (bt, bz) = arg_timetz(args, 1)?;
    let offset = arg_interval(args, 2)?;
    let sub = arg_bool(args, 3)?;
    let less = arg_bool(args, 4)?;
    if offset.micros < 0 {
        return Err(PgError::new(
            SqlState(*b"22013"),
            "invalid preceding or following size in window function",
        ));
    }
    let sum_t = if sub {
        bt.wrapping_sub(offset.micros)
    } else {
        match bt.checked_add(offset.micros) {
            Some(s) => s,
            None => return Ok(Datum::Bool(less)),
        }
    };
    let c = timetz_cmp_internal(vt, vz, sum_t, bz);
    Ok(Datum::Bool(if less { c <= 0 } else { c >= 0 }))
}

pub(super) fn interval_pl_timetz(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let span = arg_interval(args, 0)?;
    let (t, z) = arg_timetz(args, 1)?;
    Ok(Datum::TimeTz(shift_time(t, span, true)?, z))
}
