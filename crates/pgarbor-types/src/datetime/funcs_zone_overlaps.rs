//! `AT TIME ZONE`, zone-aware interval arithmetic, and `OVERLAPS` for `datetime::funcs`.
use super::{
    arg, dt2local, interval_arg, is_inf_ts, local_to_utc_session, text_arg, timetz_arg, ts_arg,
    ZoneRef,
};
use crate::context::{FuncCtx, TimeZoneSetting, TzAbbrevSet};
use crate::datetime::timestamp::{timestamp_add_interval, tz_add_interval};
use crate::datetime::tz::{self, ZoneSpec};
use crate::datetime::{interval, USECS_PER_DAY, USECS_PER_SEC};
use crate::datum::{type_mismatch, Datum, Interval, TypeId};
use pgarbor_common::{PgError, Result, SqlState};

// ---------------------------------------------------------------------------------------------
// Time zone name resolution (AT TIME ZONE)
// ---------------------------------------------------------------------------------------------

pub(super) fn bad_zone(name: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("time zone \"{name}\" not recognized"))
}

/// A resolved AT TIME ZONE argument.
pub(super) enum NamedZone {
    /// Fixed offset in seconds EAST of UTC.
    Fixed(i32),
    Region(String, TzAbbrevSet),
}

impl NamedZone {
    pub(super) fn as_ref(&self) -> ZoneRef<'_> {
        match self {
            NamedZone::Fixed(east) => ZoneRef::Fixed(*east),
            NamedZone::Region(word, set) => ZoneRef::Region(word, *set),
        }
    }
}

/// Resolve a zone name / abbreviation / POSIX spec.
pub(super) fn resolve_zone_name(name: &str, ctx: &FuncCtx) -> Result<NamedZone> {
    let lower = name.to_ascii_lowercase();
    let set = ctx.io.timezone_abbreviations;
    match tz::lookup_zone_in_set(&ctx.io.time_zone, set, &lower)? {
        Ok(ZoneSpec::Fixed { secs_east, .. }) => Ok(NamedZone::Fixed(secs_east)),
        Ok(ZoneSpec::Region(word)) => Ok(NamedZone::Region(word, set)),
        // Abbreviations and zone names match in any case. A POSIX rule is looked up as written once
        // no name matches it; its J and M markers are read in either case.
        Err(_) => match tz::lookup_zone_in_set(&ctx.io.time_zone, set, name)? {
            Ok(ZoneSpec::Fixed { secs_east, .. }) => Ok(NamedZone::Fixed(secs_east)),
            Ok(ZoneSpec::Region(word)) => Ok(NamedZone::Region(word, set)),
            Err(_) => Err(bad_zone(name)),
        },
    }
}

/// Seconds of a finite, month/day-free interval used as a time zone (ISO sign: positive = east).
fn izone_secs(iv: &Interval, ctx: &FuncCtx) -> Result<i64> {
    let shown = || interval::output(&ctx.io_ctx(), TypeId::INTERVAL, &Datum::Interval(*iv)).unwrap_or_default();
    if iv.is_infinite() {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("interval time zone \"{}\" must be finite", shown()),
        ));
    }
    if iv.months != 0 || iv.days != 0 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("interval time zone \"{}\" must not include months or days", shown()),
        ));
    }
    Ok(iv.micros / USECS_PER_SEC)
}

pub(super) fn timestamp_zone(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ts = ts_arg(args, 1)?;
    if is_inf_ts(ts) {
        return Ok(Datum::TimestampTz(ts));
    }
    let east = resolve_zone_name(text_arg(args, 0)?, ctx)?.as_ref().east_at_local(ts)?;
    Ok(Datum::TimestampTz(dt2local(ts, i64::from(east))?))
}

pub(super) fn timestamp_izone(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let iv = interval_arg(args, 0)?;
    let ts = ts_arg(args, 1)?;
    if is_inf_ts(ts) {
        return Ok(Datum::TimestampTz(ts));
    }
    let east = izone_secs(&iv, ctx)?;
    Ok(Datum::TimestampTz(dt2local(ts, east)?))
}

pub(super) fn timestamptz_zone(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ts = ts_arg(args, 1)?;
    if is_inf_ts(ts) {
        return Ok(Datum::Timestamp(ts));
    }
    let east = resolve_zone_name(text_arg(args, 0)?, ctx)?.as_ref().east_at_utc(ts)?;
    Ok(Datum::Timestamp(dt2local(ts, -i64::from(east))?))
}

