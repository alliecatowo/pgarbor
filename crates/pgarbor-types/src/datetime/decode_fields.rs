//! Field decoders and `DecodeTimeOnly` for `datetime::decode`.
use super::super::calendar::{date2j, days_in_month};
use super::super::lexer::{Field, FieldKind};
use super::super::tz::{
    lookup_tzset_in_set, region_fixed_offset_in, region_is_zone_in, region_offset_at_local_in, ZoneSpec,
};
use super::super::{DateTimeKind, DtErr, Tm, USECS_PER_DAY};
use super::{
    at, atoi, bad_format, classify, decode_special, dt2time, field_overflow, finish, local_micros,
    local_now, parse_fraction, parse_fractional_second, set_ymd, strtoi64, strtoint, time_overflows,
    Decoded, E, Kw, Mer, Ptype, Resv, DATE_M, MAXDATEFIELDS, MD_M, M_ADBC, M_AMPM, M_DAY,
    M_DOY, M_DTZ, M_DTZMOD, M_MONTH, M_TZ, M_YEAR, R, TIME_M, YM_M,
};
use crate::context::{DateOrder, IoCtx};
use pgarbor_common::Result;

// ---------------------------------------------------------------------------------------------
// DecodeTimezone / DecodeTime / DecodeNumber / DecodeNumberField / DecodeDate / ValidateDate
// ---------------------------------------------------------------------------------------------

/// PG `DecodeTimezone` on a zone string alone (`make_timestamptz`, `parse_sane_timezone`): seconds WEST,
/// or the input error PG reports for it (`DTERR_BAD_FORMAT` falls through to a zone name there).
pub fn decode_numeric_zone(s: &str) -> Result<std::result::Result<i32, DtErr>> {
    match decode_timezone(s) {
        Ok(west) => Ok(Ok(west)),
        Err(E::Dt(e)) => Ok(Err(e)),
        Err(E::Eng(e)) => Err(e),
    }
}

/// PG `DecodeTimezone`: `+hh`, `+hhmm`, `+hh:mm`, `+hh:mm:ss` -> seconds WEST (PG sign).
pub(super) fn decode_timezone(s: &str) -> R<i32> {
    let b = s.as_bytes();
    if !matches!(b.first(), Some(b'+') | Some(b'-')) {
        return bad_format();
    }
    let (hr0, n, er) = strtoint(&b[1..]);
    if er {
        return Err(DtErr::TzDispOverflow.into());
    }
    let mut cp = 1 + n;
    let mut hr = hr0;
    let min: i32;
    let mut sec = 0;
    if at(b, cp) == b':' {
        let (m, n2, er) = strtoint(&b[cp + 1..]);
        if er {
            return Err(DtErr::TzDispOverflow.into());
        }
        cp += 1 + n2;
        min = m;
        if at(b, cp) == b':' {
            let (sv, n3, er) = strtoint(&b[cp + 1..]);
            if er {
                return Err(DtErr::TzDispOverflow.into());
            }
            cp += 1 + n3;
            sec = sv;
        }
    } else if cp == b.len() && b.len() > 3 {
        min = hr % 100;
        hr /= 100;
    } else {
        min = 0;
    }
    if !(0..=15).contains(&hr) || !(0..60).contains(&min) || !(0..60).contains(&sec) {
        return Err(DtErr::TzDispOverflow.into());
    }
    let mut tz = (hr * 60 + min) * 60 + sec;
    if b[0] == b'-' {
        tz = -tz;
    }
    if cp != b.len() {
        return bad_format();
    }
    Ok(-tz)
}

