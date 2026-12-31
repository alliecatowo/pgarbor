//! Planner statistics (amendment `pgarbor-catalog-statistics`): what `ANALYZE` stores.
//!
//! [`RelationStats`] is one persisted object per analyzed relation, keyed by the relation's OID. It
//! holds PostgreSQL's `pg_class` estimates (`relpages`, `reltuples`, `relallvisible`), the
//! `pg_statistic` rows of the relation and of its expression indexes, and the `pg_statistic_ext_data`
//! rows of its statistics objects. The statistics OBJECTS (`CREATE STATISTICS`) are
//! `ExtObject::Statistic`; keeping the collected data here means a DDL statement never copies it.
//!
//! Sampled values are stored with the tuple codec (hex text inside the JSON row) and floats by their
//! bits, so a value read back is exactly the value that was collected.
use super::common::StoredExpr;
use super::IndexMethod;
use pgarbor_common::Oid;
use pgarbor_types::physical::{btree_pages, max_align, LINE_POINTER, PAGE_HEADER, PAGE_SIZE};
use pgarbor_types::{Datum, TypeId};
use serde::{Deserialize, Serialize};

/// `pg_statistic_ext` kinds.
pub const STATS_EXT_NDISTINCT: u8 = b'd';
pub const STATS_EXT_DEPENDENCIES: u8 = b'f';
pub const STATS_EXT_MCV: u8 = b'm';
pub const STATS_EXT_EXPRESSIONS: u8 = b'e';

/// `pg_statistic` slot kinds (`STATISTIC_KIND_*`).
pub const KIND_MCV: i16 = 1;
pub const KIND_HISTOGRAM: i16 = 2;
pub const KIND_CORRELATION: i16 = 3;
pub const KIND_MCELEM: i16 = 4;
pub const KIND_DECHIST: i16 = 5;
pub const KIND_RANGE_LENGTH_HISTOGRAM: i16 = 6;
pub const KIND_BOUNDS_HISTOGRAM: i16 = 7;

/// `pg_statistic_ext` row (a statistics object).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatisticExt {
    pub oid: Oid,
    pub name: String,
    pub namespace: Oid,
    pub owner: Oid,
    /// The table the object belongs to.
    pub relation: Oid,
    /// `stxkeys`: column numbers in ascending order.
    pub keys: Vec<i16>,
    /// `stxkind`: letters in the order d, f, m, e.
    pub kinds: Vec<u8>,
    /// `stxexprs`: expressions in definition order.
    #[serde(default)]
    pub exprs: Vec<StoredExpr>,
    /// Result type of each of `exprs`, parallel to it (PG reads `exprType` of `stxexprs` when a type is altered).
    #[serde(default)]
    pub expr_types: Vec<TypeId>,
    /// `stxstattarget` (None = NULL, the default).
    #[serde(default)]
    pub target: Option<i16>,
}

impl StatisticExt {
    pub fn has_kind(&self, kind: u8) -> bool {
        self.kinds.contains(&kind)
    }
}

/// Estimated pages of an index with `entries` entries whose columns take `key_size` bytes on average.
/// Page splits of GIN, GiST and SP-GiST are not simulated: beyond one page of entries this is a guess.
pub fn index_pages(method: IndexMethod, entries: u64, key_size: usize) -> i32 {
    // Usable bytes of an index page; index tuple header 8 and line pointer 4.
    const USABLE: u64 = (PAGE_SIZE - PAGE_HEADER - 16) as u64;
    let bytes = entries.saturating_mul((max_align(8 + key_size) + LINE_POINTER) as u64);
    let beyond_root = if bytes <= USABLE { 0 } else { bytes.div_ceil(USABLE) };
    let pages = match method {
        IndexMethod::Btree => u64::from(btree_pages(entries, key_size)),
        // Metapage, bitmap page and a power of two of buckets, filled with 307 hash codes each.
        IndexMethod::Hash => 2 + (entries / 307).clamp(2, 1 << 30).next_power_of_two(),
        // Metapage, range map and one page of summaries.
        IndexMethod::Brin => 3,
        IndexMethod::Gist => 1 + beyond_root,
        IndexMethod::Gin => 2 + beyond_root,
        IndexMethod::SpGist => 3 + beyond_root,
    };
    i32::try_from(pages).unwrap_or(i32::MAX)
}

