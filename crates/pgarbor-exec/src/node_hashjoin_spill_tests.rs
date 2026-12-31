//! Hash-join multi-batch spill, direct projection, and `next_into` tests, split from `node_hashjoin_tests.rs`.

use std::cell::Cell;

use pgarbor_types::context::IoConfig;
use pgarbor_types::TypeId;

use super::super::*;
use super::{drain, flag_row, int_row, join, with_executor};
use crate::context::{ExecContext, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::{Executor, Runtime};

/// Sort rows into a canonical multiset order for spill vs unspilled parity checks.
fn sorted_rows(mut rows: Vec<Row>) -> Vec<String> {
    let mut out: Vec<String> = rows.drain(..).map(|r| format!("{r:?}")).collect();
    out.sort_unstable();
    out
}

struct WorkMemGuc {
    work_mem: &'static str,
    multiplier: &'static str,
}

impl crate::context::GucAccess for WorkMemGuc {
    fn get(&self, name: &str) -> Option<String> {
        match name {
            "work_mem" => Some(self.work_mem.to_string()),
            "hash_mem_multiplier" => Some(self.multiplier.to_string()),
            _ => None,
        }
    }
    fn set(&self, _name: &str, _value: &str, _is_local: bool) -> Result<String> {
        Err(PgError::internal("WorkMemGuc is read-only"))
    }
    fn check_setting(&self, _name: &str, _value: &str) -> Result<()> {
        Err(PgError::internal("WorkMemGuc is read-only"))
    }
    fn check_reset(&self, _name: &str) -> Result<()> {
        Err(PgError::internal("WorkMemGuc is read-only"))
    }
    fn check_parameter_name(&self, _name: &str) -> Result<()> {
        Err(PgError::internal("WorkMemGuc is read-only"))
    }
    fn settings(&self) -> Result<Vec<pgarbor_catalog::session::SettingRow>> {
        Ok(Vec::new())
    }
}

fn with_work_mem<T>(work_mem: &'static str, multiplier: &'static str, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let mut txn = MemTxn::new();
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    let guc = WorkMemGuc { work_mem, multiplier };
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex)
}

