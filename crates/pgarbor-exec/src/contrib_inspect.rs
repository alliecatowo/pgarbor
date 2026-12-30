//! Native runtime dispatch for the PostgreSQL 18.7 inspection and surgery extensions:
//! `pg_surgery 1.0`, `pageinspect 1.12`, `pg_walinspect 1.1`, and `pg_logicalinspect 1.0`.
//!
//! All functions are synchronous, zero-dependency, `wasm32`-clean, and never panic on arbitrary
//! user input (`bytea` pages, block numbers, TID arrays, LSNs, or snapshot filenames).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use pgarbor_catalog::acl::RoleGraph;
use pgarbor_catalog::model::{Function, IndexMethod, RelKind};
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::page::{block_of, offset_of, ROWS_PER_BLOCK};
use pgarbor_common::rowver::FROZEN_XID;
use pgarbor_common::{Oid, PgError, Result, RowHeader, SqlState};
use pgarbor_types::array::Array;
use pgarbor_types::{oids, tid, Datum, TypeId};

use crate::context::ExecContext;
use crate::heap_space;
use crate::index_key::{index_prefix, rowid_of_entry_value};
use crate::index_maint;
use crate::plfunc::CallOutput;
use crate::relsize;
use crate::rowstore;
use crate::runtime::{Executor, Runtime};
use crate::stat_counts;
use crate::tabledesc;
use crate::txn::kv_scan_vec;

const PG_BLCKSZ: usize = 8192;
const PAGE_HEADER_SIZE: usize = 24;
const PG_PAGE_LAYOUT_VERSION: u16 = 4;
const PG_MAX_BLOCK_NUMBER: i64 = 0xFFFF_FFFE;
const PG_XLOG_BLCKSZ: u64 = 8192;

const LP_NORMAL: u32 = 1;

const HEAP_HASNULL: u16 = 0x0001;
const HEAP_HASOID_OLD: u16 = 0x0008;
const HEAP_XMIN_COMMITTED: u16 = 0x0100;
const HEAP_XMIN_INVALID: u16 = 0x0200;
const HEAP_XMIN_FROZEN: u16 = HEAP_XMIN_COMMITTED | HEAP_XMIN_INVALID;
const HEAP_XMAX_INVALID: u16 = 0x0800;
const MIN_HEAP_TUPLE_SIZE: usize = 23;
const SIZEOF_HEAP_TUPLE_HEADER: usize = 23;

const BTREE_MAGIC: u32 = 0x053162;
const BTREE_VERSION: u32 = 4;
const BTREE_OPAQUE_SIZE: usize = 16;
const BTP_LEAF: u16 = 1 << 0;
const BTP_ROOT: u16 = 1 << 1;
const BTP_META: u16 = 1 << 3;
const P_NONE: u32 = 0;

const BRIN_META_MAGIC: u32 = 0xA810_9CFA;
const BRIN_CURRENT_VERSION: u32 = 1;
const BRIN_DEFAULT_PAGES_PER_RANGE: u32 = 128;
const BRIN_SPECIAL_SIZE: usize = 8;
const BRIN_PAGETYPE_META: u16 = 0xF091;

const HASH_MAGIC: u32 = 0x0644_0640;
const HASH_VERSION: u32 = 4;
const HASH_DEFAULT_FFACTOR: u16 = 75;
const HASH_OPAQUE_SIZE: usize = 16;
const HASHO_PAGE_ID: u16 = 0xFF80;
const LH_OVERFLOW_PAGE: u16 = 1 << 0;
const LH_BUCKET_PAGE: u16 = 1 << 1;
const LH_BITMAP_PAGE: u16 = 1 << 2;
const LH_META_PAGE: u16 = 1 << 3;
const LH_PAGE_TYPE: u16 = LH_OVERFLOW_PAGE | LH_BUCKET_PAGE | LH_BITMAP_PAGE | LH_META_PAGE;
const HASH_MAX_SPLITPOINTS: usize = 98;
const HASH_MAX_BITMAPS: usize = 1024;
const HASH_META_OFFSET_SPARES: usize = PAGE_HEADER_SIZE + 52;
const HASH_META_OFFSET_MAPP: usize = HASH_META_OFFSET_SPARES + HASH_MAX_SPLITPOINTS * 4;

