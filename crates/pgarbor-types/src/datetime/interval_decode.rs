//! Helper extracted from `interval::decode_interval` to apply one parsed numeric unit value to an
//! interval accumulator.
use super::*;

pub(super) fn apply_unit_value(val: i64, fval: f64, ty: &mut Ty, itm: &mut ItmIn) -> DtResult<u32> {
    let ovf = DtErr::FieldOverflow;
    let tmask = match *ty {
        Ty::Micro => {
            if !adjust_micro(val, fval, 1, itm) {
                return Err(ovf);
            }
            M_MICRO
        }
        Ty::Milli => {
            if !adjust_micro(val, fval, 1000, itm) {
                return Err(ovf);
            }
            M_MILLI
        }
        Ty::Second => {
            if !adjust_micro(val, fval, USECS_PER_SEC, itm) {
                return Err(ovf);
            }
            if fval == 0.0 { M_SECOND } else { M_ALL_SECS }
        }
        Ty::Minute => {
            if !adjust_micro(val, fval, USECS_PER_MINUTE, itm) {
                return Err(ovf);
            }
            M_MINUTE
        }
        Ty::Hour => {
            if !adjust_micro(val, fval, USECS_PER_HOUR, itm) {
                return Err(ovf);
            }
            *ty = Ty::Day;
            M_HOUR
        }
        Ty::Day => {
            if !adjust_days(val, 1, itm) || !adjust_fract_micro(fval, USECS_PER_DAY, itm) {
                return Err(ovf);
            }
            M_DAY
        }
        Ty::Week => {
            if !adjust_days(val, 7, itm) || !adjust_fract_days(fval, 7, itm) {
                return Err(ovf);
            }
            M_WEEK
        }
        Ty::Month => {
            if !adjust_months(val, itm) || !adjust_fract_days(fval, DAYS_PER_MONTH, itm) {
                return Err(ovf);
            }
            M_MONTH
        }
        Ty::Year => {
            if !adjust_years(val, 1, itm) || !adjust_fract_years(fval, 1, itm) {
                return Err(ovf);
            }
            M_YEAR
        }
        Ty::Decade => {
            if !adjust_years(val, 10, itm) || !adjust_fract_years(fval, 10, itm) {
                return Err(ovf);
            }
            M_DECADE
        }
        Ty::Century => {
            if !adjust_years(val, 100, itm) || !adjust_fract_years(fval, 100, itm) {
                return Err(ovf);
            }
            M_CENTURY
        }
        Ty::Millennium => {
            if !adjust_years(val, 1000, itm) || !adjust_fract_years(fval, 1000, itm) {
                return Err(ovf);
            }
            M_MILLENNIUM
        }
        Ty::Ignore | Ty::Other => return Err(DtErr::BadFormat),
    };
    Ok(tmask)
}
