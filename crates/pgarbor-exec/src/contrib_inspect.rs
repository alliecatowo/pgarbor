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

/// Map live slots in a table to their `(rowid, header, raw_bytes)` for blocks that are referenced.
fn live_rows_in_blocks(
    ex: &Executor,
    relid: Oid,
    wanted_blocks: &BTreeSet<u32>,
) -> Result<(u64, BTreeMap<u32, BTreeMap<u16, (u64, RowHeader, Vec<u8>)>>)> {
    let prefix = relid.to_be_bytes();
    let end = prefix_upper_bound(&prefix);
    let upper = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    let mut max_slot: u64 = 0;
    let mut by_block: BTreeMap<u32, BTreeMap<u16, (u64, RowHeader, Vec<u8>)>> = BTreeMap::new();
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
            if let Ok(blk) = u32::try_from(block_of(header.slot)) {
                if wanted_blocks.contains(&blk) {
                    let off = offset_of(header.slot);
                    by_block.entry(blk).or_default().insert(off, (rowid, header, value));
                }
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
                        if rowstore::delete_heap(&mut ex, relid, *rowid)? {
                            if let Some(old_vals) = old_row {
                                index_maint::delete_entries(&mut ex, td_ref, *rowid, &old_vals)?;
                                heap_space::deleted(&mut ex, td_ref, *rowid, &old_vals)?;
                                stat_counts::changed(&mut ex, td_ref, [0, 0, 1]);
                            }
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

// ---------------------------------------------------------------------------
// pageinspect 1.12
// ---------------------------------------------------------------------------

fn validate_fork(fork: &str) -> Result<()> {
    match fork {
        "main" | "fsm" | "vm" | "init" => Ok(()),
        _ => Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid fork name")
            .with_hint("Valid fork names are \"main\", \"fsm\", \"vm\", and \"init\".")),
    }
}

fn get_raw_page(cx: &mut ExecContext, args: &[Datum], with_fork: bool) -> Result<Datum> {
    require_superuser(cx, "must be superuser to use raw page functions")?;
    let relname_arg = arg_text(args, 0, "get_raw_page relation")?;
    let (fork, blkno) = if with_fork {
        let fork_arg = arg_text(args, 1, "get_raw_page fork")?;
        validate_fork(fork_arg)?;
        (fork_arg, arg_i64(args, 2, "get_raw_page block")?)
    } else {
        ("main", arg_i64(args, 1, "get_raw_page block")?)
    };
    if !(0..=PG_MAX_BLOCK_NUMBER).contains(&blkno) {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid block number"));
    }

    let relid = resolve_regclass_text(cx, relname_arg)?;
    let (relname, relkind) = {
        let snap = cx.se.env.snapshot();
        let Some((_, name, kind)) = snap.class_identity(relid) else {
            return Err(PgError::new(
                SqlState::INTERNAL_ERROR,
                format!("could not open relation with OID {relid}"),
            ));
        };
        (name.to_string(), kind)
    };
    if !matches!(
        relkind,
        RelKind::Table | RelKind::Index | RelKind::Sequence | RelKind::Toast | RelKind::MatView
    ) {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("cannot get raw page from relation \"{relname}\""),
        )
        .with_detail(format!("This operation is not supported for {}.", relkind_plural(relkind))));
    }

    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let blk_u32 = blkno as u32;
    let mut nblocks = relation_size_blocks(&mut ex, relid, fork)?;
    let heap_rows = if fork == "main" && matches!(relkind, RelKind::Table | RelKind::MatView | RelKind::Toast) {
        let wanted: BTreeSet<u32> = std::iter::once(blk_u32).collect();
        let (live_blocks, by_block) = live_rows_in_blocks(&ex, relid, &wanted)?;
        if live_blocks > nblocks {
            nblocks = live_blocks;
        }
        Some(by_block)
    } else {
        None
    };

    if u64::from(blk_u32) >= nblocks {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("block number {blk_u32} is out of range for relation \"{relname}\""),
        ));
    }

    let lsn = ex.txn().commit_position().unwrap_or(0);
    let mut page = vec![0u8; PG_BLCKSZ];
    match (fork, relkind) {
        ("main", RelKind::Table | RelKind::MatView | RelKind::Toast) => {
            synthesize_heap_page(&mut page, lsn, blk_u32, heap_rows.as_ref().and_then(|m| m.get(&blk_u32)));
        }
        ("main", RelKind::Index) => {
            synthesize_index_page(&mut ex, &mut page, relid, lsn, blk_u32, nblocks)?;
        }
        _ => {
            write_page_header(&mut page, lsn, 0, PAGE_HEADER_SIZE as u16, PG_BLCKSZ as u16, PG_BLCKSZ as u16);
        }
    }
    Ok(Datum::Bytea(page))
}

