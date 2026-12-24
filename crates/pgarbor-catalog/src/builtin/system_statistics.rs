//! [`super::system_stats`] as the [`RelationStats`] ANALYZE would have recorded.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use pgarbor_common::Oid;
use pgarbor_types::Datum;

use super::system_indexes::SYSTEM_INDEXES;
use super::system_rel;
use super::system_stats::{SystemSlot, SYSTEM_COLUMN_STATS, SYSTEM_SIZES};
use crate::model::stats::{ColumnStats, IndexStats, RelationStats, StatSlot};

/// `relpages`, `reltuples` and `relallvisible` that `initdb` leaves for the system catalog or index `oid`.
pub fn system_size(oid: Oid) -> Option<(i32, f32, i32)> {
    let at = SYSTEM_SIZES.binary_search_by_key(&oid, |s| s.0).ok()?;
    let (_, pages, tuples, visible) = SYSTEM_SIZES[at];
    Some((pages, tuples, visible))
}

static STATS: LazyLock<BTreeMap<Oid, RelationStats>> = LazyLock::new(|| {
    let mut all = BTreeMap::new();
    for &(table, pages, tuples, visible) in SYSTEM_SIZES {
        if system_rel(table).is_none_or(|r| r.kind != b'r') {
            continue;
        }
        let mut stats = RelationStats::new(table);
        (stats.pages, stats.tuples, stats.all_visible) = (pages, tuples, visible);
        for index in SYSTEM_INDEXES.iter().filter(|i| i.table == table) {
            if let Some((pages, tuples, _)) = system_size(index.oid) {
                stats.indexes.push(IndexStats { index: index.oid, pages, tuples, columns: Vec::new() });
            }
        }
        all.insert(table, stats);
    }
    for column in SYSTEM_COLUMN_STATS {
        let Some(rel) = system_rel(column.table) else { continue };
        let Some(of) = rel.columns.iter().find(|c| c.attnum == column.attnum) else { continue };
        let Some(stats) = all.get_mut(&column.table) else { continue };
        stats.columns.push(ColumnStats {
            attnum: column.attnum,
            inherited: false,
            null_frac: column.null_frac,
            width: column.width,
            distinct: column.distinct,
            slots: column.slots.iter().filter_map(|s| slot(s, of.type_oid)).collect(),
        });
    }
    all
});

/// `None` for a slot whose values have a type that is not read back here.
fn slot(slot: &SystemSlot, type_oid: Oid) -> Option<StatSlot> {
    let value = |text: &&str| match type_oid {
        // name, "char", text
        19 | 25 => Some(Datum::text(*text)),
        18 => text.bytes().next().map(|b| Datum::Char(b)),
        21 => text.parse().ok().map(Datum::Int2),
        23 => text.parse().ok().map(Datum::Int4),
        26 => text.parse().ok().map(Datum::Oid),
        _ => None,
    };
    let values = slot.values.iter().map(value).collect::<Option<Vec<_>>>()?;
    Some(StatSlot {
        kind: slot.kind,
        op: slot.op,
        collation: slot.collation,
        numbers: slot.numbers.to_vec(),
        value_type: if values.is_empty() { 0 } else { type_oid },
        values,
    })
}

/// The statistics of the system catalog `table`.
pub fn system_relation_stats(table: Oid) -> Option<&'static RelationStats> {
    STATS.get(&table)
}