/// PG `DecodeTimeCommon` for timestamps: (hour, min, sec, usec) of `hh:mm[:ss[.fff]]` / `mm:ss.fff`.
fn decode_time_common(s: &str) -> R<(i64, i32, i32, i32)> {
    let b = s.as_bytes();
    let (h, n, er) = strtoi64(b);
    if er {
        return field_overflow();
    }
    let mut cp = n;
    if at(b, cp) != b':' {
        return bad_format();
    }
    let (m, n2, er) = strtoint(&b[cp + 1..]);
    if er {
        return field_overflow();
    }
    cp += 1 + n2;
    let mut hour = h;
    let mut min = m;
    let sec: i32;
    let mut fsec = 0;
    match at(b, cp) {
        0 => sec = 0,
        b'.' => {
            fsec = parse_fractional_second(&s[cp..])?;
            if hour > i32::MAX as i64 || hour < i32::MIN as i64 {
                return field_overflow();
            }
            sec = min;
            min = hour as i32;
            hour = 0;
        }
        b':' => {
            let (sv, n3, er) = strtoint(&b[cp + 1..]);
            if er {
                return field_overflow();
            }
            cp += 1 + n3;
            sec = sv;
            if at(b, cp) == b'.' {
                fsec = parse_fractional_second(&s[cp..])?;
            } else if at(b, cp) != 0 {
                return bad_format();
            }
        }
        _ => return bad_format(),
    }
    if hour < 0 || !(0..60).contains(&min) || !(0..=60).contains(&sec) || !(0..=1_000_000).contains(&fsec) {
        return field_overflow();
    }
    Ok((hour, min, sec, fsec))
}

/// PG `DecodeTime`: stores into tm/fsec, returns tmask.
pub(super) fn decode_time(s: &str, tm: &mut Tm, fsec: &mut i32) -> R<u32> {
    let (h, m, sc, us) = decode_time_common(s)?;
    if h > i32::MAX as i64 {
        return field_overflow();
    }
    tm.hour = h as i32;
    tm.min = m;
    tm.sec = sc;
    *fsec = us;
    Ok(TIME_M)
}

/// PG `DecodeNumberField`: concatenated `yyyymmdd` / `hhmmss[.fff]` etc. Returns the tmask.
pub(super) fn decode_number_field(s: &str, fmask: u32, tm: &mut Tm, fsec: &mut i32, is2digits: &mut bool) -> R<u32> {
    if !s.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
        return bad_format();
    }
    let body: &str;
    if let Some(p) = s.find('.') {
        *fsec = parse_fractional_second(&s[p..])?;
        body = &s[..p];
    } else {
        body = s;
        if fmask & DATE_M != DATE_M && body.len() >= 6 {
            let len = body.len();
            tm.mday = atoi(&body[len - 2..]);
            tm.mon = atoi(&body[len - 4..len - 2]);
            tm.year = atoi(&body[..len - 4]);
            if len - 4 == 2 {
                *is2digits = true;
            }
            return Ok(DATE_M);
        }
    }
    let len = body.len();
    if fmask & TIME_M != TIME_M {
        if len == 6 {
            tm.sec = atoi(&body[4..]);
            tm.min = atoi(&body[2..4]);
            tm.hour = atoi(&body[..2]);
            return Ok(TIME_M);
        } else if len == 4 {
            tm.sec = 0;
            tm.min = atoi(&body[2..]);
            tm.hour = atoi(&body[..2]);
            return Ok(TIME_M);
        }
    }
    bad_format()
}

