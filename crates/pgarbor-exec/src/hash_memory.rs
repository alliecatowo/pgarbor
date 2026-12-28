//! The memory hashed grouping takes, which `EXPLAIN ANALYZE` shows (PG `hash_agg_update_metrics`): that of PostgreSQL's
//! hash tables and memory contexts for the same groups, as the page counts of EXPLAIN are those of its page layout.
use pgarbor_common::{Oid, Result};
use pgarbor_plan::plan::AggCall;
use pgarbor_types::catalog_data::{builtin_aggregate, builtin_proc};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::numeric::Numeric;
use pgarbor_types::physical::{align_up, max_align, stored_size, value_size};
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::ExecContext;
use crate::memory_model::{hash_mem, minimal_tuple, work_mem, AllocSet, FIRST_BLOCK};

/// About what a block of the context of the tuples needs for itself.
const BLOCK_HEADER: usize = 48;
/// The largest block of a context by default.
const LARGEST_BLOCK: usize = 8 << 20;
/// `sizeof(TupleHashEntryData)`.
const BUCKET: usize = 16;
/// `sizeof(AggStatePerGroupData)`.
const CALL_STATE: usize = 16;
/// `sizeof(ExprEvalStep)`, and how many an expression starts with.
const EXPR_STEP: usize = 64;
const EXPR_STEPS: usize = 16;

/// A memory context whose chunks are freed together (PG `bump.c`). Its blocks grow up to `largest`.
#[derive(Clone, Debug)]
struct Arena {
    allocated: usize,
    free: usize,
    next: usize,
    largest: usize,
}

impl Arena {
    fn new(largest: usize) -> Arena {
        Arena { allocated: FIRST_BLOCK, free: FIRST_BLOCK - BLOCK_HEADER, next: FIRST_BLOCK, largest }
    }

    fn add(&mut self, chunk: usize) {
        if chunk > self.free {
            let block = self.next.max(align_up(chunk + BLOCK_HEADER, 1024));
            self.allocated += block;
            self.free = block - BLOCK_HEADER;
            self.next = (self.next * 2).min(self.largest);
        }
        self.free -= chunk;
    }
}

/// What a group keeps of a transition value outside of its tuple, by the aggregate.
#[derive(Clone, Debug)]
enum Kept {
    /// Nothing: it is passed by value.
    Inline,
    /// A value of this size, changed in place. It is there from the start.
    Fixed(usize),
    /// The same, made by the first row (`makeInt128AggState`).
    Made(usize),
    /// A copy of the last value, replaced by the next.
    Copy { ty: Oid, next: Next, first: Option<usize> },
    /// `NumericAggState`, with the sum of the squares or without.
    Numeric { squares: bool },
    /// `ArrayBuildState`, for elements of the type.
    Array(Oid),
    /// `StringInfo`.
    Text(Oid),
}

/// Where the transition function takes its result from.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Next {
    /// The new value or the one it has (`text_larger`).
    Either,
    /// The one it has.
    First,
    /// Made anew for each row.
    New,
}

/// Digits of a `NumericSumAccum`.
#[derive(Clone, Debug, Default)]
struct Sum {
    digits: i64,
    weight: i64,
    carry_space: bool,
}

/// What one group keeps now.
#[derive(Clone, Debug)]
enum Held {
    Nothing,
    Chunk(usize),
    Numeric(Box<[Sum; 2]>),
    Array { len: usize, room: usize },
    Text { len: usize, room: usize },
}

/// A transition value the calls of the query share if they are the same up to the final function.
#[derive(Clone, Debug)]
struct Transition {
    kept: Kept,
    /// The argument comes out of a stored row, where short values have short headers.
    stored: bool,
}

#[derive(Clone, Debug)]
struct Table {
    buckets: usize,
    groups: usize,
    /// For each group, and in it for each transition.
    held: Vec<Vec<Held>>,
}

