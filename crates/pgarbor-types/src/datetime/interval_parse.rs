//! Unit table and `DecodeInterval` helpers extracted from `interval`.
use super::*;

pub(super) const M_MICRO: u32 = 1 << 0;
pub(super) const M_MILLI: u32 = 1 << 1;
pub(super) const M_SECOND: u32 = 1 << 2;
pub(super) const M_MINUTE: u32 = 1 << 3;
pub(super) const M_HOUR: u32 = 1 << 4;
pub(super) const M_DAY: u32 = 1 << 5;
pub(super) const M_WEEK: u32 = 1 << 6;
pub(super) const M_MONTH: u32 = 1 << 7;
pub(super) const M_YEAR: u32 = 1 << 8;
pub(super) const M_DECADE: u32 = 1 << 9;
pub(super) const M_CENTURY: u32 = 1 << 10;
pub(super) const M_MILLENNIUM: u32 = 1 << 11;
pub(super) const M_ALL_SECS: u32 = M_SECOND | M_MILLI | M_MICRO;
const M_DATE: u32 = M_YEAR | M_MONTH | M_DAY;
const M_TIME: u32 = M_HOUR | M_MINUTE | M_ALL_SECS;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ty {
    Ignore,
    Micro,
    Milli,
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Year,
    Decade,
    Century,
    Millennium,
    /// Recognized but not usable in an interval (quarter, timezone, "ago" marker, reserved words).
    Other,
}

enum UnitTok {
    Ignore,
    Ago,
    Units(Ty),
}

/// PG `deltatktbl` (matching compares at most TOKMAXLEN = 10 bytes).
static DELTA_TABLE: &[(&str, UnitTok)] = &[
    ("@", UnitTok::Ignore),
    ("ago", UnitTok::Ago),
    ("c", UnitTok::Units(Ty::Century)),
    ("cent", UnitTok::Units(Ty::Century)),
    ("centuries", UnitTok::Units(Ty::Century)),
    ("century", UnitTok::Units(Ty::Century)),
    ("d", UnitTok::Units(Ty::Day)),
    ("day", UnitTok::Units(Ty::Day)),
    ("days", UnitTok::Units(Ty::Day)),
    ("dec", UnitTok::Units(Ty::Decade)),
    ("decade", UnitTok::Units(Ty::Decade)),
    ("decades", UnitTok::Units(Ty::Decade)),
    ("decs", UnitTok::Units(Ty::Decade)),
    ("h", UnitTok::Units(Ty::Hour)),
    ("hour", UnitTok::Units(Ty::Hour)),
    ("hours", UnitTok::Units(Ty::Hour)),
    ("hr", UnitTok::Units(Ty::Hour)),
    ("hrs", UnitTok::Units(Ty::Hour)),
    ("m", UnitTok::Units(Ty::Minute)),
    ("microsecon", UnitTok::Units(Ty::Micro)),
    ("mil", UnitTok::Units(Ty::Millennium)),
    ("millennia", UnitTok::Units(Ty::Millennium)),
    ("millennium", UnitTok::Units(Ty::Millennium)),
    ("millisecon", UnitTok::Units(Ty::Milli)),
    ("mils", UnitTok::Units(Ty::Millennium)),
    ("min", UnitTok::Units(Ty::Minute)),
    ("mins", UnitTok::Units(Ty::Minute)),
    ("minute", UnitTok::Units(Ty::Minute)),
    ("minutes", UnitTok::Units(Ty::Minute)),
    ("mon", UnitTok::Units(Ty::Month)),
    ("mons", UnitTok::Units(Ty::Month)),
    ("month", UnitTok::Units(Ty::Month)),
    ("months", UnitTok::Units(Ty::Month)),
    ("ms", UnitTok::Units(Ty::Milli)),
    ("msec", UnitTok::Units(Ty::Milli)),
    ("mseconds", UnitTok::Units(Ty::Milli)),
    ("msecs", UnitTok::Units(Ty::Milli)),
    ("qtr", UnitTok::Units(Ty::Other)),
    ("quarter", UnitTok::Units(Ty::Other)),
    ("s", UnitTok::Units(Ty::Second)),
    ("sec", UnitTok::Units(Ty::Second)),
    ("second", UnitTok::Units(Ty::Second)),
    ("seconds", UnitTok::Units(Ty::Second)),
    ("secs", UnitTok::Units(Ty::Second)),
    ("timezone", UnitTok::Units(Ty::Other)),
    ("timezone_h", UnitTok::Units(Ty::Other)),
    ("timezone_m", UnitTok::Units(Ty::Other)),
    ("us", UnitTok::Units(Ty::Micro)),
    ("usec", UnitTok::Units(Ty::Micro)),
    ("useconds", UnitTok::Units(Ty::Micro)),
    ("usecs", UnitTok::Units(Ty::Micro)),
    ("w", UnitTok::Units(Ty::Week)),
    ("week", UnitTok::Units(Ty::Week)),
    ("weeks", UnitTok::Units(Ty::Week)),
    ("y", UnitTok::Units(Ty::Year)),
    ("year", UnitTok::Units(Ty::Year)),
    ("years", UnitTok::Units(Ty::Year)),
    ("yr", UnitTok::Units(Ty::Year)),
    ("yrs", UnitTok::Units(Ty::Year)),
];