fn spill_dataset() -> (Vec<Row>, Vec<Row>) {
    let mut inner = Vec::with_capacity(3200);
    let mut outer = Vec::with_capacity(1600);
    // Distinct matching and unmatched inner keys, including text payloads so rows exceed 64kB.
    for i in 0..2500i32 {
        inner.push(vec![Datum::Int4(i), Datum::Text(format!("inner-{i:05}-payload"))]);
    }
    // Duplicate keys on both sides.
    for d in 0..50i32 {
        for k in 0..5i32 {
            inner.push(vec![Datum::Int4(k * 7), Datum::Text(format!("dup-in-{k}-{d}"))]);
        }
    }
    // NULL keys on inner side.
    for n in 0..20i32 {
        inner.push(vec![Datum::Null, Datum::Text(format!("null-in-{n}"))]);
    }
    // Outer rows: overlapping, disjoint, duplicate, and NULL keys.
    for i in (0..3000i32).step_by(2) {
        outer.push(vec![Datum::Int4(i), Datum::Text(format!("outer-{i:05}-payload"))]);
    }
    for d in 0..10i32 {
        outer.push(vec![Datum::Int4(7), Datum::Text(format!("dup-out-{d}"))]);
    }
    for n in 0..15i32 {
        outer.push(vec![Datum::Null, Datum::Text(format!("null-out-{n}"))]);
    }
    (outer, inner)
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn multi_batch_spill_matches_unspilled_for_all_join_types() -> Result<()> {
    let (outer, inner) = spill_dataset();
    let all_types = [
        JoinType::Inner,
        JoinType::Left,
        JoinType::Right,
        JoinType::Full,
        JoinType::Semi,
        JoinType::Anti,
        JoinType::RightSemi,
        JoinType::RightAnti,
    ];
    for jt in all_types {
        let mut unspilled_op = join(jt, outer.clone(), inner.clone(), None)?;
        unspilled_op.hash_mem_limit = Some(64 << 20);
        let expected = with_executor(|ex| drain(&mut unspilled_op, ex))?;
        assert!(
            unspilled_op.spill.as_ref().is_some_and(|s| s.nbatch == 1),
            "unspilled run unexpectedly spilled for {jt:?}"
        );

        let mut spilled_op = join(jt, outer.clone(), inner.clone(), None)?;
        // Exercise work_mem = '64kB' with multiplier 1.0 (hash_mem = 64 KiB) via ExecContext GUC.
        let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled_op, ex))?;
        let report = spilled_op.scan_counters().hash_table.expect("spilled hash_table report");
        assert!(report.batches > 1, "expected batches > 1 for {jt:?}, got {}", report.batches);
        assert_eq!(report.first_batches, 1, "expected original_batches == 1 for {jt:?}");
        assert!(report.kilobytes > 0, "expected peak_memory_kb > 0 for {jt:?}");
        assert_eq!(
            sorted_rows(got),
            sorted_rows(expected),
            "row parity mismatch for spilled {jt:?} (batches={})",
            report.batches
        );
        assert_eq!(
            spilled_op.spill.as_ref().map(|s| s.disk.current_bytes()),
            Some(0),
            "temp spill files were not cleaned up for {jt:?}"
        );
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn multi_batch_spill_handles_skew_and_all_null_keys() -> Result<()> {
    // Heavy skew interleaved with distinct keys: must spill cleanly with batches > 1 and
    // preserve every duplicate and NULL-key row.
    let mut inner = Vec::with_capacity(2500);
    for i in 0..2000i32 {
        inner.push(vec![Datum::Int4(42), Datum::Text(format!("skew-{i:04}-xxxxxxxxxxxxxxxx"))]);
        if i % 4 == 0 {
            let k = 1000 + i;
            inner.push(vec![Datum::Int4(k), Datum::Text(format!("dist-{k:04}-yyyyyyyyyyyyyyyy"))]);
        }
    }
    let outer = vec![
        vec![Datum::Int4(42), Datum::Text("probe-skew".into())],
        vec![Datum::Int4(1040), Datum::Text("probe-dist".into())],
        vec![Datum::Int4(9999), Datum::Text("probe-miss".into())],
        vec![Datum::Null, Datum::Text("probe-null".into())],
    ];
    for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full, JoinType::RightAnti] {
        let mut unspilled = join(jt, outer.clone(), inner.clone(), None)?;
        unspilled.hash_mem_limit = Some(64 << 20);
        let want = with_executor(|ex| drain(&mut unspilled, ex))?;

        let mut spilled = join(jt, outer.clone(), inner.clone(), None)?;
        let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
        let report = spilled.scan_counters().hash_table.expect("spill report");
        assert!(report.batches > 1, "expected skew run to spill for {jt:?}");
        assert_eq!(sorted_rows(got), sorted_rows(want), "skew mismatch for {jt:?}");
        assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
    }

    // All-leading skew followed by distinct keys: PG disables growth when a split makes no
    // progress, terminating cleanly with exact parity.
    let mut leading_skew = Vec::with_capacity(2200);
    for i in 0..2000i32 {
        leading_skew.push(vec![Datum::Int4(42), Datum::Text(format!("lead-{i:04}-xxxxxxxx"))]);
    }
    for i in 1000..1200i32 {
        leading_skew.push(vec![Datum::Int4(i), Datum::Text(format!("tail-{i:04}-yyyyyyyy"))]);
    }
    let mut unspilled = join(JoinType::Full, outer.clone(), leading_skew.clone(), None)?;
    unspilled.hash_mem_limit = Some(64 << 20);
    let want = with_executor(|ex| drain(&mut unspilled, ex))?;
    let mut guarded = join(JoinType::Full, outer, leading_skew, None)?;
    let got = with_work_mem("64kB", "1.0", |ex| drain(&mut guarded, ex))?;
    assert_eq!(sorted_rows(got), sorted_rows(want));
    assert_eq!(guarded.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));

    // All NULL inner keys: cannot be partitioned across batches, must terminate cleanly
    // and never lose unmatched NULL-key rows.
    let null_inner: Vec<Row> = (0..1500i32)
        .map(|i| vec![Datum::Null, Datum::Text(format!("null-inner-{i:04}-payload"))])
        .collect();
    let null_outer = vec![
        vec![Datum::Null, Datum::Text("null-outer".into())],
        vec![Datum::Int4(1), Datum::Text("non-null-outer".into())],
    ];
    for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full, JoinType::Anti, JoinType::RightAnti] {
        let mut unspilled = join(jt, null_outer.clone(), null_inner.clone(), None)?;
        unspilled.hash_mem_limit = Some(64 << 20);
        let want = with_executor(|ex| drain(&mut unspilled, ex))?;

        let mut spilled = join(jt, null_outer.clone(), null_inner.clone(), None)?;
        let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
        assert_eq!(sorted_rows(got), sorted_rows(want), "all-null mismatch for {jt:?}");
        assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn multi_batch_spill_rescan_replays_exact_rows_and_tracks_builds() -> Result<()> {
    let (outer, inner) = spill_dataset();
    for jt in [JoinType::Inner, JoinType::Left, JoinType::Full, JoinType::RightAnti] {
        let mut unspilled = join(jt, outer.clone(), inner.clone(), None)?;
        unspilled.hash_mem_limit = Some(64 << 20);
        let want = with_executor(|ex| drain(&mut unspilled, ex))?;

        let mut spilled = join(jt, outer.clone(), inner.clone(), None)?;
        with_work_mem("64kB", "1.0", |ex| {
            let first = drain(&mut spilled, ex)?;
            let r1 = spilled.scan_counters().hash_table.expect("report 1");
            assert!(r1.batches > 1, "first run did not spill for {jt:?}");
            assert_eq!(r1.builds, 1);
            assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));

            spilled.rescan(ex, &[])?;
            let second = drain(&mut spilled, ex)?;
            let r2 = spilled.scan_counters().hash_table.expect("report 2");
            assert!(r2.batches > 1, "second run did not spill for {jt:?}");
            assert_eq!(r2.builds, 2, "rescan should accumulate builds for {jt:?}");
            assert_eq!(sorted_rows(first), sorted_rows(want.clone()), "first mismatch for {jt:?}");
            assert_eq!(sorted_rows(second), sorted_rows(want), "second mismatch for {jt:?}");
            assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn multi_batch_spill_with_residual_qual_and_work_mem_multiplier() -> Result<()> {
    let inner: Vec<Row> = (0..3000i32)
        .map(|i| vec![Datum::Int4(i), Datum::Bool(i % 2 == 0)])
        .collect();
    let outer: Vec<Row> = (0..3000i32)
        .map(|i| vec![Datum::Int4(i), Datum::Bool(i % 3 == 0)])
        .collect();
    // Combined row is [outer key, outer flag, inner key, inner flag]; qual = inner flag.
    let qual = Some(BoundExpr::input_ref(3, TypeId::BOOL));
    for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full, JoinType::Semi, JoinType::Anti] {
        let mut unspilled = join(jt, outer.clone(), inner.clone(), qual.clone())?;
        unspilled.hash_mem_limit = Some(64 << 20);
        let want = with_executor(|ex| drain(&mut unspilled, ex))?;

        let mut spilled = join(jt, outer.clone(), inner.clone(), qual.clone())?;
        let got = with_work_mem("64kB", "2.0", |ex| drain(&mut spilled, ex))?;
        let report = spilled.scan_counters().hash_table.expect("report");
        assert!(report.batches > 1, "expected batches > 1 with 64kB * 2.0 for {jt:?}");
        assert_eq!(sorted_rows(got), sorted_rows(want), "qual mismatch for {jt:?}");
        assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn multi_batch_spill_empty_batch_zero_and_dynamic_resplit() -> Result<()> {
    // Construct inner keys that all hash to batch != 0 when nbatch = 4, leaving batch 0 empty.
    let nbuckets = 1024usize;
    let mut inner = Vec::new();
    let mut outer = Vec::new();
    let mut k = 0i32;
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
    while inner.len() < 120 {
        let encoded = encode_key_vec(&env, &[KeyColumn::asc(TypeId::INT4)], &[Datum::Int4(k)])?;
        let h = hash_bytes_u32(&encoded);
        if batch_of(h, nbuckets, 4) != 0 {
            inner.push(vec![Datum::Int4(k), Datum::Text(format!("inner-{k}"))]);
            if inner.len() % 2 == 0 {
                outer.push(vec![Datum::Int4(k), Datum::Text(format!("outer-{k}"))]);
            }
        }
        k += 1;
    }
    // Verify batch_of doubling invariant: moving from 2->4 only keeps b or moves to b+2.
    for h in [0u32, 1, 7, 42, 0xdead_beef, u32::MAX] {
        let b2 = batch_of(h, nbuckets, 2);
        let b4 = batch_of(h, nbuckets, 4);
        assert!(b4 == b2 || b4 == b2 + 2, "hash {h}: b2={b2}, b4={b4}");
    }
    // NULL key hash (0) always lands in batch 0 regardless of nbatch.
    for nb in [1, 2, 4, 8, 16, 64] {
        assert_eq!(batch_of(0, nbuckets, nb), 0);
    }

    // Run a large Inner join that forces multiple doublings (including secondary splits during
    // advance_batch) and verify exact parity vs unspilled.
    let mut big_inner: Vec<Row> = inner;
    let mut big_outer: Vec<Row> = outer;
    for i in 10_000..14_000i32 {
        big_inner.push(vec![Datum::Int4(i), Datum::Text(format!("big-i-{i:05}-padding-text"))]);
        if i % 3 == 0 {
            big_outer.push(vec![Datum::Int4(i), Datum::Text(format!("big-o-{i:05}-padding-text"))]);
        }
    }
    let mut unspilled = join(JoinType::Inner, big_outer.clone(), big_inner.clone(), None)?;
    unspilled.hash_mem_limit = Some(64 << 20);
    let want = with_executor(|ex| drain(&mut unspilled, ex))?;

    let mut spilled = join(JoinType::Inner, big_outer, big_inner, None)?;
    let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
    let report = spilled.scan_counters().hash_table.expect("report");
    assert!(report.batches >= 4, "expected >= 4 batches, got {}", report.batches);
    assert_eq!(sorted_rows(got), sorted_rows(want));
    assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
    Ok(())
}

#[test]
fn direct_projection_matches_full_join_and_spill_semantics() -> Result<()> {
    let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(3), 12), int_row(None, 13)];
    let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(2), 22), int_row(None, 23)];

    // Project (inner.payload [slot 3], outer.payload [slot 1]).
    let proj_both = ProjSlot::compile(
        &[BoundExpr::input_ref(3, TypeId::INT4), BoundExpr::input_ref(1, TypeId::INT4)],
        2,
        2,
    )
    .expect("proj_both");
    assert_eq!(proj_both, vec![ProjSlot::FromInner(1), ProjSlot::FromOuter(1)]);
    // Out-of-range or non-InputRef falls back to None.
    assert!(ProjSlot::compile(&[BoundExpr::input_ref(4, TypeId::INT4)], 2, 2).is_none());
    assert!(ProjSlot::compile(&[BoundExpr::bool_const(true)], 2, 2).is_none());

    for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full] {
        let mut full_op = join(jt, outer.clone(), inner.clone(), None)?;
        let want: Vec<Row> = with_executor(|ex| drain(&mut full_op, ex))?
            .into_iter()
            .map(|r| vec![r[3].clone(), r[1].clone()])
            .collect();
        let mut proj_op = join(jt, outer.clone(), inner.clone(), None)?;
        proj_op.proj = Some(proj_both.clone());
        let got = with_executor(|ex| drain(&mut proj_op, ex))?;
        assert_eq!(got, want, "direct projection mismatch for {jt:?}");
    }

    // Semi and Anti project from outer slots only.
    let proj_outer = ProjSlot::compile(&[BoundExpr::input_ref(1, TypeId::INT4)], 2, 2).expect("proj_outer");
    for jt in [JoinType::Semi, JoinType::Anti] {
        let mut full_op = join(jt, outer.clone(), inner.clone(), None)?;
        let want: Vec<Row> = with_executor(|ex| drain(&mut full_op, ex))?
            .into_iter()
            .map(|r| vec![r[1].clone()])
            .collect();
        let mut proj_op = join(jt, outer.clone(), inner.clone(), None)?;
        proj_op.proj = Some(proj_outer.clone());
        let got = with_executor(|ex| drain(&mut proj_op, ex))?;
        assert_eq!(got, want, "direct projection mismatch for {jt:?}");
    }

    // Multi-batch disk spill with direct projection.
    #[cfg(not(target_arch = "wasm32"))]
    {
        let (so, si) = spill_dataset();
        let mut unproj = join(JoinType::Inner, so.clone(), si.clone(), None)?;
        unproj.hash_mem_limit = Some(64 << 20);
        let want: Vec<Row> = with_executor(|ex| drain(&mut unproj, ex))?
            .into_iter()
            .map(|r| vec![r[3].clone(), r[1].clone()])
            .collect();

        let mut spilled = join(JoinType::Inner, so, si, None)?;
        spilled.proj = Some(proj_both);
        let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
        assert!(spilled.scan_counters().hash_table.expect("report").batches > 1);
        assert_eq!(sorted_rows(got), sorted_rows(want));
        assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
    }
    Ok(())
}