/// Memory of the hash tables of one node with their groups.
#[derive(Clone, Debug)]
pub(crate) struct HashMemory {
    /// The tables themselves.
    meta: AllocSet,
    /// An expression context for each.
    contexts: usize,
    tables: Vec<Table>,
    tuples: Arena,
    values: AllocSet,
    transitions: Vec<Transition>,
    /// The transition of each call. Only the first call that has one is followed.
    calls: Vec<Option<usize>>,
    /// The most it took before a rescan emptied it.
    peak: usize,
    /// A transition state could not be sized, so there is no figure to report.
    unsized_state: bool,
}

impl HashMemory {
    /// For hash tables with this many keys and expected groups, and `calls`; `stored` tells for each call whether its
    /// first argument comes out of a stored row. `None` if a call keeps a state whose size is not known here.
    pub(crate) fn new(
        cx: &ExecContext,
        tables: &[(usize, f64)],
        calls: &[AggCall],
        stored: &[bool],
    ) -> Option<HashMemory> {
        // PG `hash_create_memory`: a context grows by at most a sixteenth of work_mem at a time.
        let largest = previous_power_of_two(work_mem(cx) / 16).clamp(FIRST_BLOCK, LARGEST_BLOCK);
        let mut transitions = Vec::new();
        let mut followed = Vec::with_capacity(calls.len());
        for (i, call) in calls.iter().enumerate() {
            let shared = calls[..i].iter().any(|other| shares_state(cx, other, call));
            followed.push((!shared).then_some(transitions.len()));
            if !shared {
                transitions.push(Transition { kept: kept(cx, call)?, stored: stored.get(i).copied().unwrap_or(false) });
            }
        }
        // PG `hash_agg_set_limits` + `hash_choose_num_buckets`: cap the initial bucket count
        // using the hash memory limit and per-entry size so an inflated group estimate cannot
        // reserve tens of megabytes for a handful of actual groups.
        let hash_mem_limit = hash_mem(cx);
        let entry_sizes: Vec<usize> = tables.iter().map(|&(keys, _)| hash_agg_entry_size(keys, &transitions)).collect();
        let total_entry: f64 = tables
            .iter()
            .zip(&entry_sizes)
            .map(|(&(_, expected), &entry_size)| expected.max(1.0) * entry_size as f64)
            .sum();
        let mem_limit = if total_entry <= hash_mem_limit as f64 {
            hash_mem_limit
        } else {
            (hash_mem_limit as f64 * 0.75) as usize
        };
        let per_table_mem = mem_limit / tables.len().max(1);
        let mut meta = AllocSet::new(LARGEST_BLOCK);
        let tables: Vec<Table> = tables
            .iter()
            .zip(entry_sizes)
            .map(|(&(keys, expected), entry_size)| {
                let buckets = hash_choose_num_buckets(entry_size, expected, per_table_mem);
                add_table(&mut meta, keys, buckets);
                Table { buckets, groups: 0, held: Vec::new() }
            })
            .collect();
        Some(HashMemory {
            meta,
            contexts: tables.len() * FIRST_BLOCK,
            tables,
            tuples: Arena::new(largest),
            values: AllocSet::new(largest),
            transitions,
            calls: followed,
            peak: 0,
            unsized_state: false,
        })
    }

    /// Table `table` has a new group with these keys. `None` if their size is not known here.
    pub(crate) fn add_group(&mut self, cx: &ExecContext, table: usize, types: &[TypeId], keys: &[Datum]) -> Option<()> {
        let table = self.tables.get_mut(table)?;
        // The table doubles when it is nine tenths full.
        if table.groups >= table.buckets * 9 / 10 {
            self.meta.alloc(2 * table.buckets * BUCKET);
            self.meta.free(table.buckets * BUCKET);
            table.buckets *= 2;
        }
        table.groups += 1;
        self.tuples.add(max_align(minimal_tuple(cx, types, keys)?) + self.transitions.len() * CALL_STATE);
        let mut held = Vec::with_capacity(self.transitions.len());
        for transition in &self.transitions {
            held.push(match transition.kept {
                Kept::Fixed(size) | Kept::Copy { first: Some(size), .. } => {
                    self.values.alloc(size);
                    Held::Chunk(size)
                }
                _ => Held::Nothing,
            });
        }
        table.held.push(held);
        Some(())
    }