/// Estimated pages of a `pgvector` HNSW or IVFFlat index with `entries` vectors of `key_size`
/// average payload bytes.
pub fn vector_index_pages(is_hnsw: bool, entries: u64, key_size: usize, m: usize, lists: usize) -> i32 {
    const USABLE: u64 = (PAGE_SIZE - PAGE_HEADER - 16) as u64;
    let pages = if is_hnsw {
        // Metapage plus graph nodes storing the vector payload and up to 2*m layer-0 neighbor links.
        let link_bytes = m.saturating_mul(2).saturating_mul(8);
        let node_bytes = entries.saturating_mul((max_align(8 + key_size + link_bytes) + LINE_POINTER) as u64);
        1 + if node_bytes == 0 { 0 } else { node_bytes.div_ceil(USABLE) }
    } else {
        // Metapage plus centroid pages plus posting-list vector entries.
        let centroid_bytes = (lists as u64).min(entries.max(1)).saturating_mul((max_align(8 + key_size) + LINE_POINTER) as u64);
        let list_bytes = entries.saturating_mul((max_align(8 + key_size) + LINE_POINTER) as u64);
        1 + centroid_bytes.div_ceil(USABLE) + if list_bytes == 0 { 0 } else { list_bytes.div_ceil(USABLE) }
    };
    i32::try_from(pages).unwrap_or(i32::MAX)
}

/// How much was written to a table: its size, for the planner, between two counts of its rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowsWritten {
    /// Rows inserted since the table was created.
    pub rows: u64,
    /// Row versions written, inserts among them, since the table got its storage.
    pub versions: u64,
}

/// Everything ANALYZE and VACUUM recorded for one relation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RelationStats {
    pub relation: Oid,
    pub pages: i32,
    /// -1 = never counted.
    #[serde(with = "bits32")]
    pub tuples: f32,
    #[serde(default)]
    pub all_visible: i32,
    /// `relallfrozen`, set by `pg_restore_relation_stats` only.
    #[serde(default)]
    pub all_frozen: i32,
    /// Rows with a lower row id were on all-visible pages when VACUUM last ran; 0 without a VACUUM since the
    /// table got its storage.
    #[serde(default)]
    pub visible_below: u64,
    /// `relfrozenxid` as VACUUM or a rewrite left it; 0 for a relation that is as it was created.
    #[serde(default)]
    pub frozen_xid: u64,
    /// Rows written by transactions below this id are frozen.
    #[serde(default)]
    pub freeze_limit: u64,
    /// What had been written when `pages` and `tuples` were counted.
    #[serde(default)]
    pub counted_at: Option<RowsWritten>,
    #[serde(default)]
    pub indexes: Vec<IndexStats>,
    #[serde(default)]
    pub columns: Vec<ColumnStats>,
    #[serde(default)]
    pub extended: Vec<ExtendedStats>,
}

impl RelationStats {
    pub fn new(relation: Oid) -> RelationStats {
        RelationStats { relation, tuples: -1.0, ..RelationStats::default() }
    }

    /// Statistics of column `attnum` (`inherited`: of the whole inheritance tree).
    pub fn column(&self, attnum: i16, inherited: bool) -> Option<&ColumnStats> {
        self.columns.iter().find(|c| c.attnum == attnum && c.inherited == inherited)
    }

    /// Insert or replace the row of one column, keeping `(attnum, inherited)` order.
    pub fn put_column(&mut self, stats: ColumnStats) {
        self.columns.retain(|c| (c.attnum, c.inherited) != (stats.attnum, stats.inherited));
        self.columns.push(stats);
        self.columns.sort_by_key(|c| (c.attnum, c.inherited));
    }

    pub fn index(&self, oid: Oid) -> Option<&IndexStats> {
        self.indexes.iter().find(|i| i.index == oid)
    }

