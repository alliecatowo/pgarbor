//! `TABLESAMPLE` (PostgreSQL `access/tablesample/{bernoulli,system}.c`).
//!
//! Both built-in methods hash a tuple's physical address: `SYSTEM` keeps whole heap pages,
//! `BERNOULLI` single `(page, line pointer)` pairs. PGArbor has no heap pages, so [`HeapLayout`]
//! assigns each row, in scan order, the address PostgreSQL's heap gives it when rows are only
//! inserted: tuple size from header, null bitmap and column alignment, 8 kB pages and the table's
//! `fillfactor`. After updates or deletes, and for compressed values, addresses (and therefore which
//! rows a given `REPEATABLE` seed selects) can differ from PostgreSQL, as they do between two
//! PostgreSQL clusters with different histories.

use std::hash::{BuildHasher, Hasher};

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{SampleMethod, TableSample};
use pgarbor_types::compare::pg_hash_bytes;
use pgarbor_types::{Datum, TypeEnv};

use crate::eval::eval;
use crate::runtime::Executor;
use crate::tabledesc::TableDesc;

const PAGE_SIZE: usize = 8192;
const PAGE_HEADER: usize = 24;
const LINE_POINTER: usize = 4;
const TUPLE_HEADER: usize = 23;
const TOAST_THRESHOLD: usize = 2032;
const TOAST_POINTER: usize = 18;
const MAX_TUPLES_PER_PAGE: u32 = 291;

fn align_to(n: usize, align: usize) -> usize {
    n.div_ceil(align) * align
}

/// Storage attributes of one column slot.
#[derive(Clone, Copy, Debug)]
pub struct ColumnStorage {
    /// `typlen`: positive = fixed width, else variable.
    pub len: i16,
    pub align: usize,
}

/// On-page bytes of one value.
#[derive(Clone, Copy)]
struct Field {
    fixed: bool,
    align: usize,
    len: usize,
}

/// Virtual heap: where each successive row would be stored.
#[derive(Debug)]
pub struct HeapLayout {
    reserve: usize,
    block: u32,
    offset: u32,
    free: usize,
}

impl HeapLayout {
    pub fn new(fillfactor: usize) -> Self {
        let reserve = PAGE_SIZE * 100usize.saturating_sub(fillfactor) / 100;
        HeapLayout { reserve, block: 0, offset: 0, free: PAGE_SIZE - PAGE_HEADER }
    }

    /// Address `(block, line pointer)` of the next tuple of `size` bytes.
    pub fn place(&mut self, size: usize) -> (u32, u32) {
        let need = align_to(size, 8) + LINE_POINTER;
        if self.offset > 0 && (need + self.reserve > self.free || self.offset >= MAX_TUPLES_PER_PAGE) {
            self.block = self.block.wrapping_add(1);
            self.offset = 0;
            self.free = PAGE_SIZE - PAGE_HEADER;
        }
        self.offset += 1;
        self.free = self.free.saturating_sub(need);
        (self.block, self.offset)
    }
}

/// Heap tuple size of a row.
pub fn tuple_size(columns: &[ColumnStorage], row: &[Datum]) -> Result<usize> {
    let mut fields = Vec::with_capacity(columns.len());
    let mut has_null = false;
    for (column, value) in columns.iter().zip(row) {
        let len = match value {
            Datum::Null => {
                has_null = true;
                continue;
            }
            _ if column.len > 0 => column.len as usize,
            Datum::Text(s) => s.len(),
            Datum::Bytea(b) => b.len(),
            other => {
                let mut buf = Vec::new();
                pgarbor_types::tuple::encode_value(other, &mut buf)?;
                buf.len()
            }
        };
        fields.push(Field { fixed: column.len > 0, align: column.align, len });
    }
    let header = align_to(TUPLE_HEADER + if has_null { columns.len().div_ceil(8) } else { 0 }, 8);
    let total = |fields: &[Field]| {
        fields.iter().fold(header, |at, f| {
            if f.fixed {
                align_to(at, f.align) + f.len
            } else if f.len < 127 {
                at + 1 + f.len
            } else {
                align_to(at, f.align) + 4 + f.len
            }
        })
    };
    // Oversized rows move their largest values out of line.
    while total(&fields) > TOAST_THRESHOLD {
        match fields.iter_mut().filter(|f| !f.fixed && f.len > TOAST_POINTER).max_by_key(|f| f.len) {
            Some(f) => f.len = TOAST_POINTER - 1,
            None => break,
        }
    }
    Ok(total(&fields))
}

/// The rows a method keeps at `percent` are those whose hash is below this.
fn cutoff(percent: f32) -> u64 {
    ((f64::from(u32::MAX) + 1.0) * f64::from(percent) / 100.0).round_ties_even() as u64
}

fn keeps(method: SampleMethod, cutoff: u64, seed: u32, (block, offset): (u32, u32)) -> Result<bool> {
    let words: &[u32] = match method {
        SampleMethod::Bernoulli => &[block, offset, seed],
        SampleMethod::System => &[block, seed],
    };
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    Ok(u64::from(pg_hash_bytes(&bytes)?) < cutoff)
}