    /// Call `call` of group `group` took a row with the arguments `args`. `state` gives the transition value it has now.
    /// A state whose size is not known here ends the report, never the query.
    pub(crate) fn transition(
        &mut self,
        cx: &ExecContext,
        at: (usize, usize, usize),
        args: &[Datum],
        state: impl FnOnce() -> Result<Datum>,
    ) {
        if !self.unsized_state && self.follow(cx, at, args, state).is_err() {
            self.unsized_state = true;
        }
    }

    fn follow(
        &mut self,
        cx: &ExecContext,
        (table, group, call): (usize, usize, usize),
        args: &[Datum],
        state: impl FnOnce() -> Result<Datum>,
    ) -> Result<()> {
        let Some(nth) = self.calls.get(call).copied().flatten() else { return Ok(()) };
        let held = self.tables.get_mut(table).and_then(|t| t.held.get_mut(group)).and_then(|g| g.get_mut(nth));
        let (Some(transition), Some(held)) = (self.transitions.get(nth), held) else { return Ok(()) };
        let env = &cx.se.env;
        let values = &mut self.values;
        let arg = args.first().filter(|a| !a.is_null());
        match (&transition.kept, &mut *held) {
            (Kept::Inline | Kept::Fixed(_), _) | (Kept::Made(_), Held::Chunk(_)) => {}
            (Kept::Made(size), _) => {
                values.alloc(*size);
                *held = Held::Chunk(*size);
            }
            (Kept::Copy { ty, next, .. }, _) => {
                let now = state()?;
                let old = match held {
                    Held::Chunk(size) => Some(*size),
                    _ => None,
                };
                let is_new = match next {
                    Next::First => old.is_none(),
                    Next::Either => old.is_none() || arg == Some(&now),
                    Next::New => arg.is_some(),
                };
                if now.is_null() || !is_new {
                    return Ok(());
                }
                let short = transition.stored && *next != Next::New;
                let size = if short { stored_size(env, *ty, &now)? } else { value_size(env, *ty, &now)? };
                values.alloc(size);
                if let Some(old) = old {
                    values.free(old);
                }
                *held = Held::Chunk(size);
            }
            (Kept::Numeric { squares }, _) => {
                if !matches!(held, Held::Numeric(_)) {
                    values.alloc(NUMERIC_STATE);
                    *held = Held::Numeric(Box::default());
                }
                if let (Held::Numeric(sums), Some(Datum::Numeric(n))) = (held, arg) {
                    sums[0].add(values, n);
                    if *squares {
                        sums[1].add(values, &pgarbor_types::numeric::arith::mul(n, n)?);
                    }
                }
            }
            (Kept::Array(element), _) => {
                if !matches!(held, Held::Array { .. }) {
                    values.alloc(ARRAY_STATE);
                    values.alloc(8 * ARRAY_ROOM);
                    values.alloc(ARRAY_ROOM);
                    *held = Held::Array { len: 0, room: ARRAY_ROOM };
                }
                if let Held::Array { len, room } = held {
                    if *len >= *room {
                        values.grow(8 * *room, 16 * *room);
                        values.grow(*room, 2 * *room);
                        *room *= 2;
                    }
                    *len += 1;
                }
                if let Some(value) = arg.filter(|_| !passed_by_value(cx, *element)) {
                    values.alloc(value_size(env, *element, value)?);
                }
            }
            (Kept::Text(ty), _) => {
                let Some(value) = arg else { return Ok(()) };
                if !matches!(held, Held::Text { .. }) {
                    values.alloc(24);
                    values.alloc(TEXT_ROOM);
                    *held = Held::Text { len: 0, room: TEXT_ROOM };
                }
                if let Held::Text { len, room } = held {
                    let delimiter = args.get(1).filter(|a| !a.is_null());
                    for part in delimiter.into_iter().chain([value]) {
                        let end = *len + value_size(env, *ty, part)?.saturating_sub(4);
                        let old = *room;
                        while *room < end + 1 {
                            *room *= 2;
                        }
                        values.grow(old, *room);
                        *len = end;
                    }
                }
            }
        }
        Ok(())
    }