fn synthesize_heap_page(
    page: &mut [u8],
    lsn: u64,
    blkno: u32,
    rows: Option<&BTreeMap<u16, (u64, RowHeader, Vec<u8>)>>,
) {
    let Some(rows_map) = rows else {
        write_page_header(page, lsn, 0, PAGE_HEADER_SIZE as u16, PG_BLCKSZ as u16, PG_BLCKSZ as u16);
        return;
    };
    let maxoff = rows_map.keys().next_back().copied().unwrap_or(0);
    let lower = PAGE_HEADER_SIZE + usize::from(maxoff) * 4;
    let mut upper = PG_BLCKSZ;

    for off in 1..=maxoff {
        let Some((_, header, raw)) = rows_map.get(&off) else {
            // Leave LP_UNUSED (0) line pointer.
            continue;
        };
        let payload = RowHeader::split(0, raw).map(|(_, t)| t).unwrap_or(&[]);
        // Ensure every tuple fits cleanly with 8-byte alignment inside the synthesized 8 kB page.
        let t_hoff: usize = 24;
        let max_avail = upper.saturating_sub(lower.saturating_add(t_hoff));
        if max_avail == 0 {
            continue;
        }
        let copy_len = payload.len().min(max_avail);
        let raw_len = t_hoff + copy_len;
        let aligned_start = upper.saturating_sub(raw_len) & !7usize;
        if aligned_start < lower {
            continue;
        }
        upper = aligned_start;

        let lp_off = aligned_start as u32;
        let lp_len = raw_len as u32;
        let lp_word = (lp_off & 0x7FFF) | ((LP_NORMAL & 0x03) << 15) | ((lp_len & 0x7FFF) << 17);
        write_u32_le(page, PAGE_HEADER_SIZE + usize::from(off - 1) * 4, lp_word);

        let xmin = header.xmin.min(u64::from(u32::MAX)) as u32;
        let xmax = header.xmax.min(u64::from(u32::MAX)) as u32;
        let cid = header.cid;
        let infomask = if header.xmin == FROZEN_XID { HEAP_XMIN_FROZEN } else { HEAP_XMIN_COMMITTED }
            | if header.xmax == 0 { HEAP_XMAX_INVALID } else { 0 };
        write_u32_le(page, aligned_start, xmin);
        write_u32_le(page, aligned_start + 4, xmax);
        write_u32_le(page, aligned_start + 8, cid);
        write_u16_le(page, aligned_start + 12, (blkno >> 16) as u16);
        write_u16_le(page, aligned_start + 14, blkno as u16);
        write_u16_le(page, aligned_start + 16, off);
        write_u16_le(page, aligned_start + 18, 0); // t_infomask2
        write_u16_le(page, aligned_start + 20, infomask);
        if let Some(b) = page.get_mut(aligned_start + 22) {
            *b = t_hoff as u8;
        }
        if let Some(dst) = page.get_mut(aligned_start + t_hoff..aligned_start + t_hoff + copy_len) {
            dst.copy_from_slice(&payload[..copy_len]);
        }
    }

    write_page_header(page, lsn, 0, lower as u16, upper as u16, PG_BLCKSZ as u16);
}

