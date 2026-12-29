//! `TABLESAMPLE` (PostgreSQL `access/tablesample/{bernoulli,system}.c`).
//!
//! Both built-in methods hash a tuple's physical address, which its slot (`ctid`) numbers: `SYSTEM`
//! keeps whole heap pages, `BERNOULLI` single `(page, line pointer)` pairs.

use std::collections::{BTreeMap, VecDeque};
use std::hash::{BuildHasher, Hasher};

use pgarbor_common::page::ROWS_PER_BLOCK;
use pgarbor_common::{PgError, Result, RowHeader, SqlState};
use pgarbor_sql::ir::{SampleMethod, TableSample};
use pgarbor_types::compare::pg_hash_bytes;
use pgarbor_types::Datum;

use crate::eval::eval;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::{Executor, Row};
use crate::tabledesc::TableDesc;

/// The rows a method keeps at `percent` are those whose hash is below this.
fn cutoff(percent: f32) -> u64 {
    ((f64::from(u32::MAX) + 1.0) * f64::from(percent) / 100.0).round_ties_even() as u64
}

fn keeps(method: SampleMethod, cutoff: u64, seed: u32, (block, offset): (u32, u32)) -> Result<bool> {
    let words: &[u32] = match method {
        SampleMethod::Bernoulli => &[block, offset, seed],
        SampleMethod::System => &[block, seed],
        SampleMethod::SystemRows | SampleMethod::SystemTime => {
            return Err(PgError::internal("block sampling method called with percent hash"));
        }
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

enum BlockState {
    Rows(SystemRowsSampler),
    Time(SystemTimeSampler),
}

/// Sampling state of one scan.
pub struct Sampler {
    spec: TableSample,
    /// Seed without `REPEATABLE`: fixed for the whole execution, rescans included.
    random_seed: u32,
    /// `(cutoff, seed)` for `BERNOULLI`/`SYSTEM`; `None` until the scan (re)starts.
    state: Option<(u64, u32)>,
    /// Active block sampler for `SYSTEM_ROWS`/`SYSTEM_TIME`.
    block_sampler: Option<BlockState>,
    /// Evaluated limit for `SYSTEM_ROWS` (`Some(ntuples)`) or `SYSTEM_TIME` (`Some(millis)`).
    row_limit: Option<i64>,
    time_limit: Option<f64>,
    /// Rowids grouped by block number, built once per query for `SYSTEM_ROWS`/`SYSTEM_TIME`.
    blocks: Option<(u32, BTreeMap<u32, Vec<u64>>)>,
    /// Remaining rowids in the currently visited block.
    current_block: VecDeque<u64>,
    /// True once the block sampler has started for the current scan.
    block_started: bool,
}

impl Sampler {
    pub fn new(spec: &TableSample) -> Self {
        let random_seed = std::collections::hash_map::RandomState::new().build_hasher().finish() as u32;
        Sampler {
            spec: spec.clone(),
            random_seed,
            state: None,
            block_sampler: None,
            row_limit: None,
            time_limit: None,
            blocks: None,
            current_block: VecDeque::new(),
            block_started: false,
        }
    }

    pub fn uses_block_sampling(&self) -> bool {
        matches!(self.spec.method, SampleMethod::SystemRows | SampleMethod::SystemTime)
    }

    pub fn reset(&mut self) {
        self.state = None;
        self.row_limit = None;
        self.time_limit = None;
        self.current_block.clear();
        self.block_started = false;
        if let Some(bs) = &mut self.block_sampler {
            match bs {
                BlockState::Rows(s) => s.rescan(),
                BlockState::Time(s) => s.rescan(),
            }
        }
    }

    /// Evaluate the parameters; PG does so before reading the first row.
    pub fn start(&mut self, ex: &mut Executor) -> Result<()> {
        let argument_error = |message: &str| PgError::new(SqlState::INVALID_TABLESAMPLE_ARGUMENT, message);
        match self.spec.method {
            SampleMethod::Bernoulli | SampleMethod::System => {
                if self.state.is_some() {
                    return Ok(());
                }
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
            }
            SampleMethod::SystemRows => {
                if self.block_started {
                    return Ok(());
                }
                let ntuples = match eval(ex, &self.spec.percent, &[])? {
                    Datum::Null => return Err(argument_error("TABLESAMPLE parameter cannot be null")),
                    Datum::Int8(n) => n,
                    _ => return Err(PgError::internal("TABLESAMPLE row count is not bigint")),
                };
                if ntuples < 0 {
                    return Err(argument_error("sample size must not be negative"));
                }
                self.row_limit = Some(ntuples);
                self.block_started = true;
            }
            SampleMethod::SystemTime => {
                if self.block_started {
                    return Ok(());
                }
                let millis = match eval(ex, &self.spec.percent, &[])? {
                    Datum::Null => return Err(argument_error("TABLESAMPLE parameter cannot be null")),
                    Datum::Float8(ms) => ms,
                    _ => return Err(PgError::internal("TABLESAMPLE time limit is not double precision")),
                };
                if millis < 0.0 || millis.is_nan() {
                    return Err(argument_error("sample collection time must not be negative"));
                }
                self.time_limit = Some(millis);
                self.block_started = true;
            }
        }
        Ok(())
    }

    /// Whether the row version in `slot` is in the sample (`BERNOULLI`/`SYSTEM`).
    pub fn keep(&self, slot: u64) -> Result<bool> {
        let Some((cutoff, seed)) = self.state else {
            return Err(PgError::internal("sample scan was not started"));
        };
        let index = slot.saturating_sub(1);
        let block = u32::try_from(index / ROWS_PER_BLOCK).unwrap_or(u32::MAX);
        let offset = (index % ROWS_PER_BLOCK) as u32 + 1;
        keeps(self.spec.method, cutoff, seed, (block, offset))
    }

    fn prepare_block_sampler(&mut self, nblocks: u32, is_scan_start: bool) -> Result<()> {
        match self.block_sampler.as_mut() {
            None => {
                let bs = match self.spec.method {
                    SampleMethod::SystemRows => {
                        let ntuples = self.row_limit.unwrap_or(0);
                        BlockState::Rows(SystemRowsSampler::begin(ntuples, nblocks, self.random_seed)?)
                    }
                    SampleMethod::SystemTime => {
                        let millis = self.time_limit.unwrap_or(0.0);
                        BlockState::Time(SystemTimeSampler::begin(millis, nblocks, self.random_seed)?)
                    }
                    SampleMethod::Bernoulli | SampleMethod::System => {
                        return Err(PgError::internal("percent sampling method called as block sampler"));
                    }
                };
                self.block_sampler = Some(bs);
            }
            Some(BlockState::Rows(s)) => {
                s.ntuples = self.row_limit.unwrap_or(0);
                if s.probe.nblocks != nblocks {
                    s.probe = LinearBlockProbe::new(nblocks, self.random_seed);
                }
            }
            Some(BlockState::Time(s)) => {
                s.millis = self.time_limit.unwrap_or(0.0);
                if s.probe.nblocks != nblocks {
                    s.probe = LinearBlockProbe::new(nblocks, self.random_seed);
                }
                if is_scan_start {
                    s.start = pgarbor_common::time::Instant::now();
                }
            }
        }
        Ok(())
    }

    /// Sample an already-materialized list of rows (e.g., a virtual catalog scan).
    pub fn sample_rows(&mut self, ex: &mut Executor, rows: Vec<Row>) -> Result<Vec<Row>> {
        self.start(ex)?;
        match self.spec.method {
            SampleMethod::Bernoulli | SampleMethod::System => {
                let mut out = Vec::new();
                let mut ticks = 0;
                for (i, row) in rows.into_iter().enumerate() {
                    ex.tick(&mut ticks)?;
                    if self.keep((i + 1) as u64)? {
                        out.push(row);
                    }
                }
                Ok(out)
            }
            SampleMethod::SystemRows | SampleMethod::SystemTime => {
                if self.spec.method == SampleMethod::SystemRows && self.row_limit == Some(0) {
                    return Ok(Vec::new());
                }
                if self.spec.method == SampleMethod::SystemTime && self.time_limit == Some(0.0) {
                    return Ok(Vec::new());
                }
                let mut map: BTreeMap<u32, Vec<Row>> = BTreeMap::new();
                let mut max_block: Option<u32> = None;
                let mut ticks = 0;
                for (i, row) in rows.into_iter().enumerate() {
                    ex.tick(&mut ticks)?;
                    let block = u32::try_from((i as u64) / ROWS_PER_BLOCK).unwrap_or(u32::MAX);
                    max_block = Some(max_block.map_or(block, |m| m.max(block)));
                    map.entry(block).or_default().push(row);
                }
                let nblocks = max_block.map_or(0, |m| m.saturating_add(1));
                self.prepare_block_sampler(nblocks, true)?;
                let mut out = Vec::new();
                loop {
                    let next_blk = match self.block_sampler.as_mut() {
                        Some(BlockState::Rows(s)) => s.next_block(),
                        Some(BlockState::Time(s)) => s.next_block(),
                        None => None,
                    };
                    let Some(block) = next_blk else {
                        break;
                    };
                    ex.tick(&mut ticks)?;
                    if let Some(block_rows) = map.remove(&block) {
                        for row in block_rows {
                            ex.tick(&mut ticks)?;
                            if let Some(BlockState::Rows(s)) = self.block_sampler.as_mut()
                                && !s.take_tuple()
                            {
                                return Ok(out);
                            }
                            out.push(row);
                        }
                    }
                }
                Ok(out)
            }
        }
    }

    /// Next sampled row for `SYSTEM_ROWS`/`SYSTEM_TIME`.
    pub fn next_block_row(&mut self, ex: &mut Executor, td: &TableDesc) -> Result<Option<(u64, RowHeader, Row)>> {
        if self.spec.method == SampleMethod::SystemRows && self.row_limit == Some(0) {
            return Ok(None);
        }
        if self.spec.method == SampleMethod::SystemTime && self.time_limit == Some(0.0) {
            return Ok(None);
        }
        if self.blocks.is_none() {
            let mut cursor = HeapCursor::for_query(td.oid);
            let none = vec![false; td.ncols()];
            let mut map: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
            let mut max_block: Option<u32> = None;
            let mut ticks = 0;
            while let Some((rowid, version, _)) = cursor.next_version(ex, td, Some(&none))? {
                ex.tick(&mut ticks)?;
                let index = version.slot.saturating_sub(1);
                let block = u32::try_from(index / ROWS_PER_BLOCK).unwrap_or(u32::MAX);
                max_block = Some(max_block.map_or(block, |m| m.max(block)));
                map.entry(block).or_default().push(rowid);
            }
            let nblocks = max_block.map_or(0, |m| m.saturating_add(1));
            self.blocks = Some((nblocks, map));
        }
        let Some(nblocks) = self.blocks.as_ref().map(|(n, _)| *n) else {
            return Ok(None);
        };
        let is_scan_start = self.current_block.is_empty()
            && matches!(self.block_sampler.as_ref(), Some(BlockState::Time(s)) if s.probe.doneblocks == 0);
        self.prepare_block_sampler(nblocks, is_scan_start)?;
        let Some((_, map)) = self.blocks.as_ref() else {
            return Ok(None);
        };
        let mut ticks = 0;
        loop {
            while let Some(rowid) = self.current_block.pop_front() {
                ex.tick(&mut ticks)?;
                if let Some(BlockState::Rows(s)) = self.block_sampler.as_ref()
                    && s.donetuples >= s.ntuples {
                        return Ok(None);
                    }
                if let Some((version, row)) = rowstore::get_row_for_query(ex, td, rowid)? {
                    if let Some(BlockState::Rows(s)) = self.block_sampler.as_mut()
                        && !s.take_tuple() {
                            return Ok(None);
                        }
                    return Ok(Some((rowid, version, row)));
                }
            }
            ex.tick(&mut ticks)?;
            let next_blk = match self.block_sampler.as_mut() {
                Some(BlockState::Rows(s)) => s.next_block(),
                Some(BlockState::Time(s)) => s.next_block(),
                None => None,
            };
            let Some(block) = next_blk else {
                return Ok(None);
            };
            if let Some(rowids) = map.get(&block) {
                self.current_block.extend(rowids.iter().copied());
            }
        }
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

    fn with_exec<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let rng = std::cell::Cell::new(1u128);
        let se = crate::context::SessionEnv::new(
            env,
            pgarbor_types::context::IoConfig::default(),
            &crate::context::NoGuc,
            &crate::context::NoServices,
            &rng,
            0,
            0,
        );
        let mut txn = crate::memtxn::MemTxn::new();
        let mut cx = crate::context::ExecContext::new(&mut txn, se);
        let mut rt = crate::runtime::Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn sample_spec(method: SampleMethod, param: Datum, repeatable: Option<f64>) -> TableSample {
        use pgarbor_sql::ir::{BoundExpr, ExprKind};
        use pgarbor_types::TypeId;
        let ty = match &param {
            Datum::Float4(_) => TypeId::FLOAT4,
            Datum::Float8(_) => TypeId::FLOAT8,
            Datum::Int8(_) => TypeId::INT8,
            _ => TypeId::INT4,
        };
        TableSample {
            method,
            percent: BoundExpr { kind: ExprKind::Const(param), ty, collation: 0 },
            repeatable: repeatable.map(|seed| BoundExpr {
                kind: ExprKind::Const(Datum::Float8(seed)),
                ty: TypeId::FLOAT8,
                collation: 0,
            }),
        }
    }

    fn make_rows(count: usize) -> Vec<Row> {
        (0..count).map(|i| vec![Datum::Int4(i as i32)]).collect()
    }

    #[test]
    fn sample_rows_bernoulli_and_system() -> Result<()> {
        with_exec(|ex| {
            let bern_rows = make_rows(100);
            let mut s0 = Sampler::new(&sample_spec(SampleMethod::Bernoulli, Datum::Float4(0.0), Some(7.0)));
            assert!(s0.sample_rows(ex, bern_rows.clone())?.is_empty());

            let mut s100 = Sampler::new(&sample_spec(SampleMethod::Bernoulli, Datum::Float4(100.0), Some(7.0)));
            assert_eq!(s100.sample_rows(ex, bern_rows.clone())?, bern_rows);

            let mut s50 = Sampler::new(&sample_spec(SampleMethod::Bernoulli, Datum::Float4(50.0), Some(42.0)));
            let first = s50.sample_rows(ex, bern_rows.clone())?;
            s50.reset();
            let second = s50.sample_rows(ex, bern_rows.clone())?;
            assert_eq!(first, second);
            assert!(!first.is_empty() && first.len() < bern_rows.len());

            // Span multiple blocks so SYSTEM 50% exercises block-level selection.
            let sys_rows = make_rows((ROWS_PER_BLOCK as usize) * 8);
            let mut sys0 = Sampler::new(&sample_spec(SampleMethod::System, Datum::Float4(0.0), Some(7.0)));
            assert!(sys0.sample_rows(ex, sys_rows.clone())?.is_empty());

            let mut sys100 = Sampler::new(&sample_spec(SampleMethod::System, Datum::Float4(100.0), Some(7.0)));
            assert_eq!(sys100.sample_rows(ex, sys_rows.clone())?, sys_rows);

            let mut sys50 = Sampler::new(&sample_spec(SampleMethod::System, Datum::Float4(50.0), Some(42.0)));
            let sys_first = sys50.sample_rows(ex, sys_rows.clone())?;
            sys50.reset();
            let sys_second = sys50.sample_rows(ex, sys_rows.clone())?;
            assert_eq!(sys_first, sys_second);
            assert!(!sys_first.is_empty() && sys_first.len() < sys_rows.len());
            assert_eq!(sys_first.len() % (ROWS_PER_BLOCK as usize), 0);
            Ok(())
        })
    }

    #[test]
    fn sample_rows_system_rows_and_system_time() -> Result<()> {
        with_exec(|ex| {
            let rows = make_rows((ROWS_PER_BLOCK as usize) * 3 + 5);

            let mut sr0 = Sampler::new(&sample_spec(SampleMethod::SystemRows, Datum::Int8(0), None));
            assert!(sr0.sample_rows(ex, rows.clone())?.is_empty());

            let mut srk = Sampler::new(&sample_spec(SampleMethod::SystemRows, Datum::Int8(7), None));
            let got1 = srk.sample_rows(ex, rows.clone())?;
            assert_eq!(got1.len(), 7);
            srk.reset();
            let got2 = srk.sample_rows(ex, rows.clone())?;
            assert_eq!(got1, got2);

            let mut st0 = Sampler::new(&sample_spec(SampleMethod::SystemTime, Datum::Float8(0.0), None));
            assert!(st0.sample_rows(ex, rows.clone())?.is_empty());

            let mut st_pos = Sampler::new(&sample_spec(SampleMethod::SystemTime, Datum::Float8(10_000.0), None));
            let st_got = st_pos.sample_rows(ex, rows.clone())?;
            assert_eq!(st_got.len(), rows.len());
            Ok(())
        })
    }

    #[test]
    fn sample_rows_system_rows_rescan_updates_limit_and_nblocks() -> Result<()> {
        with_exec(|ex| {
            let small = make_rows((ROWS_PER_BLOCK as usize) + 5);
            let large = make_rows((ROWS_PER_BLOCK as usize) * 4 + 5);

            // Parameterized rescan with different ntuples, keeping traversal repeatable when unchanged.
            let mut sr = Sampler::new(&sample_spec(SampleMethod::SystemRows, Datum::Int8(3), None));
            let got_3a = sr.sample_rows(ex, small.clone())?;
            assert_eq!(got_3a.len(), 3);

            sr.reset();
            sr.spec = sample_spec(SampleMethod::SystemRows, Datum::Int8(7), None);
            let got_7 = sr.sample_rows(ex, small.clone())?;
            assert_eq!(got_7.len(), 7);

            sr.reset();
            sr.spec = sample_spec(SampleMethod::SystemRows, Datum::Int8(3), None);
            let got_3b = sr.sample_rows(ex, small.clone())?;
            assert_eq!(got_3b, got_3a);

            // Growing nblocks across rescans, including 0 -> N rows.
            let mut growing = Sampler::new(&sample_spec(SampleMethod::SystemRows, Datum::Int8(5), None));
            assert!(growing.sample_rows(ex, Vec::new())?.is_empty());

            growing.reset();
            let after_zero = growing.sample_rows(ex, small)?;
            assert_eq!(after_zero.len(), 5);

            growing.reset();
            let grown_1 = growing.sample_rows(ex, large.clone())?;
            assert_eq!(grown_1.len(), 5);

            growing.reset();
            let grown_2 = growing.sample_rows(ex, large)?;
            assert_eq!(grown_2, grown_1);
            Ok(())
        })
    }

    #[test]
    fn sample_rows_system_time_rescan_updates_limit() -> Result<()> {
        with_exec(|ex| {
            let rows = make_rows((ROWS_PER_BLOCK as usize) * 2 + 3);
            let expected = rows.len();
            let mut st = Sampler::new(&sample_spec(SampleMethod::SystemTime, Datum::Float8(10_000.0), None));
            assert_eq!(st.sample_rows(ex, rows.clone())?.len(), expected);
            assert!(matches!(&st.block_sampler, Some(BlockState::Time(s)) if s.millis == 10_000.0));

            st.reset();
            st.spec = sample_spec(SampleMethod::SystemTime, Datum::Float8(0.0), None);
            assert!(st.sample_rows(ex, rows.clone())?.is_empty());

            st.reset();
            st.spec = sample_spec(SampleMethod::SystemTime, Datum::Float8(5_000.0), None);
            assert_eq!(st.sample_rows(ex, rows)?.len(), expected);
            assert!(matches!(&st.block_sampler, Some(BlockState::Time(s)) if s.millis == 5_000.0));
            Ok(())
        })
    }

    #[test]
    fn next_block_row_rescan_updates_limits_and_ticks() -> Result<()> {
        with_exec(|ex| {
            let td = TableDesc {
                oid: 99_999,
                schema: "public".into(),
                name: "ts_test".into(),
                kind: pgarbor_catalog::RelKind::Table,
                cols: Vec::new(),
                indexes: Vec::new(),
                unfinished: Vec::new(),
                checks: Vec::new(),
                virtual_not_null: Vec::new(),
                stored_generated: Vec::new(),
                fks_out: Vec::new(),
                fks_in: Vec::new(),
                renamed_labels: None,
                toast_target: None,
                fill_reserve: 0,
            };
            let mut sr = Sampler::new(&sample_spec(SampleMethod::SystemRows, Datum::Int8(3), None));
            sr.blocks = Some((2, BTreeMap::new()));
            sr.start(ex)?;
            assert!(sr.next_block_row(ex, &td)?.is_none());
            assert!(matches!(&sr.block_sampler, Some(BlockState::Rows(s)) if s.ntuples == 3 && s.probe.nblocks == 2));

            sr.reset();
            sr.spec = sample_spec(SampleMethod::SystemRows, Datum::Int8(7), None);
            sr.blocks = Some((4, BTreeMap::new()));
            sr.start(ex)?;
            assert!(sr.next_block_row(ex, &td)?.is_none());
            assert!(matches!(&sr.block_sampler, Some(BlockState::Rows(s)) if s.ntuples == 7 && s.probe.nblocks == 4));

            sr.reset();
            sr.spec = sample_spec(SampleMethod::SystemRows, Datum::Int8(3), None);
            sr.start(ex)?;
            assert!(sr.next_block_row(ex, &td)?.is_none());
            assert!(matches!(&sr.block_sampler, Some(BlockState::Rows(s)) if s.ntuples == 3 && s.probe.nblocks == 4));

            let mut st = Sampler::new(&sample_spec(SampleMethod::SystemTime, Datum::Float8(10_000.0), None));
            st.blocks = Some((2, BTreeMap::new()));
            st.start(ex)?;
            assert!(st.next_block_row(ex, &td)?.is_none());
            let initial_start = match &st.block_sampler {
                Some(BlockState::Time(s)) => {
                    assert_eq!(s.millis, 10_000.0);
                    s.start
                }
                _ => return Err(PgError::internal("expected SystemTime block sampler")),
            };
            // Mid-scan call must not reset start timestamp.
            if let Some(BlockState::Time(s)) = st.block_sampler.as_mut() {
                s.probe.doneblocks = 1;
            }
            st.prepare_block_sampler(2, false)?;
            assert!(matches!(&st.block_sampler, Some(BlockState::Time(s)) if s.start == initial_start));

            st.reset();
            st.spec = sample_spec(SampleMethod::SystemTime, Datum::Float8(5_000.0), None);
            st.blocks = Some((3, BTreeMap::new()));
            st.start(ex)?;
            assert!(st.next_block_row(ex, &td)?.is_none());
            assert!(matches!(&st.block_sampler, Some(BlockState::Time(s)) if s.millis == 5_000.0 && s.probe.nblocks == 3));
            Ok(())
        })
    }
}