    /// The tables are emptied to be filled again. They keep their buckets, and the most memory ever taken is what counts.
    pub(crate) fn clear(&mut self) {
        self.peak = self.bytes();
        for table in &mut self.tables {
            table.groups = 0;
            table.held.clear();
        }
        self.tuples = Arena::new(self.tuples.largest);
        self.values.reset();
    }

    fn bytes(&self) -> usize {
        (self.meta.allocated() + self.contexts + self.tuples.allocated + self.values.allocated()).max(self.peak)
    }

    pub(crate) fn kilobytes(&self) -> Option<u64> {
        (!self.unsized_state).then(|| self.bytes().div_ceil(1024) as u64)
    }
}

/// `sizeof(NumericAggState)`.
const NUMERIC_STATE: usize = 168;
/// `sizeof(ArrayBuildState)`, and the elements it has room for at first.
const ARRAY_STATE: usize = 48;
const ARRAY_ROOM: usize = 8;
/// `STRINGINFO_DEFAULT_SIZE`.
const TEXT_ROOM: usize = 1024;
/// `sizeof(Int128AggState)` and `sizeof(IntervalAggState)`.
const INT128_STATE: usize = 48;
const INTERVAL_STATE: usize = 40;

impl Sum {
    /// PG `accum_sum_rescale` for the next number: its digits get room for those of `n` and for a carry.
    fn add(&mut self, values: &mut AllocSet, n: &Numeric) {
        // NaN and infinities are only counted.
        let Some(n) = n.as_decimal() else { return };
        let (groups, weight) = pgarbor_types::numeric::funcs::nbase_groups(n);
        let (digits, weight) = (groups.len() as i64, weight);
        let mut wanted = (self.digits, self.weight);
        if weight >= self.weight {
            wanted.1 = weight + 1;
            wanted.0 += wanted.1 - self.weight;
        } else if !self.carry_space {
            wanted = (self.digits + 1, self.weight + 1);
        }
        let missing = (digits - weight) - (wanted.0 - wanted.1);
        wanted.0 += missing.max(0);
        if wanted == (self.digits, self.weight) {
            return;
        }
        for _sign in 0..2 {
            values.alloc(4 * wanted.0.max(0) as usize);
        }
        if self.digits > 0 {
            for _sign in 0..2 {
                values.free(4 * self.digits as usize);
            }
        }
        *self = Sum { digits: wanted.0, weight: wanted.1, carry_space: true };
    }
}

/// What PG `BuildTupleHashTable` allocates for a table with `keys` columns.
fn add_table(meta: &mut AllocSet, keys: usize, buckets: usize) {
    // `TupleHashTableData` and `tuplehash_hash`, then the buckets.
    meta.alloc(112);
    meta.alloc(48);
    meta.alloc(buckets * BUCKET);
    // The slot of the keys: `TupleDescData` and `MinimalTupleTableSlot`.
    meta.alloc(24 + 116 * keys);
    meta.alloc(112 + 8 * keys + max_align(keys));
    // The expression for the hash value: two steps and a function call for each key.
    let expression = |meta: &mut AllocSet, steps: usize, functions: usize| {
        meta.alloc(120);
        let mut room = EXPR_STEPS;
        meta.alloc(room * EXPR_STEP);
        while steps > room {
            meta.grow(room * EXPR_STEP, 2 * room * EXPR_STEP);
            room *= 2;
        }
        for _ in 0..functions {
            meta.alloc(48);
        }
    };
    expression(meta, 2 * keys + 1, keys);
    if keys > 1 {
        meta.alloc(16);
    }
    // The one that compares the keys: four steps, a function and a call of it for each.
    expression(meta, 4 * keys + 3, 2 * keys);
    meta.alloc(64);
    meta.alloc(64);
    meta.free(64);
    if keys > 5 {
        meta.alloc(128);
        meta.alloc(128);
        meta.free(128);
    }
    // `ExprContext`.
    meta.alloc(144);
}