fn synthesize_index_page(
    ex: &mut Executor,
    page: &mut [u8],
    relid: Oid,
    lsn: u64,
    blkno: u32,
    nblocks: u64,
) -> Result<()> {
    let (method, options, table_oid) = {
        let snap = ex.cx.se.env.snapshot();
        match snap.index(relid) {
            Some(idx) => (idx.method, idx.options.clone(), idx.table),
            None => (IndexMethod::Btree, Vec::new(), 0),
        }
    };
    match method {
        IndexMethod::Btree => {
            let special = (PG_BLCKSZ - BTREE_OPAQUE_SIZE) as u16;
            if blkno == 0 {
                let (root, level) = btree_shape(nblocks);
                write_page_header(page, lsn, 0, (PAGE_HEADER_SIZE + 48) as u16, special, special);
                write_u32_le(page, PAGE_HEADER_SIZE, BTREE_MAGIC);
                write_u32_le(page, PAGE_HEADER_SIZE + 4, BTREE_VERSION);
                write_u32_le(page, PAGE_HEADER_SIZE + 8, root);
                write_u32_le(page, PAGE_HEADER_SIZE + 12, level);
                write_u32_le(page, PAGE_HEADER_SIZE + 16, root);
                write_u32_le(page, PAGE_HEADER_SIZE + 20, level);
                write_u32_le(page, PAGE_HEADER_SIZE + 24, 0); // last_cleanup_num_delpages
                write_f64_le(page, PAGE_HEADER_SIZE + 32, -1.0); // last_cleanup_num_heap_tuples
                if let Some(b) = page.get_mut(PAGE_HEADER_SIZE + 40) {
                    *b = 1; // btm_allequalimage
                }
                let opaque = PG_BLCKSZ - BTREE_OPAQUE_SIZE;
                write_u32_le(page, opaque, P_NONE);
                write_u32_le(page, opaque + 4, P_NONE);
                write_u32_le(page, opaque + 8, 0);
                write_u16_le(page, opaque + 12, BTP_META);
                write_u16_le(page, opaque + 14, 0);
            } else {
                let (root, level) = btree_shape(nblocks);
                let is_root = blkno == root;
                let btpo_level = if is_root { level } else { 0 };
                let flags = (if btpo_level == 0 { BTP_LEAF } else { 0 }) | (if is_root { BTP_ROOT } else { 0 });
                let prev = if blkno > 1 && btpo_level == 0 { blkno - 1 } else { P_NONE };
                let next = if u64::from(blkno) + 1 < nblocks && btpo_level == 0 { blkno + 1 } else { P_NONE };
                write_page_header(page, lsn, 0, PAGE_HEADER_SIZE as u16, special, special);
                let opaque = PG_BLCKSZ - BTREE_OPAQUE_SIZE;
                write_u32_le(page, opaque, prev);
                write_u32_le(page, opaque + 4, next);
                write_u32_le(page, opaque + 8, btpo_level);
                write_u16_le(page, opaque + 12, flags);
                write_u16_le(page, opaque + 14, 0);
            }
        }
        IndexMethod::Brin => {
            let special = (PG_BLCKSZ - BRIN_SPECIAL_SIZE) as u16;
            if blkno == 0 {
                let pages_per_range = pgarbor_catalog::index_am::int_option(
                    &options,
                    "pages_per_range",
                    BRIN_DEFAULT_PAGES_PER_RANGE as i64,
                )
                .clamp(1, i64::from(u32::MAX)) as u32;
                let last_revmap = if nblocks > 1 { 1 } else { 0 };
                write_page_header(page, lsn, 0, (PAGE_HEADER_SIZE + 16) as u16, special, special);
                write_u32_le(page, PAGE_HEADER_SIZE, BRIN_META_MAGIC);
                write_u32_le(page, PAGE_HEADER_SIZE + 4, BRIN_CURRENT_VERSION);
                write_u32_le(page, PAGE_HEADER_SIZE + 8, pages_per_range);
                write_u32_le(page, PAGE_HEADER_SIZE + 12, last_revmap);
                write_u16_le(page, PG_BLCKSZ - 2, BRIN_PAGETYPE_META);
            } else {
                write_page_header(page, lsn, 0, PAGE_HEADER_SIZE as u16, special, special);
                write_u16_le(page, PG_BLCKSZ - 2, 0xF093);
            }
        }
        IndexMethod::Hash => {
            let special = (PG_BLCKSZ - HASH_OPAQUE_SIZE) as u16;
            if blkno == 0 {
                let ntuples = ex
                    .cx
                    .se
                    .env
                    .snapshot()
                    .relation_stats(table_oid)
                    .map_or(0.0, |s| s.tuples as f64);
                let maxbucket = nblocks.saturating_sub(2).min(u64::from(u32::MAX)) as u32;
                let (highmask, lowmask) = hash_masks(maxbucket);
                let bsize = (PG_BLCKSZ - PAGE_HEADER_SIZE - HASH_OPAQUE_SIZE) as u16;
                let bmsize: u16 = 4096;
                let bmshift: u16 = 15; // log2(4096 * 8)
                let nmaps = u32::from(nblocks >= 3);
                write_page_header(page, lsn, 0, HASH_META_OFFSET_MAPP as u16, special, special);
                write_u32_le(page, PAGE_HEADER_SIZE, HASH_MAGIC);
                write_u32_le(page, PAGE_HEADER_SIZE + 4, HASH_VERSION);
                write_f64_le(page, PAGE_HEADER_SIZE + 8, ntuples);
                write_u16_le(page, PAGE_HEADER_SIZE + 16, HASH_DEFAULT_FFACTOR);
                write_u16_le(page, PAGE_HEADER_SIZE + 18, bsize);
                write_u16_le(page, PAGE_HEADER_SIZE + 20, bmsize);
                write_u16_le(page, PAGE_HEADER_SIZE + 22, bmshift);
                write_u32_le(page, PAGE_HEADER_SIZE + 24, maxbucket);
                write_u32_le(page, PAGE_HEADER_SIZE + 28, highmask);
                write_u32_le(page, PAGE_HEADER_SIZE + 32, lowmask);
                write_u32_le(page, PAGE_HEADER_SIZE + 36, 0); // ovflpoint
                write_u32_le(page, PAGE_HEADER_SIZE + 40, 0); // firstfree
                write_u32_le(page, PAGE_HEADER_SIZE + 44, nmaps);
                write_u32_le(page, PAGE_HEADER_SIZE + 48, 0); // procid
                if nmaps > 0 {
                    write_u32_le(page, HASH_META_OFFSET_MAPP, 1);
                }
                let opaque = PG_BLCKSZ - HASH_OPAQUE_SIZE;
                write_u32_le(page, opaque, 0);
                write_u32_le(page, opaque + 4, 0);
                write_u32_le(page, opaque + 8, 0);
                write_u16_le(page, opaque + 12, LH_META_PAGE);
                write_u16_le(page, opaque + 14, HASHO_PAGE_ID);
            } else {
                write_page_header(page, lsn, 0, PAGE_HEADER_SIZE as u16, special, special);
                let opaque = PG_BLCKSZ - HASH_OPAQUE_SIZE;
                write_u16_le(page, opaque + 12, LH_BUCKET_PAGE);
                write_u16_le(page, opaque + 14, HASHO_PAGE_ID);
            }
        }
        IndexMethod::Gist => {
            let special = (PG_BLCKSZ - GIST_OPAQUE_SIZE) as u16;
            write_page_header(page, lsn, 0, PAGE_HEADER_SIZE as u16, special, special);
            let opaque = PG_BLCKSZ - GIST_OPAQUE_SIZE;
            write_u32_le(page, opaque, (lsn >> 32) as u32);
            write_u32_le(page, opaque + 4, lsn as u32);
            write_u32_le(page, opaque + 8, 0xFFFF_FFFF); // InvalidBlockNumber
            write_u16_le(page, opaque + 12, F_LEAF);
            write_u16_le(page, opaque + 14, GIST_PAGE_ID);
        }
        _ => {
            write_page_header(page, lsn, 0, PAGE_HEADER_SIZE as u16, PG_BLCKSZ as u16, PG_BLCKSZ as u16);
        }
    }
    Ok(())
}