fn drain_into(op: &mut HashJoinOp, ex: &mut Executor) -> Result<Vec<Row>> {
    let mut out = Vec::new();
    let mut buf = Vec::new();
    while op.next_into(ex, &mut buf)? {
        out.push(buf.clone());
    }
    Ok(out)
}

#[test]
fn next_into_matches_next_across_all_join_types_and_reuses_buffers() -> Result<()> {
    let all_types = [
        JoinType::Inner,
        JoinType::Left,
        JoinType::Right,
        JoinType::Full,
        JoinType::Semi,
        JoinType::Anti,
        JoinType::RightSemi,
        JoinType::RightAnti,
    ];
    let outer = vec![
        flag_row(Some(1), true),
        flag_row(Some(1), false),
        flag_row(Some(2), true),
        flag_row(Some(3), false),
        flag_row(None, true),
    ];
    let inner = vec![
        flag_row(Some(1), true),
        flag_row(Some(1), false),
        flag_row(Some(2), false),
        flag_row(Some(4), true),
        flag_row(None, false),
    ];
    let quals = [None, Some(BoundExpr::input_ref(3, TypeId::BOOL))];
    for jt in all_types {
        for qual in &quals {
            let mut via_next = join(jt, outer.clone(), inner.clone(), qual.clone())?;
            let want = with_executor(|ex| drain(&mut via_next, ex))?;
            let mut via_into = join(jt, outer.clone(), inner.clone(), qual.clone())?;
            with_executor(|ex| {
                let first = drain_into(&mut via_into, ex)?;
                assert_eq!(first, want, "next_into mismatch for {jt:?} qual={qual:?}");
                via_into.rescan(ex, &[])?;
                let second = drain_into(&mut via_into, ex)?;
                assert_eq!(second, want, "rescan next_into mismatch for {jt:?} qual={qual:?}");
                Ok(())
            })?;
        }
    }
    // Verify zero reallocation on the hot LocalInt Inner no-qual path after warmup row.
    let hot_outer: Vec<Row> = (0..100i32).map(|i| int_row(Some(i), i)).collect();
    let hot_inner: Vec<Row> = (0..100i32).map(|i| int_row(Some(i), i * 10)).collect();
    let mut hot = join(JoinType::Inner, hot_outer, hot_inner, None)?;
    with_executor(|ex| {
        let mut buf = Vec::with_capacity(4);
        let mut count = 0usize;
        let mut prev_ptr = std::ptr::null();
        let mut prev_probe_ptr = std::ptr::null();
        while hot.next_into(ex, &mut buf)? {
            count += 1;
            if count >= 2 {
                // Two pre-sized buffers alternate via swap with zero reallocations.
                let cur = buf.as_ptr();
                if count == 2 {
                    prev_ptr = cur;
                } else if count == 3 {
                    prev_probe_ptr = cur;
                } else {
                    assert!(cur == prev_ptr || cur == prev_probe_ptr, "unexpected realloc on row {count}");
                }
            }
        }
        assert_eq!(count, 100);
        Ok(())
    })?;
    Ok(())
}