const GIST_PAGE_ID: u16 = 0xFF81;
const GIST_OPAQUE_SIZE: usize = 16;
const F_LEAF: u16 = 1 << 0;
const F_DELETED: u16 = 1 << 1;
const F_TUPLES_DELETED: u16 = 1 << 2;
const F_FOLLOW_RIGHT: u16 = 1 << 3;
const F_HAS_GARBAGE: u16 = 1 << 4;

const FSM_HEADER_SIZE: usize = PAGE_HEADER_SIZE + 4;

/// Dispatch calls for `pg_surgery`, `pageinspect`, `pg_walinspect`, and `pg_logicalinspect`.
/// Returns `Ok(None)` when `f.body` is not handled by this module.
pub(crate) fn call(cx: &mut ExecContext, f: &Function, args: &[Datum]) -> Result<Option<CallOutput>> {
    let out = match f.body.as_str() {
        // pg_surgery 1.0
        "heap_force_kill" => CallOutput::Scalar(heap_force(cx, args, SurgeryOp::Kill)?),
        "heap_force_freeze" => CallOutput::Scalar(heap_force(cx, args, SurgeryOp::Freeze)?),
        // pageinspect 1.12
        "get_raw_page_1_9" => CallOutput::Scalar(get_raw_page(cx, args, false)?),
        "get_raw_page_fork_1_9" => CallOutput::Scalar(get_raw_page(cx, args, true)?),
        "page_header" => CallOutput::Scalar(page_header(cx, args)?),
        "heap_page_items" => CallOutput::Set(heap_page_items(cx, args)?),
        "bt_metap" => CallOutput::Scalar(bt_metap(cx, args)?),
        "bt_page_stats_1_9" => CallOutput::Scalar(bt_page_stats(cx, args)?),
        "bt_page_items_1_9" => CallOutput::Set(bt_page_items(cx, args)?),
        "fsm_page_contents" => CallOutput::Scalar(fsm_page_contents(cx, args)?),
        "brin_metapage_info" => CallOutput::Scalar(brin_metapage_info(cx, args)?),
        "hash_metapage_info" => CallOutput::Scalar(hash_metapage_info(cx, args)?),
        "gist_page_opaque_info" => CallOutput::Scalar(gist_page_opaque_info(cx, args)?),
        // pg_walinspect 1.1
        "pg_get_wal_record_info" => CallOutput::Scalar(pg_get_wal_record_info(cx, args)?),
        "pg_get_wal_records_info" => CallOutput::Set(pg_get_wal_range_empty(cx, args)?),
        "pg_get_wal_records_info_till_end_of_wal" => CallOutput::Set(pg_get_wal_till_end_empty(cx, args)?),
        "pg_get_wal_stats" => CallOutput::Set(pg_get_wal_range_empty(cx, args)?),
        "pg_get_wal_stats_till_end_of_wal" => CallOutput::Set(pg_get_wal_till_end_empty(cx, args)?),
        "pg_get_wal_block_info" => CallOutput::Set(pg_get_wal_range_empty(cx, args)?),
        // pg_logicalinspect 1.0
        "pg_get_logical_snapshot_meta" | "pg_get_logical_snapshot_info" => {
            CallOutput::Scalar(pg_get_logical_snapshot(cx, args)?)
        }
        _ => return Ok(None),
    };
    Ok(Some(out))
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn void_result() -> Datum {
    Datum::Text(String::new())
}

fn is_superuser(cx: &ExecContext) -> Result<bool> {
    let env = &cx.se.env;
    let graph = RoleGraph::build(env.snapshot(), env.database())?;
    Ok(graph.is_superuser(env.current_user()))
}

fn require_superuser(cx: &ExecContext, msg: &str) -> Result<()> {
    if !is_superuser(cx)? {
        return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, msg));
    }
    Ok(())
}

fn relkind_plural(kind: RelKind) -> &'static str {
    match kind {
        RelKind::Table => "tables",
        RelKind::Index => "indexes",
        RelKind::PartitionedIndex => "partitioned indexes",
        RelKind::View => "views",
        RelKind::PartitionedTable => "partitioned tables",
        RelKind::CompositeType => "composite types",
        RelKind::ForeignTable => "foreign tables",
        RelKind::Sequence => "sequences",
        RelKind::MatView => "materialized views",
        RelKind::Toast => "TOAST tables",
    }
}

fn relkind_owner_word(kind: RelKind) -> &'static str {
    match kind {
        RelKind::View => "view",
        RelKind::MatView => "materialized view",
        RelKind::Sequence => "sequence",
        RelKind::Index | RelKind::PartitionedIndex => "index",
        RelKind::ForeignTable => "foreign table",
        _ => "table",
    }
}