fn btree_shape(nblocks: u64) -> (u32, u32) {
    if nblocks <= 1 {
        (0, 0)
    } else if nblocks == 2 {
        (1, 0)
    } else if nblocks <= 129 {
        (2, 1)
    } else {
        (2, 2)
    }
}

fn hash_masks(maxbucket: u32) -> (u32, u32) {
    if maxbucket == 0 {
        return (0, 0);
    }
    let next_pow2 = maxbucket.checked_add(1).and_then(|v| v.checked_next_power_of_two()).unwrap_or(1 << 31);
    let highmask = next_pow2.saturating_sub(1);
    let lowmask = highmask >> 1;
    (highmask, lowmask)
}

fn page_header(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
    require_superuser(cx, "must be superuser to use raw page functions")?;
    let page = arg_bytea(args, 0, "page_header")?;
    require_exact_page_size(page)?;

    let lsn = read_lsn_le(page, 0).unwrap_or(0);
    let checksum = read_u16_le(page, 8).unwrap_or(0) as i16;
    let flags = read_u16_le(page, 10).unwrap_or(0) as i16;
    let lower = i32::from(read_u16_le(page, 12).unwrap_or(0));
    let upper = i32::from(read_u16_le(page, 14).unwrap_or(0));
    let special = i32::from(read_u16_le(page, 16).unwrap_or(0));
    let pagesize_version = read_u16_le(page, 18).unwrap_or(0);
    let pagesize = i32::from(pagesize_version & 0xFF00);
    let version = (pagesize_version & 0x00FF) as i16;
    let prune_xid = read_u32_le(page, 20).unwrap_or(0);

    Ok(Datum::record(vec![
        Datum::Int8(lsn as i64),
        Datum::Int2(checksum),
        Datum::Int2(flags),
        Datum::Int4(lower),
        Datum::Int4(upper),
        Datum::Int4(special),
        Datum::Int4(pagesize),
        Datum::Int2(version),
        Datum::Oid(prune_xid),
    ]))
}

fn heap_page_items(cx: &mut ExecContext, args: &[Datum]) -> Result<Vec<Datum>> {
    require_superuser(cx, "must be superuser to use raw page functions")?;
    let page = arg_bytea(args, 0, "heap_page_items")?;
    if page.len() < PAGE_HEADER_SIZE {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("input page too small ({} bytes)", page.len()),
        ));
    }

    let pd_lower = read_u16_le(page, 12).unwrap_or(0) as usize;
    if pd_lower <= PAGE_HEADER_SIZE {
        return Ok(Vec::new());
    }
    let max_in_buf = (page.len() - PAGE_HEADER_SIZE) / 4;
    let maxoff = ((pd_lower - PAGE_HEADER_SIZE) / 4).min(max_in_buf);

    let mut rows = Vec::with_capacity(maxoff);
    for idx in 0..maxoff {
        let lp = (idx + 1) as i16;
        let word = read_u32_le(page, PAGE_HEADER_SIZE + idx * 4).unwrap_or(0);
        let lp_off = (word & 0x7FFF) as u16;
        let lp_flags = ((word >> 15) & 0x03) as u16;
        let lp_len = ((word >> 17) & 0x7FFF) as u16;

        let off_usize = usize::from(lp_off);
        let len_usize = usize::from(lp_len);
        let has_valid_storage = lp_flags == LP_NORMAL as u16
            && len_usize >= MIN_HEAP_TUPLE_SIZE
            && off_usize % 8 == 0
            && off_usize.checked_add(len_usize).is_some_and(|end| end <= page.len());

        if !has_valid_storage {
            rows.push(Datum::record(vec![
                Datum::Int2(lp),
                Datum::Int2(lp_off as i16),
                Datum::Int2(lp_flags as i16),
                Datum::Int2(lp_len as i16),
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
                Datum::Null,
            ]));
            continue;
        }

        let xmin = read_u32_le(page, off_usize).unwrap_or(0);
        let xmax = read_u32_le(page, off_usize + 4).unwrap_or(0);
        let field3 = read_i32_le(page, off_usize + 8).unwrap_or(0);
        let bi_hi = read_u16_le(page, off_usize + 12).unwrap_or(0);
        let bi_lo = read_u16_le(page, off_usize + 14).unwrap_or(0);
        let ip_posid = read_u16_le(page, off_usize + 16).unwrap_or(0);
        let blk = (u32::from(bi_hi) << 16) | u32::from(bi_lo);
        let infomask2 = read_u16_le(page, off_usize + 18).unwrap_or(0);
        let infomask = read_u16_le(page, off_usize + 20).unwrap_or(0);
        let t_hoff = page.get(off_usize + 22).copied().unwrap_or(0);
        let hoff_usize = usize::from(t_hoff);

        let (t_bits, t_oid, t_data) = if hoff_usize >= SIZEOF_HEAP_TUPLE_HEADER
            && hoff_usize <= len_usize
            && hoff_usize % 8 == 0
        {
            let bits = if infomask & HEAP_HASNULL != 0 {
                let natts = usize::from(infomask2 & 0x07FF);
                let bitmap_bytes = (natts + 7) / 8;
                if bitmap_bytes <= hoff_usize - SIZEOF_HEAP_TUPLE_HEADER {
                    if let Some(raw_bits) = page.get(off_usize + SIZEOF_HEAP_TUPLE_HEADER..off_usize + SIZEOF_HEAP_TUPLE_HEADER + bitmap_bytes) {
                        let mut s = String::with_capacity(natts);
                        for bit in 0..natts {
                            let set = (raw_bits[bit / 8] & (1 << (bit % 8))) != 0;
                            s.push(if set { '1' } else { '0' });
                        }
                        Datum::Text(s)
                    } else {
                        Datum::Null
                    }
                } else {
                    Datum::Null
                }
            } else {
                Datum::Null
            };

            let oid = if infomask & HEAP_HASOID_OLD != 0 && hoff_usize >= 4 {
                read_u32_le(page, off_usize + hoff_usize - 4).map_or(Datum::Null, Datum::Oid)
            } else {
                Datum::Null
            };

            let data = page
                .get(off_usize + hoff_usize..off_usize + len_usize)
                .map_or(Datum::Null, |slice| Datum::Bytea(slice.to_vec()));
            (bits, oid, data)
        } else {
            (Datum::Null, Datum::Null, Datum::Null)
        };

        rows.push(Datum::record(vec![
            Datum::Int2(lp),
            Datum::Int2(lp_off as i16),
            Datum::Int2(lp_flags as i16),
            Datum::Int2(lp_len as i16),
            Datum::Oid(xmin),
            Datum::Oid(xmax),
            Datum::Int4(field3),
            pack_tid(blk, ip_posid),
            Datum::Int4(i32::from(infomask2)),
            Datum::Int4(i32::from(infomask)),
            Datum::Int2(i16::from(t_hoff)),
            t_bits,
            t_oid,
            t_data,
        ]));
    }
    Ok(rows)
}

