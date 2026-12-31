//! `DecodeTimeOnly` for `datetime::decode`.
use super::super::lexer::{Field, FieldKind};
use super::super::tz::{
    lookup_tzset_in_set, region_fixed_offset_in, region_is_zone_in, region_offset_at_local_in, ZoneSpec,
};
use super::super::{DateTimeKind, DtErr, Tm};
use super::fields::{
    apply_meridian, decode_date, decode_number, decode_number_field, decode_time, decode_timezone,
    first_is_digit, number_after_prefix, validate_date,
};
use super::{
    bad_format, classify, field_overflow, finish, local_micros, local_now, time_overflows, Decoded,
    Kw, Mer, Ptype, Resv, DATE_M, M_ADBC, M_AMPM, M_DTZ, M_DTZMOD, M_TZ, R, TIME_M,
};
use crate::context::IoCtx;
use pgarbor_common::Result;

// ---------------------------------------------------------------------------------------------
// DecodeTimeOnly
// ---------------------------------------------------------------------------------------------

/// PG `DecodeTimeOnly`: fields of a time / timetz literal (a date part is allowed and used only
/// to resolve the zone offset).
// CONTRACT
pub fn decode_time_only(fields: &[Field], ctx: &IoCtx) -> Result<std::result::Result<Decoded, DtErr>> {
    finish(decode_time_only_inner(fields, ctx))
}

