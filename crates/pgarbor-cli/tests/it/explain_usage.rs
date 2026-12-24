//! EXPLAIN shows what planning and the nodes used.
use crate::support;
use support::*;

#[test]
fn explain_shows_planning_memory_and_buffers_without_analyze() {
    let c = Cli::new();
    c.init();
    // PostgreSQL 18.7: `Result`, `Planning:`, `  Memory: used=NkB  allocated=NkB`.
    let run = |sql: &str| {
        let out = c.run(&["exec", path(&c.db), "-c", sql]);
        code(&out, 0);
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let memory = run("EXPLAIN (MEMORY, COSTS OFF) SELECT 1");
    assert!(memory.contains("Planning:") && memory.contains("  Memory: used="), "{memory}");
    assert!(!memory.contains("used=0kB  allocated=0kB"), "{memory}");
    // Without ANALYZE the other formats still list the counts, all zero for a node.
    let json = run("EXPLAIN (BUFFERS, COSTS OFF, FORMAT JSON) SELECT 1");
    assert_eq!(json.matches("\"Shared Hit Blocks\": 0").count(), 2, "{json}");
    let timed = run("SET track_io_timing = on; EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1");
    assert!(timed.contains("\"Shared I/O Read Time\": 0.000"), "{timed}");
}