fn open_btree_index(cx: &ExecContext, relname_arg: &str) -> Result<(Oid, String)> {
    let relid = resolve_regclass_text(cx, relname_arg)?;
    let snap = cx.se.env.snapshot();
    let Some((_, name, kind)) = snap.class_identity(relid) else {
        return Err(PgError::new(
            SqlState::INTERNAL_ERROR,
            format!("could not open relation with OID {relid}"),
        ));
    };
    let is_btree = kind == RelKind::Index
        && snap.index(relid).is_some_and(|i| i.method == IndexMethod::Btree);
    if !is_btree {
        return Err(PgError::new(
            SqlState::WRONG_OBJECT_TYPE,
            format!("\"{name}\" is not a btree index"),
        ));
    }
    Ok((relid, name.to_string()))
}

fn validate_btree_block(nblocks: u64, blkno: i64) -> Result<u32> {
    if blkno == 0 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "block 0 is a meta page"));
    }
    if !(0..=PG_MAX_BLOCK_NUMBER).contains(&blkno) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid block number {blkno}"),
        ));
    }
    if (blkno as u64) >= nblocks {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("block number {blkno} is out of range"),
        ));
    }
    Ok(blkno as u32)
}

fn bt_metap(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
    require_superuser(cx, "must be superuser to use pageinspect functions")?;
    let relname_arg = arg_text(args, 0, "bt_metap")?;
    let (relid, _) = open_btree_index(cx, relname_arg)?;

    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let nblocks = relation_size_blocks(&mut ex, relid, "main")?.max(1);
    let (root, level) = btree_shape(nblocks);

    Ok(Datum::record(vec![
        Datum::Int4(BTREE_MAGIC as i32),
        Datum::Int4(BTREE_VERSION as i32),
        Datum::Int8(i64::from(root)),
        Datum::Int8(i64::from(level)),
        Datum::Int8(i64::from(root)),
        Datum::Int8(i64::from(level)),
        Datum::Int8(0),
        Datum::Float8(-1.0),
        Datum::Bool(true),
    ]))
}

fn scan_index_entries(ex: &Executor, idx_oid: Oid) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let prefix = index_prefix(idx_oid);
    let end = prefix_upper_bound(&prefix);
    let upper = end.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    let mut entries = Vec::new();
    let mut lower = Bound::Included(prefix.as_slice());
    let mut last_key: Vec<u8>;
    loop {
        let batch = kv_scan_vec(&*ex.cx.txn, lower, upper, rowstore::SCAN_BATCH)?;
        if batch.is_empty() {
            break;
        }
        let full = batch.len() == rowstore::SCAN_BATCH;
        last_key = batch[batch.len() - 1].0.clone();
        entries.extend(batch);
        if !full {
            break;
        }
        lower = Bound::Excluded(last_key.as_slice());
    }
    Ok(entries)
}