pub(super) fn timestamptz_izone(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let iv = interval_arg(args, 0)?;
    let ts = ts_arg(args, 1)?;
    if is_inf_ts(ts) {
        return Ok(Datum::Timestamp(ts));
    }
    let east = izone_secs(&iv, ctx)?;
    Ok(Datum::Timestamp(dt2local(ts, -east)?))
}

/// New time-of-day and zone for `timetz AT TIME ZONE` (both zones in seconds WEST).
fn timetz_shift(time: i64, old_west: i32, new_west: i64) -> Datum {
    let shifted = i128::from(time) + (i128::from(old_west) - i128::from(new_west)) * i128::from(USECS_PER_SEC);
    let t = shifted.rem_euclid(i128::from(USECS_PER_DAY)) as i64;
    // Zones are bounded well inside i32 for any sane input; clamp defensively.
    let z = new_west.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    Datum::TimeTz(t, z)
}

pub(super) fn timetz_zone(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (time, zone) = timetz_arg(args, 1)?;
    let named = resolve_zone_name(text_arg(args, 0)?, ctx)?;
    let east = named.as_ref().east_at_utc(ctx.session.transaction_timestamp())?;
    Ok(timetz_shift(time, zone, -i64::from(east)))
}

pub(super) fn timetz_izone(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let iv = interval_arg(args, 0)?;
    let (time, zone) = timetz_arg(args, 1)?;
    let east = izone_secs(&iv, ctx)?;
    Ok(timetz_shift(time, zone, -east))
}

pub(super) fn timestamp_at_local(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ts = ts_arg(args, 0)?;
    Ok(Datum::TimestampTz(local_to_utc_session(ctx, ts)?))
}

pub(super) fn timestamptz_at_local(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ts = ts_arg(args, 0)?;
    if is_inf_ts(ts) {
        return Ok(Datum::Timestamp(ts));
    }
    let east = tz::offset_at_utc(&ctx.io.time_zone, ts)?;
    Ok(Datum::Timestamp(dt2local(ts, -i64::from(east))?))
}

pub(super) fn timetz_at_local(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (time, zone) = timetz_arg(args, 0)?;
    let east = tz::offset_at_utc(&ctx.io.time_zone, ctx.session.transaction_timestamp())?;
    Ok(timetz_shift(time, zone, -i64::from(east)))
}

// ---------------------------------------------------------------------------------------------
// date_add / date_subtract with a zone
// ---------------------------------------------------------------------------------------------

pub(crate) fn interval_zone(name: &str, ctx: &FuncCtx) -> Result<TimeZoneSetting> {
    Ok(match resolve_zone_name(name, ctx)? {
        NamedZone::Fixed(secs_east) => TimeZoneSetting::Fixed { name: name.to_string(), secs_east },
        // Interval arithmetic follows the zone behind an abbreviation, not the abbreviation.
        NamedZone::Region(word, set) => TimeZoneSetting::Named(tz::region_zone_name_in(set, &word).to_string()),
    })
}

pub(super) fn timestamptz_pl_interval_at_zone(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ts = ts_arg(args, 0)?;
    let iv = interval_arg(args, 1)?;
    let zone = interval_zone(text_arg(args, 2)?, ctx)?;
    Ok(Datum::TimestampTz(tz_add_interval(&zone, ts, &iv)?))
}

pub(super) fn timestamptz_mi_interval_at_zone(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let ts = ts_arg(args, 0)?;
    let iv = interval_arg(args, 1)?;
    let zone = interval_zone(text_arg(args, 2)?, ctx)?;
    Ok(Datum::TimestampTz(tz_add_interval(&zone, ts, &interval::neg(&iv)?)?))
}

// ---------------------------------------------------------------------------------------------
// OVERLAPS
// ---------------------------------------------------------------------------------------------

/// SQL-standard OVERLAPS with PG's NULL handling (`overlaps_timestamp` and friends).
fn overlaps_core<T: Ord + Copy>(
    ts1: Option<T>,
    te1: Option<T>,
    ts2: Option<T>,
    te2: Option<T>,
) -> Option<bool> {
    // Normalize one interval: (start, optional end) with start <= end when both are present.
    fn normalize<T: Ord + Copy>(ts: Option<T>, te: Option<T>) -> Option<(T, Option<T>)> {
        match (ts, te) {
            (None, None) => None,
            (None, Some(e)) => Some((e, None)),
            (Some(s), None) => Some((s, None)),
            (Some(s), Some(e)) => {
                if s > e {
                    Some((e, Some(s)))
                } else {
                    Some((s, Some(e)))
                }
            }
        }
    }
    let (s1, e1) = normalize(ts1, te1)?;
    let (s2, e2) = normalize(ts2, te2)?;
    if s1 > s2 {
        let e2 = e2?;
        if s1 < e2 {
            return Some(true);
        }
        e1?;
        Some(false)
    } else if s1 < s2 {
        let e1 = e1?;
        if s2 < e1 {
            return Some(true);
        }
        e2?;
        Some(false)
    } else if e1.is_none() || e2.is_none() {
        None
    } else {
        Some(true)
    }
}