const TOKMAXLEN: usize = 10;

fn tok_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    a[..a.len().min(TOKMAXLEN)] == b[..b.len().min(TOKMAXLEN)]
}

fn lookup_unit(word: &str) -> Option<&'static UnitTok> {
    DELTA_TABLE.iter().find(|(tok, _)| tok_eq(word, tok)).map(|(_, v)| v)
}

enum SpecialTok {
    Ignore,
    Late,
    Early,
    Other,
}

/// The only `datetktbl` entries that matter to interval input.
fn lookup_special(word: &str) -> SpecialTok {
    if tok_eq(word, "at") || tok_eq(word, "on") {
        SpecialTok::Ignore
    } else if tok_eq(word, "infinity") || tok_eq(word, "+infinity") {
        SpecialTok::Late
    } else if tok_eq(word, "-infinity") {
        SpecialTok::Early
    } else {
        SpecialTok::Other
    }
}

/// C `strtoi64` prefix parse: `(value, bytes consumed, out_of_range)`. No digits → consumed 0.
fn strtoi64(s: &[u8]) -> (i64, usize, bool) {
    let mut i = 0;
    while i < s.len() && matches!(s[i], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
        i += 1;
    }
    let mut neg = false;
    if i < s.len() && (s[i] == b'-' || s[i] == b'+') {
        neg = s[i] == b'-';
        i += 1;
    }
    let ds = i;
    let mut acc: i128 = 0;
    let mut ovf = false;
    while i < s.len() && s[i].is_ascii_digit() {
        if !ovf {
            acc = acc * 10 + (s[i] - b'0') as i128;
            if acc > (i64::MAX as i128) + 1 {
                ovf = true;
            }
        }
        i += 1;
    }
    if i == ds {
        return (0, 0, false);
    }
    let v = if neg { -acc } else { acc };
    if ovf || v > i64::MAX as i128 || v < i64::MIN as i128 {
        return (if neg { i64::MIN } else { i64::MAX }, i, true);
    }
    (v as i64, i, false)
}

/// C `strtoint`: like `strtoi64` but out of range for int32 also reports ERANGE.
fn strtoint(s: &[u8]) -> (i32, usize, bool) {
    let (v, n, ovf) = strtoi64(s);
    if ovf || v > i32::MAX as i64 || v < i32::MIN as i64 {
        return (if v < 0 { i32::MIN } else { i32::MAX }, n, true);
    }
    (v as i32, n, false)
}

fn mul_add(val: i64, mult: i64, sum: &mut i64) -> bool {
    match val.checked_mul(mult).and_then(|p| sum.checked_add(p)) {
        Some(s) => {
            *sum = s;
            true
        }
        None => false,
    }
}