fn bt_page_stats(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
    require_superuser(cx, "must be superuser to use pageinspect functions")?;
    let relname_arg = arg_text(args, 0, "bt_page_stats")?;
    let blkno = arg_i64(args, 1, "bt_page_stats block")?;
    let (relid, _) = open_btree_index(cx, relname_arg)?;

    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let nblocks = relation_size_blocks(&mut ex, relid, "main")?.max(1);
    let blk_u32 = validate_btree_block(nblocks, blkno)?;

    let (root, level) = btree_shape(nblocks);
    let is_root = blk_u32 == root;
    let btpo_level = if is_root { level } else { 0 };
    let page_type = if btpo_level == 0 {
        b'l'
    } else if is_root {
        b'r'
    } else {
        b'i'
    };
    let flags = (if btpo_level == 0 { BTP_LEAF } else { 0 }) | (if is_root { BTP_ROOT } else { 0 });
    let prev = if blk_u32 > 1 && btpo_level == 0 { blk_u32 - 1 } else { P_NONE };
    let next = if u64::from(blk_u32) + 1 < nblocks && btpo_level == 0 { blk_u32 + 1 } else { P_NONE };

    let (live_items, avg_item_size, used_bytes) = if btpo_level == 0 {
        let entries = scan_index_entries(&ex, relid)?;
        let leaf_pages = nblocks.saturating_sub(if level == 0 { 1 } else { 2 }).max(1) as usize;
        let leaf_idx = (blk_u32 as usize).saturating_sub(if level == 0 { 1 } else { 2 });
        let slice_count = entries
            .iter()
            .enumerate()
            .filter(|(i, _)| i % leaf_pages == leaf_idx)
            .fold((0usize, 0usize), |(cnt, sz), (_, (k, _))| {
                let item_len = k.len().saturating_sub(4).max(8);
                (cnt + 1, sz + item_len)
            });
        let avg = if slice_count.0 > 0 { slice_count.1 / slice_count.0 } else { 0 };
        (slice_count.0 as i32, avg as i32, slice_count.1 + slice_count.0 * 4)
    } else {
        (0, 0, 0)
    };
    let usable = PG_BLCKSZ - PAGE_HEADER_SIZE - BTREE_OPAQUE_SIZE;
    let free_size = usable.saturating_sub(used_bytes) as i32;

    Ok(Datum::record(vec![
        Datum::Int8(i64::from(blk_u32)),
        Datum::Char(page_type),
        Datum::Int4(live_items),
        Datum::Int4(0),
        Datum::Int4(avg_item_size),
        Datum::Int4(PG_BLCKSZ as i32),
        Datum::Int4(free_size),
        Datum::Int8(i64::from(prev)),
        Datum::Int8(i64::from(next)),
        Datum::Int8(i64::from(btpo_level)),
        Datum::Int4(i32::from(flags)),
    ]))
}

fn bt_page_items(cx: &mut ExecContext, args: &[Datum]) -> Result<Vec<Datum>> {
    require_superuser(cx, "must be superuser to use pageinspect functions")?;
    let relname_arg = arg_text(args, 0, "bt_page_items")?;
    let blkno = arg_i64(args, 1, "bt_page_items block")?;
    let (relid, _) = open_btree_index(cx, relname_arg)?;

    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let nblocks = relation_size_blocks(&mut ex, relid, "main")?.max(1);
    let blk_u32 = validate_btree_block(nblocks, blkno)?;

    let (_, level) = btree_shape(nblocks);
    let leaf_offset = if level == 0 { 1usize } else { 2usize };
    if (blk_u32 as usize) < leaf_offset {
        return Ok(Vec::new());
    }
    let leaf_pages = nblocks.saturating_sub(leaf_offset as u64).max(1) as usize;
    let leaf_idx = (blk_u32 as usize) - leaf_offset;

    let entries = scan_index_entries(&ex, relid)?;
    let mut rows = Vec::new();
    let mut off: i16 = 1;
    for (i, (key, val)) in entries.iter().enumerate() {
        if i % leaf_pages != leaf_idx {
            continue;
        }
        let payload = key.get(4..).unwrap_or(&[]);
        let ctid = rowid_of_entry_value(val)
            .ok()
            .and_then(|rid| tid::from_rowid(rid).ok())
            .unwrap_or_else(|| pack_tid(0, 1));
        let mut hex = String::with_capacity(payload.len().saturating_mul(3));
        for (bi, b) in payload.iter().enumerate() {
            if bi > 0 {
                hex.push(' ');
            }
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        let itemlen = (payload.len().saturating_add(8)).min(usize::from(i16::MAX as u16)) as i16;
        rows.push(Datum::record(vec![
            Datum::Int2(off),
            ctid,
            Datum::Int2(itemlen),
            Datum::Bool(false),
            Datum::Bool(false),
            Datum::Text(hex),
            Datum::Bool(false),
            Datum::Null,
            Datum::Null,
        ]));
        off = off.saturating_add(1);
    }
    Ok(rows)
}

fn fsm_page_contents(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
    require_superuser(cx, "must be superuser to use raw page functions")?;
    let page = arg_bytea(args, 0, "fsm_page_contents")?;
    require_exact_page_size(page)?;
    if is_new_page(page) {
        return Ok(Datum::Null);
    }
    let next_slot = read_i32_le(page, PAGE_HEADER_SIZE).unwrap_or(0);
    let mut out = String::new();
    use std::fmt::Write as _;
    if let Some(nodes) = page.get(FSM_HEADER_SIZE..PG_BLCKSZ) {
        for (i, &val) in nodes.iter().enumerate() {
            if val != 0 {
                let _ = writeln!(&mut out, "{i}: {val}");
            }
        }
    }
    let _ = writeln!(&mut out, "fp_next_slot: {next_slot}");
    Ok(Datum::Text(out))
}

fn brin_metapage_info(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
    require_superuser(cx, "must be superuser to use raw page functions")?;
    let page = arg_bytea(args, 0, "brin_metapage_info")?;
    require_exact_page_size(page)?;
    if is_new_page(page) {
        return Ok(Datum::Null);
    }
    let pd_special = usize::from(read_u16_le(page, 16).unwrap_or(0));
    let special_size = PG_BLCKSZ.saturating_sub(pd_special);
    if special_size != BRIN_SPECIAL_SIZE || pd_special > PG_BLCKSZ {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "input page is not a valid BRIN page")
            .with_detail(format!("Expected special size {BRIN_SPECIAL_SIZE}, got {special_size}.")));
    }
    let page_type = read_u16_le(page, PG_BLCKSZ - 2).unwrap_or(0);
    if page_type != BRIN_PAGETYPE_META {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "page is not a BRIN page of type \"metapage\"",
        )
        .with_detail(format!("Expected special type {BRIN_PAGETYPE_META:08x}, got {page_type:08x}.")));
    }
    let magic = read_u32_le(page, PAGE_HEADER_SIZE).unwrap_or(0);
    let version = read_i32_le(page, PAGE_HEADER_SIZE + 4).unwrap_or(0);
    let pages_per_range = read_i32_le(page, PAGE_HEADER_SIZE + 8).unwrap_or(0);
    let last_revmap = read_u32_le(page, PAGE_HEADER_SIZE + 12).unwrap_or(0);

    Ok(Datum::record(vec![
        Datum::Text(format!("0x{magic:08X}")),
        Datum::Int4(version),
        Datum::Int4(pages_per_range),
        Datum::Int8(i64::from(last_revmap)),
    ]))
}

