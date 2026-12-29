//! Reachability tracing, structural tree copying and compaction (STORE-14..16).
pub mod compact;
pub mod copy;
pub mod reclaim;
pub mod rekey;
pub mod trace;

pub use copy::TreeCopier;
pub use reclaim::{
    apparent_size_warning, check_file_identity_change, coalesce_page_ranges, compare_with_doctor,
    disk_usage_warning, probe_punch_hole, reclaim_garbage_threshold, reclaim_mark, reclaim_punch,
    reclaim_run, CandidateSet, DiskReserve, DoctorComparison, PinnedRoots, ReclaimConfig,
    ReclaimCoordinator, ReclaimMode, ReclaimReport, RootPinGuard, RootPinTable, WritePurpose,
    DEFAULT_HISTORY_SIZE_BYTES, DEFAULT_HISTORY_WINDOW_US, DEFAULT_RESERVE_PAGES,
    DISK_WARN_HARD_PCT, DISK_WARN_SOFT_PCT, EXT4_ASSUMED_MAX_FILE_BYTES, HISTORY_FLOOR_US,
    PUNCH_PROBE_SUFFIX, RECLAIM_GRACE_US, RECLAIM_MIN_GARBAGE_BYTES,
};
pub use trace::{collect_roots, trace, visit_tree, KindCounts, ReachSet, RootUsage, TraceResult};