    pub fn extended(&self, statistic: Oid, inherited: bool) -> Option<&ExtendedStats> {
        self.extended.iter().find(|e| e.statistic == statistic && e.inherited == inherited)
    }

    pub fn put_extended(&mut self, stats: ExtendedStats) {
        self.extended.retain(|e| (e.statistic, e.inherited) != (stats.statistic, stats.inherited));
        self.extended.push(stats);
        self.extended.sort_by_key(|e| (e.statistic, e.inherited));
    }
}

/// `pg_class` estimates of an index, plus the `pg_statistic` rows of its expression keys.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexStats {
    pub index: Oid,
    pub pages: i32,
    #[serde(with = "bits32")]
    pub tuples: f32,
    /// `attnum` = key position (1-based).
    #[serde(default)]
    pub columns: Vec<ColumnStats>,
}

/// One `pg_statistic` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColumnStats {
    pub attnum: i16,
    #[serde(default)]
    pub inherited: bool,
    #[serde(with = "bits32")]
    pub null_frac: f32,
    pub width: i32,
    /// `stadistinct`: 0 unknown, positive a count, negative a fraction of the row count.
    #[serde(with = "bits32")]
    pub distinct: f32,
    /// At most 5, in slot order.
    #[serde(default)]
    pub slots: Vec<StatSlot>,
}

impl ColumnStats {
    pub fn slot(&self, kind: i16) -> Option<&StatSlot> {
        self.slots.iter().find(|s| s.kind == kind)
    }
}

/// One slot of a `pg_statistic` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatSlot {
    pub kind: i16,
    pub op: Oid,
    #[serde(default)]
    pub collation: Oid,
    /// `stanumbersN` (empty = NULL).
    #[serde(default, with = "vec_bits32")]
    pub numbers: Vec<f32>,
    /// Element type of `stavaluesN` (0 = NULL).
    #[serde(default)]
    pub value_type: Oid,
    #[serde(default, with = "datum_row")]
    pub values: Vec<Datum>,
}

/// One `pg_statistic_ext_data` row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtendedStats {
    pub statistic: Oid,
    #[serde(default)]
    pub inherited: bool,
    #[serde(default)]
    pub ndistinct: Option<Vec<NDistinctItem>>,
    #[serde(default)]
    pub dependencies: Option<Vec<DependencyItem>>,
    #[serde(default)]
    pub mcv: Option<Vec<McvItem>>,
    /// One entry per expression; `None` when nothing could be computed for it.
    #[serde(default)]
    pub exprs: Option<Vec<Option<ColumnStats>>>,
}

/// Number of distinct combinations of `attrs` (expressions are numbered -1, -2, ...).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NDistinctItem {
    pub attrs: Vec<i16>,
    #[serde(with = "bits64")]
    pub ndistinct: f64,
}

/// Degree to which all attributes but the last determine the last one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DependencyItem {
    pub attrs: Vec<i16>,
    #[serde(with = "bits64")]
    pub degree: f64,
}

/// One combination of a multivariate most-common-values list (NULL = `Datum::Null`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct McvItem {
    #[serde(with = "datum_row")]
    pub values: Vec<Datum>,
    #[serde(with = "bits64")]
    pub frequency: f64,
    #[serde(with = "bits64")]
    pub base_frequency: f64,
}

/// The `stxdmcv` bytes of a multivariate MCV list: the type of each dimension (the values print through
/// them in `pg_mcv_list_items`), then the items. Our own encoding, not PG's `pg_mcv_list` layout.
#[derive(Serialize)]
struct McvListOut<'a> {
    types: &'a [Oid],
    items: &'a [McvItem],
}

#[derive(Deserialize)]
struct McvListIn {
    types: Vec<Oid>,
    items: Vec<McvItem>,
}

/// Encode an MCV list for `stxdmcv`.
pub fn encode_mcv_list(types: &[Oid], items: &[McvItem]) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&McvListOut { types, items })
}