fn hash_metapage_info(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
    require_superuser(cx, "must be superuser to use raw page functions")?;
    let page = arg_bytea(args, 0, "hash_metapage_info")?;
    require_exact_page_size(page)?;

    let pagetype = if is_new_page(page) {
        0u16
    } else {
        let pd_special = usize::from(read_u16_le(page, 16).unwrap_or(0));
        let special_size = PG_BLCKSZ.saturating_sub(pd_special);
        if special_size != HASH_OPAQUE_SIZE || pd_special > PG_BLCKSZ {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "input page is not a valid hash page")
                .with_detail(format!("Expected special size {HASH_OPAQUE_SIZE}, got {special_size}.")));
        }
        let opaque = PG_BLCKSZ - HASH_OPAQUE_SIZE;
        let page_id = read_u16_le(page, opaque + 14).unwrap_or(0);
        if page_id != HASHO_PAGE_ID {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "input page is not a valid hash page")
                .with_detail(format!("Expected {HASHO_PAGE_ID:08x}, got {page_id:08x}.")));
        }
        read_u16_le(page, opaque + 12).unwrap_or(0) & LH_PAGE_TYPE
    };

    if !matches!(pagetype, 0 | LH_OVERFLOW_PAGE | LH_BUCKET_PAGE | LH_BITMAP_PAGE | LH_META_PAGE) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid hash page type {pagetype:08x}"),
        ));
    }
    if pagetype != LH_META_PAGE {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "page is not a hash meta page"));
    }

    let magic = read_u32_le(page, PAGE_HEADER_SIZE).unwrap_or(0);
    let version = read_u32_le(page, PAGE_HEADER_SIZE + 4).unwrap_or(0);
    let ntuples = read_f64_le(page, PAGE_HEADER_SIZE + 8).unwrap_or(0.0);
    let ffactor = read_u16_le(page, PAGE_HEADER_SIZE + 16).unwrap_or(0);
    let bsize = read_u16_le(page, PAGE_HEADER_SIZE + 18).unwrap_or(0);
    let bmsize = read_u16_le(page, PAGE_HEADER_SIZE + 20).unwrap_or(0);
    let bmshift = read_u16_le(page, PAGE_HEADER_SIZE + 22).unwrap_or(0);
    let maxbucket = read_u32_le(page, PAGE_HEADER_SIZE + 24).unwrap_or(0);
    let highmask = read_u32_le(page, PAGE_HEADER_SIZE + 28).unwrap_or(0);
    let lowmask = read_u32_le(page, PAGE_HEADER_SIZE + 32).unwrap_or(0);
    let ovflpoint = read_u32_le(page, PAGE_HEADER_SIZE + 36).unwrap_or(0);
    let firstfree = read_u32_le(page, PAGE_HEADER_SIZE + 40).unwrap_or(0);
    let nmaps = read_u32_le(page, PAGE_HEADER_SIZE + 44).unwrap_or(0);
    let procid = read_u32_le(page, PAGE_HEADER_SIZE + 48).unwrap_or(0);

    let mut spares = Vec::with_capacity(HASH_MAX_SPLITPOINTS);
    for i in 0..HASH_MAX_SPLITPOINTS {
        spares.push(Datum::Int8(i64::from(read_u32_le(page, HASH_META_OFFSET_SPARES + i * 4).unwrap_or(0))));
    }
    let mut mapp = Vec::with_capacity(HASH_MAX_BITMAPS);
    for i in 0..HASH_MAX_BITMAPS {
        mapp.push(Datum::Int8(i64::from(read_u32_le(page, HASH_META_OFFSET_MAPP + i * 4).unwrap_or(0))));
    }

    Ok(Datum::record(vec![
        Datum::Int8(i64::from(magic)),
        Datum::Int8(i64::from(version)),
        Datum::Float8(ntuples),
        Datum::Int4(i32::from(ffactor)),
        Datum::Int4(i32::from(bsize)),
        Datum::Int4(i32::from(bmsize)),
        Datum::Int4(i32::from(bmshift)),
        Datum::Int8(i64::from(maxbucket)),
        Datum::Int8(i64::from(highmask)),
        Datum::Int8(i64::from(lowmask)),
        Datum::Int8(i64::from(ovflpoint)),
        Datum::Int8(i64::from(firstfree)),
        Datum::Int8(i64::from(nmaps)),
        Datum::Oid(procid),
        Datum::Array(Box::new(Array::from_vec(oids::INT8, spares))),
        Datum::Array(Box::new(Array::from_vec(oids::INT8, mapp))),
    ]))
}

