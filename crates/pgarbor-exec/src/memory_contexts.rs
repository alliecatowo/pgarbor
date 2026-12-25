//! The memory a session holds (PostgreSQL `utils/mmgr/mcxt.c`, `utils/adt/mcxtfuncs.c`).
//!
//! There are no allocators of their own behind these contexts: each counts the heap allocations of one kind
//! of thing the session keeps between statements.
use crate::context::{EngineServices, GucAccess};
use pgarbor_catalog::session::MemoryContext;

/// The root, then its children.
pub fn contexts(services: &dyn EngineServices, guc: &dyn GucAccess) -> Vec<MemoryContext> {
    let context = |name, bytes, blocks| MemoryContext { name, ident: None, bytes, blocks };
    let (bytes, blocks) = guc.held_memory();
    let mut all = vec![context("TopMemoryContext", 0, 0), context("GUCMemoryContext", bytes, blocks)];
    all.extend(services.held_memory());
    all
}

/// The lines `MemoryContextStatsDetail` writes to the server log for process `pid`.
pub fn log(services: &dyn EngineServices, guc: &dyn GucAccess, pid: i32) {
    let all = contexts(services, guc);
    services.server_log(&format!("LOG:  logging memory contexts of PID {pid}"));
    for (i, c) in all.iter().enumerate() {
        let ident = c.ident.as_ref().map(|s| format!(": {}", s.chars().take(100).collect::<String>().replace('\n', " ")));
        services.server_log(&format!(
            "LOG:  level: {}; {}{}: {} total in {} blocks; 0 free (0 chunks); {} used",
            1 + u32::from(i > 0),
            c.name,
            ident.unwrap_or_default(),
            c.bytes,
            c.blocks,
            c.bytes
        ));
    }
    let (bytes, blocks) = all.iter().fold((0, 0), |(a, b), c| (a + c.bytes, b + c.blocks));
    services.server_log(&format!(
        "LOG:  Grand total: {bytes} bytes in {blocks} blocks; 0 free (0 chunks); {bytes} used"
    ));
}