/// PG `hashfloat8`, which turns the `REPEATABLE` value into the seed.
fn seed_of(value: f64) -> Result<u32> {
    if value == 0.0 {
        return Ok(0);
    }
    let value = if value.is_nan() { f64::NAN } else { value };
    pg_hash_bytes(&value.to_le_bytes())
}

/// Sampling state of one scan.
pub struct Sampler {
    spec: TableSample,
    columns: Vec<ColumnStorage>,
    fillfactor: usize,
    /// Seed without `REPEATABLE`: fixed for the whole execution, rescans included.
    random_seed: u32,
    /// `(cutoff, seed, layout)`; `None` until the scan (re)starts.
    state: Option<(u64, u32, HeapLayout)>,
}

impl Sampler {
    pub fn new(spec: &TableSample, td: &TableDesc, env: &dyn TypeEnv, options: &[String]) -> Result<Self> {
        let columns = td
            .cols
            .iter()
            .map(|c| match env.type_info(c.ty.oid) {
                Some(t) => Ok(ColumnStorage {
                    len: t.len,
                    align: match t.align {
                        b'd' => 8,
                        b'i' => 4,
                        b's' => 2,
                        _ => 1,
                    },
                }),
                // A dropped slot is always null.
                None if c.dropped => Ok(ColumnStorage { len: -1, align: 1 }),
                None => Err(PgError::internal(format!("cache lookup failed for type {}", c.ty.oid))),
            })
            .collect::<Result<_>>()?;
        let fillfactor = options
            .iter()
            .find_map(|o| o.strip_prefix("fillfactor="))
            .and_then(|v| v.parse().ok())
            .unwrap_or(100);
        let random_seed = std::collections::hash_map::RandomState::new().build_hasher().finish() as u32;
        Ok(Sampler { spec: spec.clone(), columns, fillfactor, random_seed, state: None })
    }

    pub fn reset(&mut self) {
        self.state = None;
    }

    /// Evaluate the parameters; PG does so before reading the first row.
    pub fn start(&mut self, ex: &mut Executor) -> Result<()> {
        if self.state.is_some() {
            return Ok(());
        }
        let argument_error = |message: &str| PgError::new(SqlState::INVALID_TABLESAMPLE_ARGUMENT, message);
        let percent = match eval(ex, &self.spec.percent, &[])? {
            Datum::Null => return Err(argument_error("TABLESAMPLE parameter cannot be null")),
            Datum::Float4(p) => p,
            _ => return Err(PgError::internal("TABLESAMPLE percentage is not real")),
        };
        let seed = match &self.spec.repeatable {
            None => self.random_seed,
            Some(e) => match eval(ex, e, &[])? {
                Datum::Null => {
                    return Err(PgError::new(
                        SqlState::INVALID_TABLESAMPLE_REPEAT,
                        "TABLESAMPLE REPEATABLE parameter cannot be null",
                    ))
                }
                Datum::Float8(v) => seed_of(v)?,
                _ => return Err(PgError::internal("TABLESAMPLE seed is not double precision")),
            },
        };
        if !(0.0..=100.0).contains(&percent) {
            return Err(argument_error("sample percentage must be between 0 and 100"));
        }
        self.state = Some((cutoff(percent), seed, HeapLayout::new(self.fillfactor)));
        Ok(())
    }

    /// Whether the next stored row is in the sample. Call once per row, in scan order.
    pub fn keep(&mut self, row: &[Datum]) -> Result<bool> {
        let size = tuple_size(&self.columns, row)?;
        let Some((cutoff, seed, layout)) = self.state.as_mut() else {
            return Err(PgError::internal("sample scan was not started"));
        };
        let address = layout.place(size);
        keeps(self.spec.method, *cutoff, *seed, address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_fillfactor_holds_three_wide_rows_per_page() -> Result<()> {
        let columns = [ColumnStorage { len: 4, align: 4 }, ColumnStorage { len: -1, align: 4 }];
        let size = tuple_size(&columns, &[Datum::Int4(1), Datum::Text("1".repeat(200))])?;
        assert_eq!(size, 232);
        let mut layout = HeapLayout::new(10);
        let addresses: Vec<_> = (0..4).map(|_| layout.place(size)).collect();
        assert_eq!(addresses, vec![(0, 1), (0, 2), (0, 3), (1, 1)]);
        Ok(())
    }

    #[test]
    fn full_pages_hold_226_single_int_rows() -> Result<()> {
        let size = tuple_size(&[ColumnStorage { len: 4, align: 4 }], &[Datum::Int4(1)])?;
        let mut layout = HeapLayout::new(100);
        let last = (0..227).map(|_| layout.place(size)).last();
        assert_eq!(last, Some((1, 1)));
        Ok(())
    }

    #[test]
    fn percent_bounds_select_nothing_or_everything() -> Result<()> {
        for method in [SampleMethod::Bernoulli, SampleMethod::System] {
            for block in 0..100 {
                assert!(!keeps(method, cutoff(0.0), 7, (block, 1))?);
                assert!(keeps(method, cutoff(100.0), 7, (block, 1))?);
            }
        }
        Ok(())
    }
}