fn gist_page_opaque_info(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
    require_superuser(cx, "must be superuser to use raw page functions")?;
    let page = arg_bytea(args, 0, "gist_page_opaque_info")?;
    require_exact_page_size(page)?;
    if is_new_page(page) {
        return Ok(Datum::Null);
    }
    let pd_special = usize::from(read_u16_le(page, 16).unwrap_or(0));
    let special_size = PG_BLCKSZ.saturating_sub(pd_special);
    if special_size != GIST_OPAQUE_SIZE || pd_special > PG_BLCKSZ {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "input page is not a valid GiST page")
            .with_detail(format!("Expected special size {GIST_OPAQUE_SIZE}, got {special_size}.")));
    }
    let opaque = PG_BLCKSZ - GIST_OPAQUE_SIZE;
    let page_id = read_u16_le(page, opaque + 14).unwrap_or(0);
    if page_id != GIST_PAGE_ID {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "input page is not a valid GiST page")
            .with_detail(format!("Expected {GIST_PAGE_ID:08x}, got {page_id:08x}.")));
    }

    let lsn = read_lsn_le(page, 0).unwrap_or(0);
    let nsn = read_lsn_le(page, opaque).unwrap_or(0);
    let rightlink = read_u32_le(page, opaque + 8).unwrap_or(0);
    let mut flagbits = read_u16_le(page, opaque + 12).unwrap_or(0);
    let mut flags = Vec::new();
    for (mask, name) in [
        (F_LEAF, "leaf"),
        (F_DELETED, "deleted"),
        (F_TUPLES_DELETED, "tuples_deleted"),
        (F_FOLLOW_RIGHT, "follow_right"),
        (F_HAS_GARBAGE, "has_garbage"),
    ] {
        if flagbits & mask != 0 {
            flags.push(Datum::text(name));
            flagbits &= !mask;
        }
    }
    if flagbits != 0 {
        flags.push(Datum::Text(format!("{flagbits:x}")));
    }

    Ok(Datum::record(vec![
        Datum::Int8(lsn as i64),
        Datum::Int8(nsn as i64),
        Datum::Int8(i64::from(rightlink)),
        Datum::Array(Box::new(Array::from_vec(oids::TEXT, flags))),
    ]))
}

// ---------------------------------------------------------------------------
// pg_walinspect 1.1 (WAL-less CoW engine: validate LSNs, return honest empty sets)
// ---------------------------------------------------------------------------

fn pg_get_wal_record_info(cx: &ExecContext, args: &[Datum]) -> Result<Datum> {
    let lsn = arg_i64(args, 0, "pg_get_wal_record_info")? as u64;
    if let Some(curr) = cx.txn.commit_position() {
        if lsn > curr {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "WAL input LSN must be less than current LSN",
            )
            .with_detail(format!("Current WAL LSN on the database system is at {}.", format_lsn(curr))));
        }
    }
    if lsn < PG_XLOG_BLCKSZ {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("could not read WAL at LSN {}", format_lsn(lsn)),
        ));
    }
    Err(PgError::new(
        SqlState::INTERNAL_ERROR,
        format!("could not find a valid record after {}", format_lsn(lsn)),
    ))
}

fn pg_get_wal_range_empty(_cx: &ExecContext, args: &[Datum]) -> Result<Vec<Datum>> {
    let start_lsn = arg_i64(args, 0, "pg_walinspect start_lsn")? as u64;
    let end_lsn = arg_i64(args, 1, "pg_walinspect end_lsn")? as u64;
    if start_lsn > end_lsn {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "WAL start LSN must be less than end LSN",
        ));
    }
    Ok(Vec::new())
}

fn pg_get_wal_till_end_empty(_cx: &ExecContext, args: &[Datum]) -> Result<Vec<Datum>> {
    let _start_lsn = arg_i64(args, 0, "pg_walinspect start_lsn")? as u64;
    Ok(Vec::new())
}

// ---------------------------------------------------------------------------
// pg_logicalinspect 1.0
// ---------------------------------------------------------------------------

/// Match PostgreSQL 18.7 `parse_snapshot_filename`: strict uppercase `%X-%X.snap` round-trip.
fn parse_snapshot_filename(filename: &str) -> Result<(u32, u32)> {
    let bad = || {
        PgError::new(
            SqlState::INTERNAL_ERROR,
            format!("invalid snapshot file name \"{filename}\""),
        )
    };
    let stem = filename.strip_suffix(".snap").ok_or_else(bad)?;
    let (hi_str, lo_str) = stem.split_once('-').ok_or_else(bad)?;
    if hi_str.is_empty()
        || lo_str.is_empty()
        || !hi_str.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
        || !lo_str.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
    {
        return Err(bad());
    }
    let hi = u32::from_str_radix(hi_str, 16).map_err(|_| bad())?;
    let lo = u32::from_str_radix(lo_str, 16).map_err(|_| bad())?;
    if format!("{hi:X}-{lo:X}.snap") != filename {
        return Err(bad());
    }
    Ok((hi, lo))
}

fn pg_get_logical_snapshot(_cx: &ExecContext, args: &[Datum]) -> Result<Datum> {
    let filename = arg_text(args, 0, "pg_logicalinspect filename")?;
    let _ = parse_snapshot_filename(filename)?;
    Err(PgError::new(
        SqlState::UNDEFINED_FILE,
        format!("could not open file \"pg_logical/snapshots/{filename}\": No such file or directory"),
    ))
}