fn resolve_regclass_text(cx: &ExecContext, name: &str) -> Result<Oid> {
    let datum = pgarbor_types::io::input(&cx.se.io_ctx(), TypeId::REGCLASS, name)?;
    datum.as_oid().ok_or_else(|| PgError::internal("regclass input did not produce an oid"))
}

fn arg_text<'a>(args: &'a [Datum], idx: usize, what: &str) -> Result<&'a str> {
    args.get(idx).and_then(Datum::as_str).ok_or_else(|| PgError::internal(format!("{what} argument is not text")))
}

fn arg_i64(args: &[Datum], idx: usize, what: &str) -> Result<i64> {
    match args.get(idx) {
        Some(Datum::Int8(n)) => Ok(*n),
        _ => Err(PgError::internal(format!("{what} argument is not bigint"))),
    }
}

fn arg_bytea<'a>(args: &'a [Datum], idx: usize, what: &str) -> Result<&'a [u8]> {
    match args.get(idx) {
        Some(Datum::Bytea(bytes)) => Ok(bytes.as_slice()),
        _ => Err(PgError::internal(format!("{what} argument is not bytea"))),
    }
}

fn arg_oid(args: &[Datum], idx: usize, what: &str) -> Result<Oid> {
    args.get(idx).and_then(Datum::as_oid).ok_or_else(|| PgError::internal(format!("{what} argument is not oid")))
}

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_i32_le(bytes: &[u8], off: usize) -> Option<i32> {
    read_u32_le(bytes, off).map(|v| v as i32)
}

fn read_f64_le(bytes: &[u8], off: usize) -> Option<f64> {
    let slice = bytes.get(off..off.checked_add(8)?)?;
    let mut arr = [0u8; 8];
    arr.copy_from_slice(slice);
    Some(f64::from_le_bytes(arr))
}

fn read_lsn_le(bytes: &[u8], off: usize) -> Option<u64> {
    let hi = read_u32_le(bytes, off)?;
    let lo = read_u32_le(bytes, off.checked_add(4)?)?;
    Some((u64::from(hi) << 32) | u64::from(lo))
}

fn write_u16_le(buf: &mut [u8], off: usize, val: u16) {
    if let Some(dst) = buf.get_mut(off..off + 2) {
        dst.copy_from_slice(&val.to_le_bytes());
    }
}

fn write_u32_le(buf: &mut [u8], off: usize, val: u32) {
    if let Some(dst) = buf.get_mut(off..off + 4) {
        dst.copy_from_slice(&val.to_le_bytes());
    }
}

fn write_f64_le(buf: &mut [u8], off: usize, val: f64) {
    if let Some(dst) = buf.get_mut(off..off + 8) {
        dst.copy_from_slice(&val.to_le_bytes());
    }
}

fn write_page_header(buf: &mut [u8], lsn: u64, flags: u16, lower: u16, upper: u16, special: u16) {
    write_u32_le(buf, 0, (lsn >> 32) as u32);
    write_u32_le(buf, 4, lsn as u32);
    write_u16_le(buf, 8, 0); // checksum
    write_u16_le(buf, 10, flags);
    write_u16_le(buf, 12, lower);
    write_u16_le(buf, 14, upper);
    write_u16_le(buf, 16, special);
    write_u16_le(buf, 18, (PG_BLCKSZ as u16) | PG_PAGE_LAYOUT_VERSION);
    write_u32_le(buf, 20, 0); // pd_prune_xid
}

fn is_new_page(page: &[u8]) -> bool {
    // PG PageIsNew: pd_upper == 0 (offset 14..16).
    read_u16_le(page, 14) == Some(0)
}

fn require_exact_page_size(page: &[u8]) -> Result<()> {
    if page.len() != PG_BLCKSZ {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid page size")
            .with_detail(format!("Expected {PG_BLCKSZ} bytes, got {}.", page.len())));
    }
    Ok(())
}

fn format_lsn(lsn: u64) -> String {
    format!("{:X}/{:X}", lsn >> 32, lsn as u32)
}

fn relation_size_blocks(ex: &mut Executor, relid: Oid, fork: &str) -> Result<u64> {
    let datum = relsize::call(ex, "pg_relation_size", &[Datum::Oid(relid), Datum::text(fork)])?;
    let bytes = datum.as_i64().unwrap_or(0).max(0) as u64;
    Ok(bytes / (PG_BLCKSZ as u64))
}