pub(super) fn adjust_fract_micro(frac: f64, scale: i64, itm: &mut ItmIn) -> bool {
    if frac == 0.0 {
        return true;
    }
    let mut f = frac * scale as f64;
    let mut usec = f as i64;
    f -= usec as f64;
    if f > 0.5 {
        usec += 1;
    } else if f < -0.5 {
        usec -= 1;
    }
    match itm.usec.checked_add(usec) {
        Some(v) => {
            itm.usec = v;
            true
        }
        None => false,
    }
}

pub(super) fn adjust_fract_days(frac: f64, scale: i32, itm: &mut ItmIn) -> bool {
    if frac == 0.0 {
        return true;
    }
    let mut f = frac * scale as f64;
    let extra = f as i32;
    match itm.mday.checked_add(extra) {
        Some(v) => itm.mday = v,
        None => return false,
    }
    f -= extra as f64;
    adjust_fract_micro(f, USECS_PER_DAY, itm)
}

pub(super) fn adjust_fract_years(frac: f64, scale: i32, itm: &mut ItmIn) -> bool {
    let extra = (frac * scale as f64 * MONTHS_PER_YEAR as f64).round_ties_even() as i32;
    match itm.mon.checked_add(extra) {
        Some(v) => {
            itm.mon = v;
            true
        }
        None => false,
    }
}

pub(super) fn adjust_micro(val: i64, fval: f64, scale: i64, itm: &mut ItmIn) -> bool {
    mul_add(val, scale, &mut itm.usec) && adjust_fract_micro(fval, scale, itm)
}

pub(super) fn adjust_days(val: i64, scale: i32, itm: &mut ItmIn) -> bool {
    if val < i32::MIN as i64 || val > i32::MAX as i64 {
        return false;
    }
    match (val as i32).checked_mul(scale).and_then(|d| itm.mday.checked_add(d)) {
        Some(v) => {
            itm.mday = v;
            true
        }
        None => false,
    }
}

pub(super) fn adjust_months(val: i64, itm: &mut ItmIn) -> bool {
    if val < i32::MIN as i64 || val > i32::MAX as i64 {
        return false;
    }
    match itm.mon.checked_add(val as i32) {
        Some(v) => {
            itm.mon = v;
            true
        }
        None => false,
    }
}

pub(super) fn adjust_years(val: i64, scale: i32, itm: &mut ItmIn) -> bool {
    if val < i32::MIN as i64 || val > i32::MAX as i64 {
        return false;
    }
    match (val as i32).checked_mul(scale).and_then(|y| itm.year.checked_add(y)) {
        Some(v) => {
            itm.year = v;
            true
        }
        None => false,
    }
}

/// PG `ParseFraction`: `s` starts at the '.'.
fn parse_fraction(s: &[u8]) -> DtResult<f64> {
    if s.len() <= 1 {
        return Ok(0.0);
    }
    if !s[1..].iter().all(|c| c.is_ascii_digit()) {
        return Err(DtErr::BadFormat);
    }
    let text = std::str::from_utf8(s).map_err(|_| DtErr::BadFormat)?;
    text.parse::<f64>().map_err(|_| DtErr::BadFormat)
}

fn parse_fractional_second(s: &[u8]) -> DtResult<i32> {
    let frac = parse_fraction(s)?;
    Ok((frac * 1_000_000.0).round_ties_even() as i32)
}

