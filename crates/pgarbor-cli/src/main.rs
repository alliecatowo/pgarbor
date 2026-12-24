//! The `pgarbor` binary: a thin shell over the library (`pgarbor_cli::run_from_env`), so integration
//! tests can drive the same code. The default panic hook is kept on purpose (harness-02: the
//! standard `panicked at` line on stderr is how crashes are classified).
/// `EXPLAIN (MEMORY)` asks it what planning allocated.
#[global_allocator]
static ALLOCATOR: pgarbor_common::memcount::CountingAllocator = pgarbor_common::memcount::CountingAllocator;

fn main() -> std::process::ExitCode {
    pgarbor_cli::run_from_env()
}