/// `transfn`, `transtype` and `initcond` of an aggregate.
fn definition(cx: &ExecContext, aggregate: Oid) -> Option<(String, Oid, Option<String>)> {
    if let Some(def) = builtin_aggregate(aggregate) {
        return Some((def.transfn.to_string(), def.transtype, def.initval.map(str::to_string)));
    }
    let def = cx.se.env.snapshot().aggregate_def(aggregate)?;
    let transfn = builtin_proc(def.transfn).map_or_else(|| def.transfn.to_string(), |p| p.name.to_string());
    Some((transfn, def.transtype, def.initval.clone()))
}

/// Whether two calls have one transition value (PG `find_compatible_trans`).
fn shares_state(cx: &ExecContext, a: &AggCall, b: &AggCall) -> bool {
    (&a.args, &a.filter, a.star, &a.arg_types) == (&b.args, &b.filter, b.star, &b.arg_types)
        && (a.agg == b.agg || definition(cx, a.agg).is_some_and(|d| definition(cx, b.agg) == Some(d)))
}

fn kept(cx: &ExecContext, call: &AggCall) -> Option<Kept> {
    let (transfn, transtype, initval) = definition(cx, call.agg)?;
    // A function is there with its schema if its name does not tell it.
    let transfn = transfn.rsplit('.').next().unwrap_or_default().to_string();
    if transtype == oids::INTERNAL {
        return Some(match transfn.as_str() {
            "int2_accum" | "int4_accum" | "int8_accum" | "int8_avg_accum" => Kept::Made(INT128_STATE),
            "interval_avg_accum" => Kept::Made(INTERVAL_STATE),
            "numeric_avg_accum" => Kept::Numeric { squares: false },
            "numeric_accum" => Kept::Numeric { squares: true },
            "array_agg_transfn" => Kept::Array(call.arg_types.first()?.oid),
            "string_agg_transfn" | "bytea_string_agg_transfn" => Kept::Text(call.arg_types.first()?.oid),
            _ => return None,
        });
    }
    // An array of 8-byte numbers, as many as it starts with.
    if let (oids::INT8_ARRAY | oids::FLOAT8_ARRAY, Some(initial)) = (transtype, &initval) {
        return Some(Kept::Fixed(24 + 8 * (initial.matches(',').count() + 1)));
    }
    let polymorphic = pgarbor_types::registry::is_polymorphic(transtype);
    let ty = if polymorphic { call.arg_types.first()?.oid } else { transtype };
    if passed_by_value(cx, ty) {
        return Some(Kept::Inline);
    }
    let next = match transfn.as_str() {
        "any_value_transfn" => Next::First,
        name if name.ends_with("larger") || name.ends_with("smaller") => Next::Either,
        _ => Next::New,
    };
    let first = match initval {
        // The text of the initial value has about its length.
        Some(initial) => Some(cx.se.env.type_info(ty).filter(|t| t.len > 0).map_or(4 + initial.len(), |t| t.len as usize)),
        None => None,
    };
    Some(Kept::Copy { ty, next, first })
}

fn passed_by_value(cx: &ExecContext, ty: Oid) -> bool {
    cx.se.env.type_info(ty).is_some_and(|t| t.byval)
}

fn previous_power_of_two(n: usize) -> usize {
    if n.is_power_of_two() { n } else { n.next_power_of_two() / 2 }
}