/// PG `DecodeTimeCommon`: returns (hour, min, sec, usec).
fn decode_time_common(s: &[u8], range: i32) -> DtResult<(i64, i32, i32, i32)> {
    let (mut hour, n, ovf) = strtoi64(s);
    if ovf {
        return Err(DtErr::FieldOverflow);
    }
    let rest = &s[n..];
    if rest.first() != Some(&b':') {
        return Err(DtErr::BadFormat);
    }
    let (mut min, n2, ovf) = strtoint(&rest[1..]);
    if ovf {
        return Err(DtErr::FieldOverflow);
    }
    let rest = &rest[1 + n2..];
    let mut sec = 0i32;
    let mut fsec = 0i32;
    if rest.is_empty() {
        if range == (fld::MINUTE | fld::SECOND) {
            if hour > i32::MAX as i64 || hour < i32::MIN as i64 {
                return Err(DtErr::FieldOverflow);
            }
            sec = min;
            min = hour as i32;
            hour = 0;
        }
    } else if rest[0] == b'.' {
        fsec = parse_fractional_second(rest)?;
        if hour > i32::MAX as i64 || hour < i32::MIN as i64 {
            return Err(DtErr::FieldOverflow);
        }
        sec = min;
        min = hour as i32;
        hour = 0;
    } else if rest[0] == b':' {
        let (sv, n3, ovf) = strtoint(&rest[1..]);
        if ovf {
            return Err(DtErr::FieldOverflow);
        }
        sec = sv;
        let rest = &rest[1 + n3..];
        if rest.first() == Some(&b'.') {
            fsec = parse_fractional_second(rest)?;
        } else if !rest.is_empty() {
            return Err(DtErr::BadFormat);
        }
    } else {
        return Err(DtErr::BadFormat);
    }

    if hour < 0 || !(0..=59).contains(&min) || !(0..=60).contains(&sec) || fsec < 0 || fsec > USECS_PER_SEC as i32 {
        return Err(DtErr::FieldOverflow);
    }
    Ok((hour, min, sec, fsec))
}

/// PG `DecodeTimeForInterval`.
fn decode_time_for_interval(s: &[u8], range: i32, itm: &mut ItmIn) -> DtResult<()> {
    let (hour, min, sec, usec) = decode_time_common(s, range)?;
    itm.usec = usec as i64;
    if !mul_add(hour, USECS_PER_HOUR, &mut itm.usec)
        || !mul_add(min as i64, USECS_PER_MINUTE, &mut itm.usec)
        || !mul_add(sec as i64, USECS_PER_SEC, &mut itm.usec)
    {
        return Err(DtErr::FieldOverflow);
    }
    Ok(())
}

fn range_default_type(range: i32) -> Ty {
    let (month, year, day, hour, minute) = (fld::MONTH, fld::YEAR, fld::DAY, fld::HOUR, fld::MINUTE);
    if range == year {
        Ty::Year
    } else if range == month || range == (year | month) {
        Ty::Month
    } else if range == day {
        Ty::Day
    } else if range == hour || range == (day | hour) {
        Ty::Hour
    } else if range == minute || range == (hour | minute) || range == (day | hour | minute) {
        Ty::Minute
    } else {
        Ty::Second
    }
}