/// Decode `stxdmcv` bytes written by [`encode_mcv_list`]: `(dimension types, items)`.
pub fn decode_mcv_list(bytes: &[u8]) -> serde_json::Result<(Vec<Oid>, Vec<McvItem>)> {
    let list: McvListIn = serde_json::from_slice(bytes)?;
    Ok((list.types, list.items))
}

/// PG `statext_ndistinct_out` (the type output of `pg_ndistinct`).
pub fn ndistinct_text(items: &[NDistinctItem]) -> String {
    let parts: Vec<String> = items
        .iter()
        // PG prints the estimate with `%d` after a cast to int.
        .map(|i| format!("\"{}\": {}", attr_list(&i.attrs, ", "), i.ndistinct as i32))
        .collect();
    format!("{{{}}}", parts.join(", "))
}

/// PG `statext_dependencies_out` (the type output of `pg_dependencies`).
pub fn dependencies_text(items: &[DependencyItem]) -> String {
    let parts: Vec<String> = items
        .iter()
        .filter_map(|i| {
            let (last, first) = i.attrs.split_last()?;
            Some(format!("\"{} => {last}\": {:.6}", attr_list(first, ", "), i.degree))
        })
        .collect();
    format!("{{{}}}", parts.join(", "))
}

fn attr_list(attrs: &[i16], sep: &str) -> String {
    attrs.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(sep)
}

mod bits32 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &f32, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u32(v.to_bits())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
        u32::deserialize(d).map(f32::from_bits)
    }
}

mod bits64 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(v.to_bits())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        u64::deserialize(d).map(f64::from_bits)
    }
}

mod vec_bits32 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &[f32], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(v.iter().map(|f| f.to_bits()))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<f32>, D::Error> {
        Ok(Vec::<u32>::deserialize(d)?.into_iter().map(f32::from_bits).collect())
    }
}

/// A list of values as the hex text of a stored row.
mod datum_row {
    use pgarbor_types::{tuple, Datum};
    use serde::{de::Error as _, ser::Error as _, Deserialize, Deserializer, Serializer};
    use std::fmt::Write;