/// Conservative equivalent of PG `hash_agg_entry_size` when `plan_width` is not passed in.
fn hash_agg_entry_size(keys: usize, transitions: &[Transition]) -> usize {
    // PG `MAXALIGN(SizeofMinimalTupleHeader) + tupleWidth`, estimating 8 bytes per key column.
    let tuple_chunk = max_align(16usize.saturating_add(keys.saturating_mul(8)));
    let pergroup = transitions.len().saturating_mul(CALL_STATE);
    let trans_space: usize = transitions
        .iter()
        .map(|t| match t.kept {
            Kept::Inline | Kept::Copy { first: None, .. } => 0,
            Kept::Fixed(sz) | Kept::Made(sz) | Kept::Copy { first: Some(sz), .. } => sz,
            Kept::Numeric { .. } => NUMERIC_STATE,
            Kept::Array(_) => ARRAY_STATE,
            Kept::Text(_) => 24 + TEXT_ROOM,
        })
        .fold(0usize, usize::saturating_add);
    let trans_chunk = if trans_space > 0 {
        8usize.saturating_add(trans_space.min(1 << 28).next_power_of_two())
    } else {
        0
    };
    BUCKET.saturating_add(tuple_chunk).saturating_add(pergroup).saturating_add(trans_chunk)
}

/// PG `hash_choose_num_buckets` followed by `simplehash.h`'s `SH_FILLFACTOR` (0.9) and power-of-two sizing.
fn hash_choose_num_buckets(entry_size: usize, expected: f64, memory: usize) -> usize {
    let max_nbuckets = ((memory / entry_size.max(1)) >> 1).max(1);
    let ngroups = (expected.max(1.0).min(max_nbuckets as f64) as usize).max(1);
    let scaled = ((ngroups as f64 / 0.9) as usize).max(2);
    scaled.checked_next_power_of_two().unwrap_or(1 << 28)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{GucAccess, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::memory_model::hash_mem;
    use pgarbor_common::PgError;
    use pgarbor_types::context::IoConfig;
    use std::cell::Cell;

    struct SmallWorkMemGuc(&'static str);

    impl GucAccess for SmallWorkMemGuc {
        fn get(&self, name: &str) -> Option<String> {
            match name {
                "work_mem" => Some(self.0.to_string()),
                "hash_mem_multiplier" => Some("2.0".to_string()),
                _ => None,
            }
        }
        fn set(&self, _name: &str, _value: &str, _is_local: bool) -> Result<String> {
            Err(PgError::internal("read-only"))
        }
        fn check_setting(&self, _name: &str, _value: &str) -> Result<()> {
            Err(PgError::internal("read-only"))
        }
        fn check_reset(&self, _name: &str) -> Result<()> {
            Err(PgError::internal("read-only"))
        }
        fn check_parameter_name(&self, _name: &str) -> Result<()> {
            Err(PgError::internal("read-only"))
        }
        fn settings(&self) -> Result<Vec<pgarbor_catalog::session::SettingRow>> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn initial_buckets_capped_by_hash_mem() {
        let mut txn = MemTxn::new();
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let guc = SmallWorkMemGuc("64kB");
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let cx = ExecContext::new(&mut txn, se);

        let limit_kb = (hash_mem(&cx) / 1024) as u64;
        assert_eq!(limit_kb, 128);

        for expected in [10_000_000.0, f64::INFINITY] {
            let mut mem = HashMemory::new(&cx, &[(1, expected)], &[], &[]).expect("hash memory");
            for i in 0..5 {
                mem.add_group(&cx, 0, &[TypeId::INT4], &[Datum::Int4(i)]).expect("add group");
            }
            let kb = mem.kilobytes().expect("kb");
            assert!(kb <= limit_kb, "expected {kb}kB <= {limit_kb}kB for estimate {expected}");
            assert!(mem.tables[0].buckets <= 2048, "buckets={}", mem.tables[0].buckets);
        }
    }
}