/// PG `DecodeNumber`: a plain numeric field interpreted in the context of what has been seen.
pub(super) fn decode_number(
    s: &str,
    have_text_month: bool,
    fmask: u32,
    order: DateOrder,
    tm: &mut Tm,
    fsec: &mut i32,
    is2digits: &mut bool,
) -> R<u32> {
    let flen = s.len();
    let b = s.as_bytes();
    let (val, cp, er) = strtoint(b);
    if er {
        return field_overflow();
    }
    if cp == 0 {
        return bad_format();
    }
    if at(b, cp) == b'.' {
        if cp > 2 {
            return decode_number_field(s, fmask | DATE_M, tm, fsec, is2digits);
        }
        *fsec = parse_fractional_second(&s[cp..])?;
    } else if cp != b.len() {
        return bad_format();
    }

    // Special case for day of year.
    if flen == 3 && (fmask & DATE_M) == M_YEAR && (1..=366).contains(&val) {
        tm.yday = val;
        return Ok(M_DOY | M_MONTH | M_DAY);
    }

    let tmask: u32;
    match fmask & DATE_M {
        0 => {
            if flen >= 3 || order == DateOrder::Ymd {
                tmask = M_YEAR;
                tm.year = val;
            } else if order == DateOrder::Dmy {
                tmask = M_DAY;
                tm.mday = val;
            } else {
                tmask = M_MONTH;
                tm.mon = val;
            }
        }
        M_YEAR => {
            tmask = M_MONTH;
            tm.mon = val;
        }
        M_MONTH => {
            if have_text_month {
                if flen >= 3 || order == DateOrder::Ymd {
                    tmask = M_YEAR;
                    tm.year = val;
                } else {
                    tmask = M_DAY;
                    tm.mday = val;
                }
            } else {
                tmask = M_DAY;
                tm.mday = val;
            }
        }
        YM_M => {
            if have_text_month {
                if flen >= 3 && *is2digits {
                    tmask = M_DAY;
                    tm.mday = tm.year;
                    tm.year = val;
                    *is2digits = false;
                } else {
                    tmask = M_DAY;
                    tm.mday = val;
                }
            } else {
                tmask = M_DAY;
                tm.mday = val;
            }
        }
        M_DAY => {
            tmask = M_MONTH;
            tm.mon = val;
        }
        MD_M => {
            tmask = M_YEAR;
            tm.year = val;
        }
        DATE_M => {
            // We have all the date, so it must be a time field.
            return decode_number_field(s, fmask, tm, fsec, is2digits);
        }
        _ => return bad_format(),
    }
    if tmask == M_YEAR {
        *is2digits = flen <= 2;
    }
    Ok(tmask)
}

/// PG `DecodeDate`: a date field with delimiters. Returns the tmask of what was found.
pub(super) fn decode_date(s: &str, mut fmask: u32, order: DateOrder, is2digits: &mut bool, tm: &mut Tm) -> R<u32> {
    let b = s.as_bytes();
    let mut tmask = 0u32;
    let mut fields: Vec<Option<&str>> = Vec::new();
    let mut p = 0usize;
    while p < b.len() && fields.len() < MAXDATEFIELDS {
        while p < b.len() && !b[p].is_ascii_alphanumeric() {
            p += 1;
        }
        if p >= b.len() {
            return bad_format();
        }
        let start = p;
        if b[p].is_ascii_digit() {
            while p < b.len() && b[p].is_ascii_digit() {
                p += 1;
            }
        } else {
            while p < b.len() && b[p].is_ascii_alphabetic() {
                p += 1;
            }
        }
        fields.push(Some(s.get(start..p).unwrap_or("")));
        // PG overwrites the delimiter that ended the run, whatever it is.
        if p < b.len() {
            p += 1;
        }
    }

    // Text fields first: they give an unambiguous month.
    let mut have_text_month = false;
    for slot in fields.iter_mut() {
        let f: &str = match *slot {
            Some(f) => f,
            None => continue,
        };
        if f.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
            match decode_special(f) {
                Some(Kw::Ignore) => continue,
                Some(Kw::Month(v)) => {
                    tm.mon = v;
                    have_text_month = true;
                    if fmask & M_MONTH != 0 {
                        return bad_format();
                    }
                    fmask |= M_MONTH;
                    tmask |= M_MONTH;
                    *slot = None;
                }
                _ => return bad_format(),
            }
        }
    }

    // Remaining numeric fields.
    let mut junk_fsec = 0i32;
    for slot in fields.iter() {
        let f: &str = match *slot {
            Some(f) => f,
            None => continue,
        };
        if f.is_empty() {
            return bad_format();
        }
        let dmask = decode_number(f, have_text_month, fmask, order, tm, &mut junk_fsec, is2digits)?;
        if fmask & dmask != 0 {
            return bad_format();
        }
        fmask |= dmask;
        tmask |= dmask;
    }

    if (fmask & !(M_DOY | M_TZ)) != DATE_M {
        return bad_format();
    }
    Ok(tmask)
}

