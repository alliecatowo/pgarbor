//! Independent standby reclaim and reachability tracing built directly on `pgarbor-storage`
//! and `pgarbor-branches` (no duplicated CRC32C, page, B+tree, overflow, BranchRecord, or
//! `unsafe` hole-punching code).
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pgarbor_branches::BranchRootResolver;
use pgarbor_common::{PageId, PgError, Result};
use pgarbor_storage::container::recovery::read_slots;
use pgarbor_storage::format::consts::{FEATURE_ENCRYPTED_PAGES, FEATURE_HISTORY_RECLAIM};
use pgarbor_storage::format::{choose_slot, decode_page, page_offset, PageRef, SlotStatus, Superblock};
use pgarbor_storage::gc::reclaim::coalesce_page_ranges;
use pgarbor_storage::gc::trace::{collect_roots, trace};
use pgarbor_storage::io::{OpenMode, OsVfs, Vfs};
use pgarbor_storage::pager::PageSource;

use crate::ReclaimReport;

/// Decode a superblock slot image via `pgarbor_storage::format::Superblock::decode`.
pub(crate) fn decode_superblock_slot(bytes: &[u8]) -> Result<Option<Superblock>> {
    match Superblock::decode(bytes)? {
        SlotStatus::Empty => Ok(None),
        SlotStatus::Valid(sb) => Ok(Some(sb)),
        SlotStatus::BadMagic => Err(PgError::corruption("invalid superblock magic in replication stream")),
        SlotStatus::BadChecksum { stored, computed } => Err(PgError::corruption(format!(
            "superblock checksum mismatch in replication stream (computed 0x{computed:08x}, stored 0x{stored:08x})"
        ))),
        SlotStatus::UnsupportedVersion(v) => {
            Err(PgError::corruption(format!("unsupported superblock format version {v}")))
        }
        SlotStatus::UnsupportedFeatures(bits) => {
            Err(PgError::corruption(format!("unsupported superblock feature flags 0x{bits:016x}")))
        }
        SlotStatus::Invalid(reason) => Err(PgError::corruption(format!("invalid superblock: {reason}"))),
    }
}

/// Return the active superblock slot index (0 or 1) and decoded `Superblock`, delegating
/// dual-slot tie/corruption/feature rules to `pgarbor_storage::format::choose_slot`.
pub(crate) fn read_active_slot_from_file(path: &Path) -> Result<(usize, Superblock)> {
    let file = OsVfs
        .open(path, OpenMode::ReadOnly)
        .map_err(|e| PgError::io(&format!("could not open \"{}\"", path.display()), &e))?;
    let slots = read_slots(&*file, path)?;
    let choice = choose_slot(path, &slots)?;
    if (choice.superblock.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
        return Err(PgError::unimplemented(
            "REPL-ENC",
            "streaming replication is unsupported on encrypted databases",
        ));
    }
    Ok((choice.slot, choice.superblock))
}

/// Adapter exposing raw page reads as a `pgarbor_storage::PageSource` verified by `decode_page`.
struct RawPageSource<'a> {
    page_size: u32,
    read_raw: &'a dyn Fn(u64) -> Result<Vec<u8>>,
}

impl PageSource for RawPageSource<'_> {
    fn page_size(&self) -> u32 {
        self.page_size
    }

    fn read_page(&self, id: PageId) -> Result<PageRef> {
        let raw = (self.read_raw)(id.0)?;
        let page = decode_page(self.page_size, id, &raw)?;
        Ok(Arc::new(page))
    }
}

/// Trace every page reachable from `dir_roots` using `pgarbor_storage::gc::trace` and
/// `pgarbor_branches::BranchRootResolver`.
pub(crate) fn trace_reachable_from_roots(
    page_size: u32,
    page_count: u64,
    dir_roots: &[u64],
    read_raw: &dyn Fn(u64) -> Result<Vec<u8>>,
) -> Result<HashSet<u64>> {
    let src = RawPageSource { page_size, read_raw };
    let resolver = BranchRootResolver;
    let mut roots = Vec::new();
    for &dir_root in dir_roots {
        if dir_root != 0 {
            roots.extend(collect_roots(&src, PageId(dir_root), &resolver)?);
        }
    }
    let traced = trace(&src, page_count, &roots, false)?;
    let mut reachable = HashSet::with_capacity(traced.reachable.len() as usize);
    for pid in 1..=page_count {
        if traced.reachable.contains(PageId(pid)) {
            reachable.insert(pid);
        }
    }
    Ok(reachable)
}