fn pack_tid(block: u32, offset: u16) -> Datum {
    Datum::Int8((i64::from(block) << 16) | i64::from(offset))
}

// ---------------------------------------------------------------------------
// pg_surgery 1.0
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum SurgeryOp {
    Kill,
    Freeze,
}

fn check_tid_array(arr: &Array) -> Result<()> {
    if arr.has_nulls() {
        return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "array must not contain nulls"));
    }
    if arr.ndims() > 1 {
        return Err(PgError::new(
            SqlState::DATA_EXCEPTION,
            "argument must be empty or one-dimensional array",
        ));
    }
    Ok(())
}

type BlockRows = BTreeMap<u16, (u64, RowHeader, Vec<u8>)>;
type HeapBlocksMap = BTreeMap<u32, BlockRows>;

/// Map live slots in a table to their `(rowid, header, raw_bytes)` for blocks that are referenced.
fn live_rows_in_blocks(
    ex: &Executor,
    relid: Oid,
    wanted_blocks: &BTreeSet<u32>,
) -> Result<(u64, HeapBlocksMap)> {
    let prefix = relid.to_be_bytes();
    let end = prefix_upper_bound(&prefix);
    let upper = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    let mut max_slot: u64 = 0;
    let mut by_block: HeapBlocksMap = BTreeMap::new();
    let mut lower = Bound::Included(prefix.as_slice());
    let mut last_key: Vec<u8>;
    loop {
        let batch = kv_scan_vec(&*ex.cx.txn, lower, upper, rowstore::SCAN_BATCH)?;
        if batch.is_empty() {
            break;
        }
        let full = batch.len() == rowstore::SCAN_BATCH;
        last_key = batch[batch.len() - 1].0.clone();
        for (key, value) in batch {
            let rowid = rowstore::rowid_of_key(&key)?;
            let (header, _) = RowHeader::split(rowid, &value)?;
            if header.slot > max_slot {
                max_slot = header.slot;
            }
            if let Ok(blk) = u32::try_from(block_of(header.slot))
                && wanted_blocks.contains(&blk) {
                    let off = offset_of(header.slot);
                    by_block.entry(blk).or_default().insert(off, (rowid, header, value));
                }
        }
        if !full {
            break;
        }
        lower = Bound::Excluded(last_key.as_slice());
    }
    let min_blocks = if max_slot == 0 { 0 } else { block_of(max_slot) + 1 };
    Ok((min_blocks, by_block))
}

