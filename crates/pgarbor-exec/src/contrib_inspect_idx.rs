//! Index, FSM, WAL, and logical snapshot inspection helpers, split from `contrib_inspect.rs`.
use super::*;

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

pub(super) fn bt_metap(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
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

pub(super) fn bt_page_stats(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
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
        let avg = slice_count.1.checked_div(slice_count.0).unwrap_or(0);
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

pub(super) fn bt_page_items(cx: &mut ExecContext, args: &[Datum]) -> Result<Vec<Datum>> {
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

pub(super) fn fsm_page_contents(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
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

pub(super) fn brin_metapage_info(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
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

pub(super) fn hash_metapage_info(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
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

pub(super) fn gist_page_opaque_info(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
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

pub(super) fn pg_get_wal_record_info(cx: &ExecContext, args: &[Datum]) -> Result<Datum> {
    let lsn = arg_i64(args, 0, "pg_get_wal_record_info")? as u64;
    if let Some(curr) = cx.txn.commit_position()
        && lsn > curr {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "WAL input LSN must be less than current LSN",
            )
            .with_detail(format!("Current WAL LSN on the database system is at {}.", format_lsn(curr))));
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

pub(super) fn pg_get_wal_range_empty(_cx: &ExecContext, args: &[Datum]) -> Result<Vec<Datum>> {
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

pub(super) fn pg_get_wal_till_end_empty(_cx: &ExecContext, args: &[Datum]) -> Result<Vec<Datum>> {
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

pub(super) fn pg_get_logical_snapshot(_cx: &ExecContext, args: &[Datum]) -> Result<Datum> {
    let filename = arg_text(args, 0, "pg_logicalinspect filename")?;
    let _ = parse_snapshot_filename(filename)?;
    Err(PgError::new(
        SqlState::UNDEFINED_FILE,
        format!("could not open file \"pg_logical/snapshots/{filename}\": No such file or directory"),
    ))
}
