//! Page synthesis and heap page inspection helpers, split from `contrib_inspect.rs`.
use super::*;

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

pub(super) fn get_raw_page(cx: &mut ExecContext, args: &[Datum], with_fork: bool) -> Result<Datum> {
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
    rows: Option<&BlockRows>,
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

pub(super) fn btree_shape(nblocks: u64) -> (u32, u32) {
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

pub(super) fn page_header(cx: &mut ExecContext, args: &[Datum]) -> Result<Datum> {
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

pub(super) fn heap_page_items(cx: &mut ExecContext, args: &[Datum]) -> Result<Vec<Datum>> {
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
                let bitmap_bytes = natts.div_ceil(8);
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
