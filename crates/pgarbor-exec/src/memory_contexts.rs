//! The memory a session holds (PostgreSQL `utils/mmgr/mcxt.c`, `utils/adt/mcxtfuncs.c`).
//!
//! There are no allocators of their own behind these contexts: each counts the heap allocations of one kind
//! of thing the session keeps between statements.
use crate::context::{EngineServices, GucAccess};
use pgarbor_catalog::session::MemoryContext;

/// The root, then its children.
pub fn contexts(services: &dyn EngineServices, guc: &dyn GucAccess) -> Vec<MemoryContext> {
    let context = |name, level, bytes, blocks| MemoryContext {
        name,
        kind: "AllocSet",
        ident: None,
        level,
        bytes,
        blocks,
        free_bytes: 0,
        free_chunks: 0,
    };
    let (bytes, blocks) = guc.held_memory();
    let mut all = vec![
        context("TopMemoryContext", 1, 0, 0),
        context("GUCMemoryContext", 2, bytes, blocks),
    ];
    all.extend(services.held_memory());
    all
}

/// The lines `MemoryContextStatsDetail` writes to the server log for process `pid`.
pub fn log(services: &dyn EngineServices, guc: &dyn GucAccess, pid: i32) {
    let all = contexts(services, guc);
    services.server_log(&format!("LOG:  logging memory contexts of PID {pid}"));
    for c in &all {
        let ident = c.ident.as_ref().map(|s| format!(": {}", s.chars().take(100).collect::<String>().replace('\n', " ")));
        let used = c.bytes.saturating_sub(c.free_bytes);
        services.server_log(&format!(
            "LOG:  level: {}; {}{}: {} total in {} blocks; {} free ({} chunks); {} used",
            c.level,
            c.name,
            ident.unwrap_or_default(),
            c.bytes,
            c.blocks,
            c.free_bytes,
            c.free_chunks,
            used,
        ));
    }
    let (bytes, blocks, free_bytes, free_chunks) = all.iter().fold((0, 0, 0, 0), |(b, n, f, fc), c| {
        (b + c.bytes, n + c.blocks, f + c.free_bytes, fc + c.free_chunks)
    });
    let used = bytes.saturating_sub(free_bytes);
    services.server_log(&format!(
        "LOG:  Grand total: {bytes} bytes in {blocks} blocks; {free_bytes} free ({free_chunks} chunks); {used} used"
    ));
}