/// Return true when an `io::Error` from `FileIo::punch_hole` indicates the filesystem cannot punch holes.
fn is_punch_unsupported(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    matches!(err.raw_os_error(), Some(22 | 45 | 95)) // EINVAL, ENOTSUP (macOS), EOPNOTSUPP (Linux)
}

pub(crate) struct StandbyReclaimer {
    candidates: BTreeMap<u64, Instant>,
}

impl StandbyReclaimer {
    pub(crate) fn new() -> Self {
        Self { candidates: BTreeMap::new() }
    }

    pub(crate) fn run_pass(
        &mut self,
        data_path: &Path,
        pinned_dir_roots: &[u64],
        skip_punch: bool,
        now: Instant,
        grace: Duration,
        report_only: bool,
    ) -> Result<ReclaimReport> {
        let mode = if report_only { OpenMode::ReadOnly } else { OpenMode::ReadWrite };
        let file = OsVfs
            .open(data_path, mode)
            .map_err(|e| PgError::io("standby reclaim open", &e))?;
        let slots = read_slots(&*file, data_path)?;
        let active = choose_slot(data_path, &slots)?.superblock;
        if (active.feature_flags & FEATURE_ENCRYPTED_PAGES) != 0 {
            return Err(PgError::unimplemented(
                "REPL-ENC",
                "standby reclaim is unsupported on encrypted databases",
            ));
        }
        let mut dir_roots = Vec::with_capacity(2 + pinned_dir_roots.len());
        for s in &slots {
            if let SlotStatus::Valid(sb) = s {
                dir_roots.push(sb.directory_root.0);
            }
        }
        dir_roots.extend_from_slice(pinned_dir_roots);
        dir_roots.sort_unstable();
        dir_roots.dedup();

        let ps = active.page_size;
        let page_count = active.page_count;
        let read_raw = |pid: u64| -> Result<Vec<u8>> {
            if pid == 0 {
                return Err(PgError::corruption("null page id 0 cannot be addressed"));
            }
            let mut buf = vec![0u8; ps as usize];
            file.read_exact_at(page_offset(ps, PageId(pid)), &mut buf)
                .map_err(|e| PgError::io(&format!("reclaim read page {pid}"), &e))?;
            Ok(buf)
        };
        let reachable = trace_reachable_from_roots(ps, page_count, &dir_roots, &read_raw)?;
        self.candidates.retain(|pid, _| *pid <= page_count && !reachable.contains(pid));
        for pid in 1..=page_count {
            if !reachable.contains(&pid) {
                self.candidates.entry(pid).or_insert(now);
            }
        }
        let unmarked_pages = self.candidates.len() as u64;
        let ready: Vec<PageId> = self
            .candidates
            .iter()
            .filter(|(_, seen)| now.duration_since(**seen) >= grace)
            .map(|(&pid, _)| PageId(pid))
            .collect();
        let waiting = unmarked_pages.saturating_sub(ready.len() as u64);

        let mut punched_pages = 0u64;
        let mut punched_bytes = 0u64;
        let mut punch_supported = true;
        // Enforce FEATURE_HISTORY_RECLAIM and avoid punching while pre-swap readers are active.
        let can_punch = !report_only
            && !skip_punch
            && (active.feature_flags & FEATURE_HISTORY_RECLAIM) != 0;
        if !can_punch && !report_only {
            punch_supported = (active.feature_flags & FEATURE_HISTORY_RECLAIM) != 0;
        }
        if can_punch && !ready.is_empty() {
            for (off, len) in coalesce_page_ranges(ps, &ready) {
                match file.punch_hole(off, len) {
                    Ok(()) => {
                        punched_bytes = punched_bytes.saturating_add(len);
                    }
                    Err(e) if is_punch_unsupported(&e) => {
                        punch_supported = false;
                        break;
                    }
                    Err(e) => return Err(PgError::io("standby hole punch", &e)),
                }
            }
            punched_pages = punched_bytes / u64::from(ps);
            if punch_supported {
                for pid in &ready {
                    self.candidates.remove(&pid.0);
                }
            }
        }

        Ok(ReclaimReport {
            total_pages: page_count,
            reachable_pages: reachable.len() as u64,
            unmarked_pages,
            candidates_waiting: waiting,
            punched_pages,
            punched_bytes,
            punch_supported,
            report_only,
        })
    }
}