fn opt_i64(d: &Datum) -> Result<Option<i64>> {
    match d {
        Datum::Null => Ok(None),
        Datum::Timestamp(v) | Datum::TimestampTz(v) | Datum::Time(v) => Ok(Some(*v)),
        other => Err(type_mismatch("timestamp/time", other)),
    }
}

fn opt_timetz(d: &Datum) -> Result<Option<(i64, i32)>> {
    match d {
        Datum::Null => Ok(None),
        // Primary order is the GMT-equivalent time, then the zone.
        Datum::TimeTz(t, z) => Ok(Some((t.saturating_add(i64::from(*z) * USECS_PER_SEC), *z))),
        other => Err(type_mismatch("timetz", other)),
    }
}

fn bool_or_null(r: Option<bool>) -> Datum {
    match r {
        Some(b) => Datum::Bool(b),
        None => Datum::Null,
    }
}

pub(super) fn overlaps_timestamp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let r = overlaps_core(
        opt_i64(arg(args, 0)?)?,
        opt_i64(arg(args, 1)?)?,
        opt_i64(arg(args, 2)?)?,
        opt_i64(arg(args, 3)?)?,
    );
    Ok(bool_or_null(r))
}

pub(super) fn overlaps_time(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    overlaps_timestamp(args, _ctx)
}

pub(super) fn overlaps_timetz(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let r = overlaps_core(
        opt_timetz(arg(args, 0)?)?,
        opt_timetz(arg(args, 1)?)?,
        opt_timetz(arg(args, 2)?)?,
        opt_timetz(arg(args, 3)?)?,
    );
    Ok(bool_or_null(r))
}

/// `start + span` for the SQL-language OVERLAPS variants (NULL in, NULL out).
fn overlaps_end(start: &Datum, span: &Datum, ctx: &FuncCtx) -> Result<Datum> {
    let iv = match span {
        Datum::Null => return Ok(Datum::Null),
        Datum::Interval(iv) => *iv,
        other => return Err(type_mismatch("interval", other)),
    };
    match start {
        Datum::Null => Ok(Datum::Null),
        Datum::Timestamp(ts) => Ok(Datum::Timestamp(timestamp_add_interval(*ts, &iv)?)),
        Datum::TimestampTz(ts) => {
            let args = [Datum::TimestampTz(*ts), Datum::Interval(iv)];
            // timestamptz_pl_interval (oid 1189): months/days in the session zone.
            crate::func::call(1189, &args, ctx)
        }
        Datum::Time(t) => {
            if iv.is_infinite() {
                return Err(PgError::new(
                    SqlState::DATETIME_VALUE_OUT_OF_RANGE,
                    "cannot add infinite interval to time",
                ));
            }
            let sum = i128::from(*t) + i128::from(iv.micros);
            Ok(Datum::Time(sum.rem_euclid(i128::from(USECS_PER_DAY)) as i64))
        }
        other => Err(type_mismatch("timestamp/time", other)),
    }
}

/// SQL-language `overlaps(...)` variants: `(a, a + iv)` / `(a, b)` pairs, then the typed OVERLAPS.
pub(super) fn overlaps_sql(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let s1 = arg(args, 0)?;
    let s2 = arg(args, 2)?;
    let e1 = match arg(args, 1)? {
        Datum::Interval(_) => overlaps_end(s1, arg(args, 1)?, ctx)?,
        other => other.clone(),
    };
    let e2 = match arg(args, 3)? {
        Datum::Interval(_) => overlaps_end(s2, arg(args, 3)?, ctx)?,
        other => other.clone(),
    };
    let typed = [s1.clone(), e1, s2.clone(), e2];
    let is_timetz = typed.iter().any(|d| matches!(d, Datum::TimeTz(..)));
    if is_timetz {
        overlaps_timetz(&typed, ctx)
    } else {
        overlaps_timestamp(&typed, ctx)
    }
}
