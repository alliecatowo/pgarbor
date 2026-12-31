//! Which ALTER COLUMN ... TYPE conversions leave the stored rows as they are (PG
//! `ATColumnChangeRequiresRewrite`, over an expression whose length coercions the support functions of
//! PostgreSQL's types have simplified: `varchar_support`, `numeric_support`, `interval_support`, ...).

use pgarbor_types::cast::lookup::CastStep;
use pgarbor_types::datetime::tz::region_fixed_offset;
use pgarbor_types::context::TimeZoneSetting;
use pgarbor_types::{oids, TypeId};

use super::ddl_alter::domain_has_constraints;
use super::Binder;
use crate::ir::{BoundExpr, ExprKind};

/// `timestamp(timestamptz)` and `timestamptz(timestamp)`.
const TIMESTAMPTZ_TO_TIMESTAMP: u32 = 2027;
const TIMESTAMP_TO_TIMESTAMPTZ: u32 = 2028;
/// Digits of the seconds of the date and time types.
const MAX_TIME_PRECISION: i32 = 6;
/// The header bytes PostgreSQL adds to a `numeric` type modifier.
const NUMERIC_TYPMOD_BASE: i32 = 4;

/// Whether `e`, the new value of column `attnum`, is the stored value itself.
pub(super) fn keeps_stored_value(b: &Binder, e: &BoundExpr, attnum: i16) -> bool {
    match &e.kind {
        ExprKind::Column(c) => c.levels_up == 0 && c.rt_index == 1 && c.attnum == attnum,
        ExprKind::CoerceToDomain(c) => !domain_has_constraints(b, c.domain) && keeps_stored_value(b, &c.arg, attnum),
        ExprKind::Cast(c) => {
            let from = TypeId::new(c.arg.ty.oid, c.arg.ty.typmod);
            let keeps = |step: &CastStep| match step {
                CastStep::Relabel => true,
                CastStep::Typmod { to, .. } => modifier_admits_all(from, *to),
                CastStep::Func { proc: TIMESTAMPTZ_TO_TIMESTAMP | TIMESTAMP_TO_TIMESTAMPTZ, .. } => local_time_is_utc(b),
                _ => false,
            };
            c.plan.steps.iter().all(keeps) && keeps_stored_value(b, &c.arg, attnum)
        }
        _ => false,
    }
}

/// Whether local times of the session are always times of UTC (PG `TimestampTimestampTzRequiresRewrite`).
fn local_time_is_utc(b: &Binder) -> bool {
    match &b.io_ctx().config.time_zone {
        TimeZoneSetting::Utc => true,
        TimeZoneSetting::Fixed { secs_east, .. } => *secs_east == 0,
        TimeZoneSetting::Named(zone) => region_fixed_offset(zone).is_ok_and(|offset| offset == Some(0)),
    }
}

/// Whether every value of type `from` already fits the type modifier of `to`.
fn modifier_admits_all(from: TypeId, to: TypeId) -> bool {
    let (old, new) = (from.typmod, to.typmod);
    if new < 0 {
        return true;
    }
    // Another type's modifier says nothing about the values (`text` to `varchar(5)`).
    let old = if from.oid == to.oid { old } else { -1 };
    match to.oid {
        oids::VARCHAR | oids::VARBIT => old >= 0 && old <= new,
        oids::NUMERIC => {
            let parts = |modifier: i32| {
                let bits = modifier - NUMERIC_TYPMOD_BASE;
                ((bits >> 16) & 0xffff, bits & 0x7ff)
            };
            old >= NUMERIC_TYPMOD_BASE && parts(old).1 == parts(new).1 && parts(old).0 <= parts(new).0
        }
        oids::TIMESTAMP | oids::TIMESTAMPTZ | oids::TIME | oids::TIMETZ => {
            new >= MAX_TIME_PRECISION || (old >= 0 && old <= new)
        }
        oids::INTERVAL => {
            let (old_field, old_digits) = if old < 0 { (0, i32::MAX) } else { (least_field(old), old & 0xffff) };
            let (new_field, new_digits) = (least_field(new), new & 0xffff);
            new_field <= old_field && (old_field > 0 || new_digits >= MAX_TIME_PRECISION || new_digits >= old_digits)
        }
        _ => false,
    }
}

/// The smallest field an interval type modifier keeps: 0 for seconds up to 5 for years.
fn least_field(modifier: i32) -> i32 {
    /// Bits of the range of an interval modifier, from the smallest field up.
    const FIELD_BITS: [u32; 6] = [12, 11, 10, 3, 1, 2];
    let range = (modifier >> 16) & 0x7fff;
    (0..).zip(FIELD_BITS).find(|(_, bit)| ((range >> bit) & 1) == 1).map_or(0, |(field, _)| field)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admits(oid: u32, old: i32, new: i32) -> bool {
        modifier_admits_all(TypeId::new(oid, old), TypeId::new(oid, new))
    }

    #[test]
    fn wider_modifiers_keep_the_rows() {
        let numeric = |precision: i32, scale: i32| (precision << 16 | scale) + 4;
        // Each value is what PostgreSQL 18.6 does with pg_relation_filenode after the ALTER.
        assert!(admits(oids::VARCHAR, 9, 10));
        assert!(!admits(oids::VARCHAR, 10, 9));
        assert!(!admits(oids::VARCHAR, -1, 9));
        assert!(!admits(oids::BPCHAR, 9, 10));
        assert!(admits(oids::NUMERIC, numeric(10, 2), numeric(12, 2)));
        assert!(!admits(oids::NUMERIC, numeric(10, 2), numeric(12, 3)));
        assert!(admits(oids::NUMERIC, numeric(12, 3), -1));
        assert!(!admits(oids::NUMERIC, -1, numeric(20, 2)));
        assert!(admits(oids::VARBIT, 5, 7));
        assert!(admits(oids::TIMESTAMP, 3, 4));
        assert!(admits(oids::TIMESTAMP, -1, 6));
        assert!(!admits(oids::TIMESTAMP, -1, 3));
    }

    #[test]
    fn interval_ranges() {
        let digits = |n: i32| 0x7fff << 16 | n;
        let year = 1 << (16 + 2) | 0xffff;
        let day_to_second = (1 << 3 | 1 << 10 | 1 << 11 | 1 << 12) << 16 | 0xffff;
        assert!(admits(oids::INTERVAL, digits(3), digits(4)));
        assert!(admits(oids::INTERVAL, -1, digits(6)));
        assert!(!admits(oids::INTERVAL, digits(6), digits(3)));
        assert!(admits(oids::INTERVAL, digits(3), day_to_second));
        assert!(!admits(oids::INTERVAL, day_to_second, year));
        assert!(admits(oids::INTERVAL, year, year));
    }
}
