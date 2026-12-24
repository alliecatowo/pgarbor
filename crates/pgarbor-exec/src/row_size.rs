//! Bytes a new row version takes on its heap page, which decides its slot
//! ([`pgarbor_common::page`]). Short rows of common types are added up here; anything else, and any row
//! long enough for TOAST, goes through [`pgarbor_types::physical`].

use pgarbor_common::Result;
use pgarbor_types::physical::{max_align, stored_size, tuple_size, TUPLE_HEADER};
use pgarbor_types::{Datum, TypeEnv};

use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

/// PG `TOAST_TUPLE_THRESHOLD`.
const TOAST_THRESHOLD: usize = 2032;

/// `t_len` of the tuple of `row`.
pub(crate) fn tuple_len(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<u32> {
    let env = &ex.se().env;
    let mut has_null = row.len() < td.cols.len();
    let mut data = 0usize;
    for (column, value) in td.cols.iter().zip(row) {
        if matches!(value, Datum::Null) {
            has_null = true;
            continue;
        }
        // bool, int8, int2, int4, text, oid, float4, float8, bpchar, varchar, date, timestamp(tz).
        let fixed = match column.ty.oid {
            16 => Some((1, 1)),
            21 => Some((2, 2)),
            23 | 26 | 700 | 1082 => Some((4, 4)),
            20 | 701 | 1114 | 1184 => Some((8, 8)),
            _ => None,
        };
        data = match (fixed, value) {
            (Some((len, align)), _) => data.next_multiple_of(align) + len,
            (None, Datum::Text(s)) if matches!(column.ty.oid, 25 | 1042 | 1043) && s.len() <= 126 && column.storage != Some(b'p') => {
                data + 1 + s.len()
            }
            (None, value) => {
                let Some(info) = env.type_info(column.ty.oid) else { return full(ex, td, row) };
                let size = stored_size(env, column.ty.oid, value)?;
                // A short varlena header takes no alignment.
                let short = info.len == -1 && size <= 127 && column.storage.unwrap_or(info.storage) != b'p';
                let align = match info.align {
                    _ if short || info.len == -2 => 1,
                    b'c' => 1,
                    b's' => 2,
                    b'i' => 4,
                    _ => 8,
                };
                data.next_multiple_of(align) + size
            }
        };
        if data > TOAST_THRESHOLD {
            return full(ex, td, row);
        }
    }
    let bitmap = if has_null { td.cols.len().div_ceil(8) } else { 0 };
    let size = max_align(TUPLE_HEADER + bitmap) + data;
    if size > TOAST_THRESHOLD {
        return full(ex, td, row);
    }
    Ok(u32::try_from(size).unwrap_or(u32::MAX))
}

/// With compression and values moved out of line.
fn full(ex: &mut Executor, td: &TableDesc, row: &[Datum]) -> Result<u32> {
    let columns = crate::heap_space::stored_columns(td);
    let size = tuple_size(&ex.se().env, &columns, row)?;
    Ok(u32::try_from(size).unwrap_or(u32::MAX))
}