fn decode_time_only_inner(fields: &[Field], ctx: &IoCtx) -> R<Decoded> {
    let order = ctx.config.date_order;
    let nf = fields.len();
    let mut fmask = 0u32;
    let mut ptype = Ptype::None;
    let mut tm = Tm::default();
    let mut fsec = 0i32;
    let mut tzv = 0i32;
    let mut mer = Mer::Hr24;
    let mut isjulian = false;
    let mut is2digits = false;
    let mut bc = false;
    let mut region: Option<String> = None;

    for (i, f) in fields.iter().enumerate() {
        let text = f.text.as_str();
        let tmask: u32;
        match f.kind {
            FieldKind::Date => {
                if i == 0 && nf >= 2 && (fields[nf - 1].kind == FieldKind::Date || fields[1].kind == FieldKind::Time) {
                    // Under limited circumstances, we accept a date.
                    tmask = decode_date(text, fmask, order, &mut is2digits, &mut tm)?;
                } else if first_is_digit(text) {
                    if (fmask & TIME_M) == TIME_M {
                        return bad_format();
                    }
                    let cp = match text.find('-') {
                        Some(c) => c,
                        None => return bad_format(),
                    };
                    tzv = decode_timezone(&text[cp..])?;
                    let m = decode_number_field(&text[..cp], fmask | DATE_M, &mut tm, &mut fsec, &mut is2digits)?;
                    tmask = m | M_TZ;
                } else {
                    match lookup_tzset_in_set(&ctx.config.time_zone, ctx.config.timezone_abbreviations, text)? {
                        Ok(ZoneSpec::Fixed { secs_east, .. }) => tzv = -secs_east,
                        Ok(ZoneSpec::Region(n)) => region = Some(n),
                        Err(e) => return Err(e.into()),
                    }
                    tmask = M_TZ;
                }
            }
            FieldKind::Time => {
                if ptype != Ptype::None {
                    if ptype != Ptype::Time {
                        return bad_format();
                    }
                    ptype = Ptype::None;
                }
                tmask = decode_time(text, &mut tm, &mut fsec)?;
            }
            FieldKind::Tz => {
                tzv = decode_timezone(text)?;
                tmask = M_TZ;
            }
            FieldKind::Number => {
                if ptype != Ptype::None {
                    tmask = number_after_prefix(text, ptype, fmask, &mut tm, &mut fsec, &mut is2digits, &mut isjulian)?;
                    ptype = Ptype::None;
                } else {
                    let flen = text.len();
                    if let Some(dot) = text.find('.') {
                        if i == 0 && nf >= 2 && fields[nf - 1].kind == FieldKind::Date {
                            tmask = decode_date(text, fmask, order, &mut is2digits, &mut tm)?;
                        } else if dot > 2 {
                            tmask = decode_number_field(text, fmask | DATE_M, &mut tm, &mut fsec, &mut is2digits)?;
                        } else {
                            return bad_format();
                        }
                    } else if flen > 4 {
                        tmask = decode_number_field(text, fmask | DATE_M, &mut tm, &mut fsec, &mut is2digits)?;
                    } else {
                        tmask = decode_number(
                            text,
                            false,
                            fmask | DATE_M,
                            order,
                            &mut tm,
                            &mut fsec,
                            &mut is2digits,
                        )?;
                    }
                }
            }
            FieldKind::String | FieldKind::Special => {
                let tm_: u32;
                match classify(&ctx.config.time_zone, ctx.config.timezone_abbreviations, text)? {
                    Kw::Ignore => continue,
                    Kw::Reserv(Resv::Now) => {
                        let (n, _) = local_now(ctx)?;
                        tm_ = TIME_M;
                        tm.hour = n.hour;
                        tm.min = n.min;
                        tm.sec = n.sec;
                        fsec = n.fsec;
                    }
                    Kw::Reserv(Resv::Zulu) => {
                        tm_ = TIME_M | M_TZ;
                        tm.hour = 0;
                        tm.min = 0;
                        tm.sec = 0;
                    }
                    Kw::Reserv(_) => return bad_format(),
                    Kw::DtzMod => {
                        tm_ = M_DTZMOD | M_DTZ;
                        tzv -= 3600;
                    }
                    Kw::Tz(east) => {
                        tm_ = M_TZ;
                        tzv = -east;
                    }
                    Kw::Region(n) => {
                        tm_ = M_TZ;
                        region = Some(n);
                    }
                    Kw::AmPm(m) => {
                        tm_ = M_AMPM;
                        mer = m;
                    }
                    Kw::AdBc(b) => {
                        tm_ = M_ADBC;
                        bc = b;
                    }
                    Kw::Units(p) => {
                        tm_ = 0;
                        if ptype != Ptype::None {
                            return bad_format();
                        }
                        ptype = p;
                    }
                    Kw::IsoTime => {
                        tm_ = 0;
                        if ptype != Ptype::None {
                            return bad_format();
                        }
                        ptype = Ptype::Time;
                    }
                    Kw::Month(_) | Kw::Dow(_) | Kw::Unknown => return bad_format(),
                }
                tmask = tm_;
            }
        }
        if tmask & fmask != 0 {
            return bad_format();
        }
        fmask |= tmask;
    }

    if ptype != Ptype::None {
        return bad_format();
    }
    validate_date(fmask, isjulian, is2digits, bc, &mut tm)?;
    apply_meridian(mer, &mut tm)?;
    if time_overflows(tm.hour, tm.min, tm.sec, fsec) {
        return field_overflow();
    }
    if fmask & TIME_M != TIME_M {
        return bad_format();
    }
    if let Some(word) = &region {
        if fmask & M_DTZMOD != 0 {
            return bad_format();
        }
        let abbrev_set = ctx.config.timezone_abbreviations;
        tzv = match region_fixed_offset_in(abbrev_set, word)? {
            Some(east) => -east,
            // A zone with a history needs the date to say which offset applies.
            None if fmask & DATE_M == DATE_M => -region_offset_at_local_in(abbrev_set, word, local_micros(&tm)?)?,
            // An abbreviation, unlike a zone name, means today's date when none is given.
            None if fmask & DATE_M == 0 && !region_is_zone_in(abbrev_set, word) => {
                let (mut today, _) = local_now(ctx)?;
                (today.hour, today.min, today.sec) = (tm.hour, tm.min, tm.sec);
                -region_offset_at_local_in(abbrev_set, word, local_micros(&today)?)?
            }
            None => return bad_format(),
        };
    }
    if fmask & M_TZ == 0 && fmask & M_DTZMOD != 0 {
        return bad_format();
    }
    let tz = if fmask & M_TZ != 0 { Some(tzv) } else { None };
    tm.fsec = fsec;
    tm.tz = tz;
    Ok(Decoded { kind: DateTimeKind::Date, tm, tz })
}