    pub fn serialize<S: Serializer>(v: &[Datum], s: S) -> Result<S::Ok, S::Error> {
        let bytes = tuple::encode_row(v).map_err(|e| S::Error::custom(e.into_inner().message))?;
        let mut hex = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            write!(hex, "{b:02x}").map_err(S::Error::custom)?;
        }
        s.serialize_str(&hex)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Datum>, D::Error> {
        let hex = String::deserialize(d)?;
        if hex.is_empty() {
            return Ok(Vec::new());
        }
        let digit = |c: u8| (c as char).to_digit(16).map(|v| v as u8);
        let bytes: Option<Vec<u8>> = hex
            .as_bytes()
            .chunks(2)
            .map(|p| match p {
                [hi, lo] => Some((digit(*hi)? << 4) | digit(*lo)?),
                _ => None,
            })
            .collect();
        let bytes = bytes.ok_or_else(|| D::Error::custom("invalid hex in stored statistics"))?;
        tuple::decode_row(&bytes).map_err(|e| D::Error::custom(e.into_inner().message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collected_values_survive_the_json_row_exactly() {
        let stats = RelationStats {
            relation: 16384,
            pages: 3,
            tuples: 0.1,
            all_visible: 0,
            all_frozen: 0,
            visible_below: 0,
            frozen_xid: 752,
            freeze_limit: 752,
            counted_at: None,
            indexes: vec![IndexStats { index: 16390, pages: 2, tuples: 7.0, columns: vec![] }],
            columns: vec![ColumnStats {
                attnum: 1,
                inherited: false,
                null_frac: 1.0 / 3.0,
                width: 8,
                distinct: -0.7,
                slots: vec![StatSlot {
                    kind: KIND_HISTOGRAM,
                    op: 97,
                    collation: 0,
                    numbers: vec![0.1, f32::MIN_POSITIVE],
                    value_type: 701,
                    values: vec![Datum::Float8(f64::NAN), Datum::Float8(0.1 + 0.2), Datum::Text("a\"\n".into())],
                }],
            }],
            extended: vec![ExtendedStats {
                statistic: 16400,
                inherited: true,
                ndistinct: Some(vec![NDistinctItem { attrs: vec![1, -1], ndistinct: 11.0 }]),
                dependencies: None,
                mcv: Some(vec![McvItem { values: vec![Datum::Null, Datum::Int4(3)], frequency: 0.1 + 0.2, base_frequency: 1e-17 }]),
                exprs: Some(vec![None]),
            }],
        };
        let text = serde_json::to_string(&stats).expect("serialize");
        let back: RelationStats = serde_json::from_str(&text).expect("deserialize");
        // NaN is not equal to itself, so compare the stored form.
        assert_eq!(serde_json::to_string(&back).expect("serialize"), text);
        assert_eq!(back.extended, stats.extended);
    }

    #[test]
    fn output_text_matches_postgresql() {
        let nd = [NDistinctItem { attrs: vec![1, 2], ndistinct: 4.0 }, NDistinctItem { attrs: vec![-1, -2], ndistinct: 2.0 }];
        assert_eq!(ndistinct_text(&nd), "{\"1, 2\": 4, \"-1, -2\": 2}");
        let deps = [
            DependencyItem { attrs: vec![1, 2], degree: 1.0 },
            DependencyItem { attrs: vec![1, 2, 3], degree: 0.0005 },
        ];
        assert_eq!(dependencies_text(&deps), "{\"1 => 2\": 1.000000, \"1, 2 => 3\": 0.000500}");
    }
}

#[cfg(test)]
mod mcv_list_tests {
    use super::*;

    #[test]
    fn mcv_list_round_trips_types_values_and_frequencies() {
        let items = vec![McvItem {
            values: vec![Datum::Int4(1), Datum::Null],
            frequency: 0.25,
            base_frequency: 0.5,
        }];
        let bytes = encode_mcv_list(&[23, 25], &items).expect("encode");
        let (types, back) = decode_mcv_list(&bytes).expect("decode");
        assert_eq!(types, vec![23, 25]);
        assert_eq!(back, items);
    }

    /// `relpages` PostgreSQL 18.6 records for int4 keys.
    #[test]
    fn index_pages_of_small_indexes() {
        let pages = |method, entries| index_pages(method, entries, 4);
        assert_eq!([0, 10, 500, 1000].map(|n| pages(IndexMethod::Btree, n)), [1, 2, 4, 5]);
        assert_eq!([100, 1000].map(|n| pages(IndexMethod::Hash, n)), [4, 6]);
        assert_eq!(pages(IndexMethod::Brin, 1), 3);
        assert_eq!(pages(IndexMethod::Gin, 0), 2);
        assert_eq!(pages(IndexMethod::Gist, 0), 1);
        assert_eq!(pages(IndexMethod::SpGist, 0), 3);
        assert_eq!(vector_index_pages(true, 0, 16, 16, 100), 1);
        assert!(vector_index_pages(true, 500, 1536, 16, 100) > vector_index_pages(true, 500, 12, 16, 100));
        assert!(vector_index_pages(false, 500, 64, 16, 64) >= vector_index_pages(false, 500, 64, 16, 4));
    }

    #[test]
    fn mcv_list_round_trips_nonfinite_floats() {
        let items = vec![McvItem {
            values: vec![Datum::Float8(f64::NAN), Datum::Float8(f64::INFINITY), Datum::Float8(f64::NEG_INFINITY)],
            frequency: 0.25,
            base_frequency: 0.5,
        }];
        let bytes = encode_mcv_list(&[701, 701, 701], &items).expect("encode");
        let (types, back) = decode_mcv_list(&bytes).expect("decode");
        assert_eq!(types, vec![701, 701, 701]);
        for (a, b) in items[0].values.iter().zip(&back[0].values) {
            let (Datum::Float8(a), Datum::Float8(b)) = (a, b) else { panic!("expected float8") };
            assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    #[test]
    fn corrupt_mcv_bytes_are_an_error_not_a_panic() {
        assert!(decode_mcv_list(b"\x00not an mcv list").is_err());
    }
}
