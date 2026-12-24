//! `TABLESAMPLE` (PostgreSQL `access/tablesample/{bernoulli,system}.c`).
//!
//! Both built-in methods hash a tuple's physical address, which its slot (`ctid`) numbers: `SYSTEM`
//! keeps whole heap pages, `BERNOULLI` single `(page, line pointer)` pairs.

use std::hash::{BuildHasher, Hasher};

use pgarbor_common::page::ROWS_PER_BLOCK;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{SampleMethod, TableSample};
use pgarbor_types::compare::pg_hash_bytes;
use pgarbor_types::Datum;

use crate::eval::eval;
use crate::runtime::Executor;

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
    /// Seed without `REPEATABLE`: fixed for the whole execution, rescans included.
    random_seed: u32,
    /// `(cutoff, seed)`; `None` until the scan (re)starts.
    state: Option<(u64, u32)>,
}

impl Sampler {
    pub fn new(spec: &TableSample) -> Self {
        let random_seed = std::collections::hash_map::RandomState::new().build_hasher().finish() as u32;
        Sampler { spec: spec.clone(), random_seed, state: None }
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
        self.state = Some((cutoff(percent), seed));
        Ok(())
    }

    /// Whether the row version in `slot` is in the sample.
    pub fn keep(&self, slot: u64) -> Result<bool> {
        let Some((cutoff, seed)) = self.state else {
            return Err(PgError::internal("sample scan was not started"));
        };
        let index = slot.saturating_sub(1);
        let block = u32::try_from(index / ROWS_PER_BLOCK).unwrap_or(u32::MAX);
        let offset = (index % ROWS_PER_BLOCK) as u32 + 1;
        keeps(self.spec.method, cutoff, seed, (block, offset))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