fn heap_force(cx: &mut ExecContext, args: &[Datum], op: SurgeryOp) -> Result<Datum> {
    let relid = arg_oid(args, 0, "pg_surgery relation")?;
    let tids_arr = match args.get(1) {
        Some(Datum::Array(arr)) => arr.as_ref(),
        _ => return Err(PgError::internal("pg_surgery tids argument is not tid[]")),
    };
    check_tid_array(tids_arr)?;

    let (relname, relkind, owner, access_method) = {
        let env = &cx.se.env;
        let snap = env.snapshot();
        let Some((_, name, kind)) = snap.class_identity(relid) else {
            return Err(PgError::new(
                SqlState::INTERNAL_ERROR,
                format!("could not open relation with OID {relid}"),
            ));
        };
        let (owner, am) = snap
            .relation(relid)
            .map(|r| (r.owner, r.access_method))
            .unwrap_or((pgarbor_catalog::builtin::BOOTSTRAP_SUPERUSER, 0));
        (name.to_string(), kind, owner, am)
    };

    if !matches!(relkind, RelKind::Table | RelKind::MatView | RelKind::Toast) {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("cannot operate on relation \"{relname}\""),
        )
        .with_detail(format!("This operation is not supported for {}.", relkind_plural(relkind))));
    }
    if access_method != 0 {
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "only heap AM is supported"));
    }

    {
        let env = &cx.se.env;
        let graph = RoleGraph::build(env.snapshot(), env.database())?;
        let me = env.current_user();
        if !graph.is_superuser(me) && !graph.has_privs_of_role(me, owner)? {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("must be owner of {} {}", relkind_owner_word(relkind), relname),
            ));
        }
    }

    if tids_arr.is_empty() {
        return Ok(void_result());
    }

    let mut tids: Vec<(u32, u16)> = Vec::with_capacity(tids_arr.items.len());
    for item in &tids_arr.items {
        tids.push(tid::block_and_offset(item)?);
    }
    tids.sort_unstable();

    let wanted_blocks: BTreeSet<u32> = tids.iter().map(|(b, _)| *b).collect();
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let (live_blocks, by_block) = live_rows_in_blocks(&ex, relid, &wanted_blocks)?;
    let size_blocks = relation_size_blocks(&mut ex, relid, "main")?;
    let nblocks = size_blocks.max(live_blocks);

    let td = if matches!(op, SurgeryOp::Kill) {
        Some(tabledesc::build_table_desc(ex.se(), relid)?)
    } else {
        None
    };

    let mut i = 0;
    while i < tids.len() {
        let blkno = tids[i].0;
        let mut j = i;
        while j < tids.len() && tids[j].0 == blkno {
            j += 1;
        }
        if u64::from(blkno) >= nblocks {
            ex.cx.se.notices.borrow_mut().push(PgError::notice(format!(
                "skipping block {blkno} for relation \"{relname}\" because the block number is out of range"
            )));
            i = j;
            continue;
        }

        let block_rows = by_block.get(&blkno);
        let maxoffset = block_rows
            .and_then(|m| m.keys().next_back().copied())
            .unwrap_or(0);
        let mut include = [false; ROWS_PER_BLOCK as usize];
        for &(_, offno) in &tids[i..j] {
            if offno == 0 || offno > maxoffset {
                ex.cx.se.notices.borrow_mut().push(PgError::notice(format!(
                    "skipping tid ({blkno}, {offno}) for relation \"{relname}\" because the item number is out of range"
                )));
                continue;
            }
            let Some(rows_map) = block_rows else {
                ex.cx.se.notices.borrow_mut().push(PgError::notice(format!(
                    "skipping tid ({blkno}, {offno}) for relation \"{relname}\" because it is marked unused"
                )));
                continue;
            };
            if !rows_map.contains_key(&offno) {
                ex.cx.se.notices.borrow_mut().push(PgError::notice(format!(
                    "skipping tid ({blkno}, {offno}) for relation \"{relname}\" because it is marked unused"
                )));
                continue;
            }
            if let Some(slot_flag) = include.get_mut(usize::from(offno - 1)) {
                *slot_flag = true;
            }
        }

        if let Some(rows_map) = block_rows {
            for offno in 1..=maxoffset {
                if !include.get(usize::from(offno - 1)).copied().unwrap_or(false) {
                    continue;
                }
                let Some((rowid, header, raw)) = rows_map.get(&offno) else {
                    continue;
                };
                match op {
                    SurgeryOp::Kill => {
                        let Some(td_ref) = td.as_ref() else {
                            return Err(PgError::internal("missing table descriptor for heap_force_kill"));
                        };
                        let old_row = rowstore::get_row(&mut ex, td_ref, *rowid)?;
                        if rowstore::delete_heap(&mut ex, relid, *rowid)?
                            && let Some(old_vals) = old_row {
                                index_maint::delete_entries(&mut ex, td_ref, *rowid, &old_vals)?;
                                heap_space::deleted(&mut ex, td_ref, *rowid, &old_vals)?;
                                stat_counts::changed(&mut ex, td_ref, [0, 0, 1]);
                            }
                    }
                    SurgeryOp::Freeze => {
                        let (mut frozen, tuple) = RowHeader::split(*rowid, raw)?;
                        let long_values = RowHeader::long_values(raw)?;
                        frozen.xmin = FROZEN_XID;
                        frozen.xmax = 0;
                        frozen.cid = 0;
                        // Keep slot, root, and moved flags intact so ctid does not shift.
                        frozen.slot = header.slot;
                        let mut encoded = Vec::with_capacity(raw.len());
                        frozen.encode_with(*rowid, &long_values, &mut encoded);
                        encoded.extend_from_slice(tuple);
                        let key = rowstore::row_key(relid, *rowid);
                        ex.txn().put(&key, &encoded)?;
                    }
                }
            }
        }
        i = j;
    }

    Ok(void_result())
}

#[path = "contrib_inspect_heap.rs"]
mod contrib_inspect_heap;
use contrib_inspect_heap::{btree_shape, get_raw_page, heap_page_items, page_header};

#[path = "contrib_inspect_idx.rs"]
mod contrib_inspect_idx;
use contrib_inspect_idx::{
    brin_metapage_info, bt_metap, bt_page_items, bt_page_stats, fsm_page_contents,
    gist_page_opaque_info, hash_metapage_info, pg_get_logical_snapshot,
    pg_get_wal_range_empty, pg_get_wal_record_info, pg_get_wal_till_end_empty,
};
