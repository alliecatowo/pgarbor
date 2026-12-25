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

/// PG `gcd` (`contrib/tsm_system_rows/tsm_system_rows.c`, `tsm_system_time.c`).
fn gcd(mut a: u32, mut b: u32) -> u32 {
    while a != 0 {
        let c = a;
        a = b % a;
        b = c;
    }
    b
}

/// PG `random_relative_prime` (`tsm_system_rows.c`, `tsm_system_time.c`):
/// pick a random value in `1..n` relatively prime to `n` (else `1`).
fn random_relative_prime(n: u32, rng: &mut u64) -> u32 {
    if n <= 1 {
        return 1;
    }
    loop {
        *rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let fract = ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64;
        let r = (fract * f64::from(n)) as u32;
        if r != 0 && gcd(r, n) == 1 {
            return r;
        }
    }
}

/// Next block in a linear-probing block traversal (shared by `SYSTEM_ROWS` and `SYSTEM_TIME`).
#[derive(Clone, Debug)]
struct LinearBlockProbe {
    nblocks: u32,
    firstblock: u32,
    step: u32,
    lb: u32,
    doneblocks: u32,
}

impl LinearBlockProbe {
    fn new(nblocks: u32, seed: u32) -> Self {
        if nblocks == 0 {
            return Self { nblocks: 0, firstblock: 0, step: 0, lb: 0, doneblocks: 0 };
        }
        let mut rng = u64::from(seed) ^ 0x517c_c1b7_2722_0a95;
        rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let fract = ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64;
        let firstblock = (fract * f64::from(nblocks)) as u32;
        let step = random_relative_prime(nblocks, &mut rng);
        Self { nblocks, firstblock, step, lb: firstblock, doneblocks: 0 }
    }

    fn restart(&mut self) {
        self.lb = self.firstblock;
        self.doneblocks = 0;
    }

    fn next_block(&mut self) -> Option<u32> {
        self.doneblocks += 1;
        if self.nblocks == 0 || self.doneblocks > self.nblocks {
            return None;
        }
        self.lb = ((u64::from(self.lb) + u64::from(self.step)) % u64::from(self.nblocks)) as u32;
        Some(self.lb)
    }
}

/// PG `SystemRowsSamplerData` (`contrib/tsm_system_rows/tsm_system_rows.c`).
#[derive(Clone, Debug)]
pub struct SystemRowsSampler {
    ntuples: i64,
    donetuples: i64,
    probe: LinearBlockProbe,
}

impl SystemRowsSampler {
    /// PG `system_rows_beginsamplescan`.
    pub fn begin(ntuples: i64, nblocks: u32, seed: u32) -> Result<Self> {
        if ntuples < 0 {
            return Err(PgError::new(
                SqlState::INVALID_TABLESAMPLE_ARGUMENT,
                "sample size must not be negative",
            ));
        }
        Ok(Self { ntuples, donetuples: 0, probe: LinearBlockProbe::new(nblocks, seed) })
    }

    /// PG `system_rows_nextsampleblock`.
    pub fn next_block(&mut self) -> Option<u32> {
        if self.donetuples >= self.ntuples {
            return None;
        }
        self.probe.next_block()
    }

    /// Record one emitted tuple; returns `true` while more tuples are needed.
    pub fn take_tuple(&mut self) -> bool {
        if self.donetuples >= self.ntuples {
            return false;
        }
        self.donetuples += 1;
        true
    }

    /// Reset for rescan while keeping `nblocks`/`firstblock`/`step` (repeatable across scans).
    pub fn rescan(&mut self) {
        self.donetuples = 0;
        self.probe.restart();
    }
}

/// PG `SystemTimeSamplerData` (`contrib/tsm_system_time/tsm_system_time.c`).
#[derive(Clone, Debug)]
pub struct SystemTimeSampler {
    millis: f64,
    start: pgarbor_common::time::Instant,
    probe: LinearBlockProbe,
}

impl SystemTimeSampler {
    /// PG `system_time_beginsamplescan`.
    pub fn begin(millis: f64, nblocks: u32, seed: u32) -> Result<Self> {
        if millis < 0.0 || millis.is_nan() {
            return Err(PgError::new(
                SqlState::INVALID_TABLESAMPLE_ARGUMENT,
                "sample collection time must not be negative",
            ));
        }
        Ok(Self {
            millis,
            start: pgarbor_common::time::Instant::now(),
            probe: LinearBlockProbe::new(nblocks, seed),
        })
    }

    /// PG `system_time_nextsampleblock`.
    pub fn next_block(&mut self) -> Option<u32> {
        if self.start.elapsed().as_secs_f64() * 1000.0 >= self.millis {
            return None;
        }
        self.probe.next_block()
    }

    /// Reset for rescan.
    pub fn rescan(&mut self) {
        self.start = pgarbor_common::time::Instant::now();
        self.probe.restart();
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

    #[test]
    fn system_rows_visits_all_blocks_once_and_validates_limit() -> Result<()> {
        assert_eq!(
            SystemRowsSampler::begin(-1, 10, 1).unwrap_err().sqlstate,
            SqlState::INVALID_TABLESAMPLE_ARGUMENT
        );
        let mut s = SystemRowsSampler::begin(5, 7, 42)?;
        let mut seen = Vec::new();
        while let Some(b) = s.next_block() {
            seen.push(b);
        }
        assert_eq!(seen.len(), 7);
        seen.sort();
        assert_eq!(seen, vec![0, 1, 2, 3, 4, 5, 6]);

        let mut capped = SystemRowsSampler::begin(2, 7, 42)?;
        assert!(capped.take_tuple());
        assert!(capped.take_tuple());
        assert!(!capped.take_tuple());
        assert!(capped.next_block().is_none());
        Ok(())
    }

    #[test]
    fn system_time_validates_negative_and_nan() -> Result<()> {
        for bad in [-1.0, f64::NAN] {
            assert_eq!(
                SystemTimeSampler::begin(bad, 5, 1).unwrap_err().sqlstate,
                SqlState::INVALID_TABLESAMPLE_ARGUMENT
            );
        }
        let mut zero = SystemTimeSampler::begin(0.0, 5, 1)?;
        assert!(zero.next_block().is_none());
        Ok(())
    }
}