/// PG `ValidateDate`: BC / 2-digit years, day-of-year, month/day ranges.
pub(super) fn validate_date(fmask: u32, isjulian: bool, is2digits: bool, bc: bool, tm: &mut Tm) -> R<()> {
    if fmask & M_YEAR != 0 {
        if isjulian {
            // year is already correct
        } else if bc {
            // there is no year zero in AD/BC notation
            if tm.year <= 0 {
                return field_overflow();
            }
            tm.year = -(tm.year - 1);
        } else if is2digits {
            if tm.year < 0 {
                return field_overflow();
            }
            if tm.year < 70 {
                tm.year += 2000;
            } else if tm.year < 100 {
                tm.year += 1900;
            }
        } else if tm.year <= 0 {
            return field_overflow();
        }
    }
    if fmask & M_DOY != 0 {
        let jd = date2j(tm.year, 1, 1).wrapping_add(tm.yday).wrapping_sub(1);
        set_ymd(tm, jd);
    }
    if fmask & M_MONTH != 0 && !(1..=12).contains(&tm.mon) {
        return Err(DtErr::MdFieldOverflow.into());
    }
    if fmask & M_DAY != 0 && !(1..=31).contains(&tm.mday) {
        return Err(DtErr::MdFieldOverflow.into());
    }
    if fmask & DATE_M == DATE_M && tm.mday > days_in_month(tm.year, tm.mon) {
        return field_overflow();
    }
    Ok(())
}

pub(super) fn first_is_digit(s: &str) -> bool {
    s.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

/// Apply AM/PM (PG: hour > 12 with a meridian is a field overflow).
pub(super) fn apply_meridian(mer: Mer, tm: &mut Tm) -> R<()> {
    if mer != Mer::Hr24 && tm.hour > 12 {
        return field_overflow();
    }
    if mer == Mer::Am && tm.hour == 12 {
        tm.hour = 0;
    } else if mer == Mer::Pm && tm.hour != 12 {
        tm.hour += 12;
    }
    Ok(())
}

/// The number that follows a Julian / ISO-time prefix keyword (shared by both decoders). Returns tmask.
pub(super) fn number_after_prefix(
    text: &str,
    ptype: Ptype,
    fmask: u32,
    tm: &mut Tm,
    fsec: &mut i32,
    is2digits: &mut bool,
    isjulian: &mut bool,
) -> R<u32> {
    let b = text.as_bytes();
    let (value, cp, er) = strtoint(b);
    if er {
        return field_overflow();
    }
    if at(b, cp) != b'.' && at(b, cp) != 0 {
        return bad_format();
    }
    match ptype {
        Ptype::Julian => {
            if value < 0 {
                return field_overflow();
            }
            let mut tmask = DATE_M;
            set_ymd(tm, value);
            *isjulian = true;
            if at(b, cp) == b'.' {
                let frac = parse_fraction(&text[cp..])?;
                let t = (frac * USECS_PER_DAY as f64) as i64;
                let (h, m, s, f) = dt2time(t);
                tm.hour = h;
                tm.min = m;
                tm.sec = s;
                *fsec = f;
                tmask |= TIME_M;
            }
            Ok(tmask)
        }
        Ptype::Time => {
            let tmask = decode_number_field(text, fmask | DATE_M, tm, fsec, is2digits)?;
            if tmask != TIME_M {
                return bad_format();
            }
            Ok(tmask)
        }
        _ => bad_format(),
    }
}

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