/// PG `DecodeInterval`.
pub(super) fn decode_interval(fields: &[Field], range: i32, style: IntervalStyle) -> DtResult<(Dtype, ItmIn)> {
    let nf = fields.len();
    let mut dtype = Dtype::Delta;
    let mut itm = ItmIn::default();
    let mut ty = Ty::Ignore;
    let mut is_before = false;
    let mut parsing_unit_val = false;
    let mut fmask: u32 = 0;

    let mut force_negative = false;
    if style == IntervalStyle::SqlStandard && nf > 0 && fields[0].text.starts_with('-') {
        force_negative = true;
        for f in &fields[1..] {
            if f.text.starts_with('-') || f.text.starts_with('+') {
                force_negative = false;
                break;
            }
        }
    }

    for i in (0..nf).rev() {
        let field = &fields[i];
        let text = field.text.as_bytes();
        let mut tmask: u32 = 0;

        match field.kind {
            FieldKind::Time => {
                decode_time_for_interval(text, range, &mut itm)?;
                tmask = M_TIME;
                if force_negative && itm.usec > 0 {
                    itm.usec = -itm.usec;
                }
                ty = Ty::Day;
                parsing_unit_val = false;
            }
            FieldKind::Tz | FieldKind::Date | FieldKind::Number => {
                let mut handled = false;
                if field.kind == FieldKind::Tz {
                    // signed hh:mm or hh:mm:ss
                    if text.len() > 1 && text[1..].contains(&b':') {
                        let mut m = 0u32;
                        if decode_time_for_interval(&text[1..], range, &mut itm).is_ok() {
                            m = M_TIME;
                            if text[0] == b'-' {
                                if itm.usec == i64::MIN {
                                    return Err(DtErr::FieldOverflow);
                                }
                                itm.usec = -itm.usec;
                            }
                            if force_negative && itm.usec > 0 {
                                itm.usec = -itm.usec;
                            }
                            ty = Ty::Day;
                            parsing_unit_val = false;
                            handled = true;
                        }
                        if handled {
                            tmask = m;
                        }
                    }
                }
                if !handled {
                    if ty == Ty::Ignore {
                        ty = range_default_type(range);
                    }
                    let (mut val, n, ovf) = strtoi64(text);
                    if ovf {
                        return Err(DtErr::FieldOverflow);
                    }
                    let rest = &text[n..];
                    let mut fval: f64;
                    if rest.first() == Some(&b'-') {
                        // SQL "years-months" syntax
                        let (mut val2, n2, ovf2) = strtoint(&rest[1..]);
                        if ovf2 || !(0..MONTHS_PER_YEAR).contains(&val2) {
                            return Err(DtErr::FieldOverflow);
                        }
                        if !rest[1 + n2..].is_empty() {
                            return Err(DtErr::BadFormat);
                        }
                        ty = Ty::Month;
                        if text[0] == b'-' {
                            val2 = -val2;
                        }
                        val = val.checked_mul(MONTHS_PER_YEAR as i64).ok_or(DtErr::FieldOverflow)?;
                        val = val.checked_add(val2 as i64).ok_or(DtErr::FieldOverflow)?;
                        fval = 0.0;
                    } else if rest.first() == Some(&b'.') {
                        fval = parse_fraction(rest)?;
                        if text[0] == b'-' {
                            fval = -fval;
                        }
                    } else if rest.is_empty() {
                        fval = 0.0;
                    } else {
                        return Err(DtErr::BadFormat);
                    }

                    if force_negative {
                        if val > 0 {
                            val = -val;
                        }
                        if fval > 0.0 {
                            fval = -fval;
                        }
                    }

                    tmask = decode_helpers::apply_unit_value(val, fval, &mut ty, &mut itm)?;
                    parsing_unit_val = false;
                }
            }
            FieldKind::String | FieldKind::Special => {
                if parsing_unit_val {
                    return Err(DtErr::BadFormat);
                }
                match lookup_unit(&field.text) {
                    Some(UnitTok::Ignore) => {
                        ty = Ty::Ignore;
                        continue;
                    }
                    Some(UnitTok::Units(t)) => {
                        ty = *t;
                        parsing_unit_val = true;
                    }
                    Some(UnitTok::Ago) => {
                        if i != nf - 1 {
                            return Err(DtErr::BadFormat);
                        }
                        is_before = true;
                        ty = Ty::Other;
                    }
                    None => match lookup_special(&field.text) {
                        SpecialTok::Ignore => {
                            ty = Ty::Ignore;
                            continue;
                        }
                        SpecialTok::Late | SpecialTok::Early => {
                            let late = matches!(lookup_special(&field.text), SpecialTok::Late);
                            tmask = M_DATE | M_TIME;
                            if i != nf - 1 {
                                return Err(DtErr::BadFormat);
                            }
                            dtype = if late { Dtype::Late } else { Dtype::Early };
                            ty = Ty::Other;
                        }
                        SpecialTok::Other => return Err(DtErr::BadFormat),
                    },
                }
            }
        }

        if tmask & fmask != 0 {
            return Err(DtErr::BadFormat);
        }
        fmask |= tmask;
    }

    if fmask == 0 {
        return Err(DtErr::BadFormat);
    }
    if parsing_unit_val {
        return Err(DtErr::BadFormat);
    }
    if is_before {
        if itm.usec == i64::MIN || itm.mday == i32::MIN || itm.mon == i32::MIN || itm.year == i32::MIN {
            return Err(DtErr::FieldOverflow);
        }
        itm.usec = -itm.usec;
        itm.mday = -itm.mday;
        itm.mon = -itm.mon;
        itm.year = -itm.year;
    }
    Ok((dtype, itm))
}
