//! The compression methods that values bring along from where they are read (amendment
//! `plan-carried-compression`): [`crate::toast::long_values`] stores them so.

use pgarbor_common::LongValue;
use pgarbor_plan::plan::OutCol;
use pgarbor_plan::CARRIED_PREFIX;
use pgarbor_types::varlena::Compression;
use pgarbor_types::Datum;

use crate::tabledesc::TableDesc;

/// A value of the row being written that is compressed already. It is known by the name of its column,
/// which a partition shares, and by its bytes, which a trigger may have replaced.
pub(crate) struct Carried {
    column: String,
    value: Datum,
    method: Compression,
}

/// `(slot, target attnum)` of the columns of a source query that tell a method.
pub(crate) fn slots(out: &[OutCol]) -> Vec<(usize, i16)> {
    let attnum = |c: &OutCol| c.name.strip_prefix(CARRIED_PREFIX).and_then(|n| n.parse().ok());
    out.iter().enumerate().filter_map(|(slot, c)| attnum(c).map(|a| (slot, a))).collect()
}

/// Note that `value`, bound for column `attnum` of `td`, has the method named by `method` (NULL: none).
pub(crate) fn note(into: &mut Vec<Carried>, td: &TableDesc, attnum: i16, value: Option<&Datum>, method: &Datum) {
    let Datum::Text(name) = method else { return };
    let column = usize::try_from(attnum).ok().and_then(|a| a.checked_sub(1)).and_then(|i| td.cols.get(i));
    if let (Some(method), Some(column), Some(value)) = (Compression::from_name(name), column, value) {
        into.push(Carried { column: column.name.clone(), value: value.clone(), method });
    }
}

pub(crate) fn apply(carried: &[Carried], td: &TableDesc, row: &[Datum], values: &mut [LongValue]) {
    for v in values {
        let Some(i) = usize::from(v.attnum).checked_sub(1) else { continue };
        let (Some(column), Some(value)) = (td.cols.get(i), row.get(i)) else { continue };
        if let Some(c) = carried.iter().find(|c| c.column == column.name && c.value == *value) {
            v.lz4 = c.method == Compression::Lz4;
            v.compressed = true;
        }
    }
}
