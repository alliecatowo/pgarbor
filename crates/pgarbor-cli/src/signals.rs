//! Process signals without the `libc` crate (amendment pgarbor-cli-01). Fully implemented, no lease.
//!
//! `signal(2)` is declared directly (std links libc). The handler only stores into atomics, so it
//! is async-signal-safe. glibc `signal()` installs handlers with SA_RESTART, which means a blocking
//! `accept()`/`read()` is NOT interrupted: every long-running loop in this program polls
//! [`shutdown_requested`] (the wire listener polls its stop flag every 50 ms; `serve` polls this flag
//! every 50 ms and then calls `Server::shutdown`).
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static RELOAD: AtomicBool = AtomicBool::new(false);
static RELOAD_ENABLED: AtomicBool = AtomicBool::new(false);
static LAST_SIGNAL: AtomicI32 = AtomicI32::new(0);
static FRONT_SHUTDOWN: AtomicBool = AtomicBool::new(false);
static FRONT_RELOAD: AtomicBool = AtomicBool::new(false);
#[cfg(all(unix, test))]
static FRONT_LAST_SIG: AtomicI32 = AtomicI32::new(0);

pub const SIGHUP: i32 = 1;
pub const SIGINT: i32 = 2;
pub const SIGTERM: i32 = 15;

#[cfg(unix)]
unsafe extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
extern "C" fn on_signal(sig: i32) {
    if sig == SIGHUP && RELOAD_ENABLED.load(Ordering::SeqCst) {
        RELOAD.store(true, Ordering::SeqCst);
        return;
    }
    LAST_SIGNAL.store(sig, Ordering::SeqCst);
    SHUTDOWN.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
extern "C" fn on_front_signal(sig: i32) {
    #[cfg(test)]
    FRONT_LAST_SIG.store(sig, Ordering::SeqCst);
    if sig == SIGHUP {
        FRONT_RELOAD.store(true, Ordering::SeqCst);
    } else {
        FRONT_SHUTDOWN.store(true, Ordering::SeqCst);
    }
}

#[cfg(unix)]
fn install_handler(sig: i32, handler: extern "C" fn(i32)) -> std::io::Result<usize> {
    // SAFETY: `signal` is the C library function; only private async-signal-safe atomic-only handlers are passed.
    let prev = unsafe { signal(sig, handler as *const () as usize) };
    if prev == usize::MAX {
        return Err(std::io::Error::last_os_error());
    }
    Ok(prev)
}

/// Install the `postgres` front-end signal profile (`SIGHUP` -> reload, `SIGINT`/`SIGTERM` -> shutdown).
pub(crate) fn install_front_handlers() -> std::io::Result<()> {
    FRONT_SHUTDOWN.store(false, Ordering::SeqCst);
    FRONT_RELOAD.store(false, Ordering::SeqCst);
    #[cfg(all(unix, test))]
    FRONT_LAST_SIG.store(0, Ordering::SeqCst);
    #[cfg(unix)]
    {
        for sig in [SIGHUP, SIGINT, SIGTERM] {
            install_handler(sig, on_front_signal)?;
        }
    }
    Ok(())
}

/// True when the front-end signal handler received `SIGTERM` or `SIGINT` (or [`request_front_shutdown`]).
pub(crate) fn front_shutdown_requested() -> bool {
    FRONT_SHUTDOWN.load(Ordering::SeqCst)
}

/// Atomically consume a pending front-end `SIGHUP` reload request.
pub(crate) fn take_front_reload_request() -> bool {
    FRONT_RELOAD.swap(false, Ordering::SeqCst)
}

/// Trigger a front-end reload request (tests / programmatic callers).
pub(crate) fn request_front_reload() {
    FRONT_RELOAD.store(true, Ordering::SeqCst);
}

/// Trigger a front-end shutdown request (tests / programmatic callers).
pub(crate) fn request_front_shutdown() {
    FRONT_SHUTDOWN.store(true, Ordering::SeqCst);
}

/// Install handlers for SIGINT, SIGTERM and SIGHUP that request a clean shutdown. Idempotent.
pub fn install() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        for sig in [SIGINT, SIGTERM, SIGHUP] {
            install_handler(sig, on_signal)?;
        }
    }
    Ok(())
}

/// True once SIGINT/SIGTERM/SIGHUP arrived (or [`request_shutdown`] was called).
pub fn shutdown_requested() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}

/// The signal number that triggered shutdown (0 if none / manual).
pub fn last_signal() -> i32 {
    LAST_SIGNAL.load(Ordering::SeqCst)
}

/// Manual trigger (tests, internal errors).
pub fn request_shutdown() {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

/// Clear the flag (tests).
pub fn reset() {
    SHUTDOWN.store(false, Ordering::SeqCst);
    RELOAD.store(false, Ordering::SeqCst);
    LAST_SIGNAL.store(0, Ordering::SeqCst);
}

/// Enable or disable treating `SIGHUP` as a live config reload request instead of shutdown.
pub fn set_sighup_reload(enabled: bool) {
    RELOAD_ENABLED.store(enabled, Ordering::SeqCst);
    if !enabled {
        RELOAD.store(false, Ordering::SeqCst);
    }
}

/// Atomically consume a pending `SIGHUP` reload request.
pub fn take_reload_request() -> bool {
    RELOAD.swap(false, Ordering::SeqCst)
}

/// Request a live config reload (tests / programmatic callers).
pub fn request_reload() {
    RELOAD.store(true, Ordering::SeqCst);
}

/// Holds signal handlers for as long as it lives (see [`guard`]) and then puts back the ones it
/// replaced, so guards nest.
#[must_use]
pub struct Guard {
    previous: Vec<(i32, usize)>,
}

/// Route SIGINT/SIGTERM/SIGHUP to the shutdown flag until the returned [`Guard`] is dropped. The
/// outermost guard starts from a clear flag and leaves it clear; dropping it restores the default
/// dispositions, so a Ctrl-C at the prompt kills the process again.
pub fn guard() -> std::io::Result<Guard> {
    guarded(&[SIGINT, SIGTERM, SIGHUP])
}

/// [`guard`] for SIGINT alone: an interactive statement or a pager takes Ctrl-C, while SIGTERM and
/// SIGHUP keep ending the process.
pub fn guard_interrupt() -> std::io::Result<Guard> {
    guarded(&[SIGINT])
}

fn guarded(signals: &[i32]) -> std::io::Result<Guard> {
    let mut held = Guard { previous: Vec::new() };
    #[cfg(unix)]
    {
        for &sig in signals {
            let previous = install_handler(sig, on_signal)?;
            held.previous.push((sig, previous));
        }
    }
    if held.outermost() {
        reset();
    }
    Ok(held)
}

impl Guard {
    /// No guard was in place for any of its signals before this one.
    fn outermost(&self) -> bool {
        self.previous.iter().all(|&(_, previous)| previous == 0)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            for &(sig, previous) in &self.previous {
                // SAFETY: `previous` is what `signal` returned for this signal.
                unsafe { signal(sig, previous) };
            }
        }
        if self.outermost() {
            reset();
        }
    }
}

/// Sleep for `total` in short steps. False as soon as shutdown is requested; true when the whole
/// pause elapsed.
pub fn pause(total: std::time::Duration) -> bool {
    let end = std::time::Instant::now() + total;
    loop {
        if shutdown_requested() {
            return false;
        }
        let now = std::time::Instant::now();
        if now >= end {
            return true;
        }
        std::thread::sleep((end - now).min(std::time::Duration::from_millis(50)));
    }
}

/// Send `sig` to process `pid` (used by `branch exec` to forward SIGTERM/SIGINT to the child).
/// Returns false when the process does not exist or on non-unix targets.
pub fn send_signal(pid: u32, sig: i32) -> bool {
    #[cfg(unix)]
    {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        // SAFETY: plain libc call with positive pid.
        unsafe { kill(pid, sig) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, sig);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_signal_rejects_zero_and_overflowing_pids() {
        assert!(!send_signal(0, 0));
        assert!(!send_signal((i32::MAX as u32) + 1, 0));
        assert!(!send_signal(u32::MAX, 0));
    }

    #[cfg(unix)]
    #[test]
    fn sighup_reload_flag_routes_sighup_without_shutdown() {
        reset();
        set_sighup_reload(true);
        on_signal(SIGHUP);
        assert!(take_reload_request(), "SIGHUP should set reload flag when enabled");
        assert!(!take_reload_request(), "reload flag should be consumed atomically");
        assert!(!shutdown_requested(), "SIGHUP must not trigger shutdown while reload is enabled");

        set_sighup_reload(false);
        on_signal(SIGHUP);
        assert!(shutdown_requested(), "SIGHUP should trigger shutdown when reload is disabled");
        reset();
    }

    #[cfg(unix)]
    #[test]
    fn front_signal_profile_routes_sighup_and_sigterm() {
        FRONT_SHUTDOWN.store(false, Ordering::SeqCst);
        FRONT_RELOAD.store(false, Ordering::SeqCst);
        FRONT_LAST_SIG.store(0, Ordering::SeqCst);
        on_front_signal(SIGHUP);
        assert!(take_front_reload_request());
        assert!(!take_front_reload_request());
        assert!(!front_shutdown_requested());
        on_front_signal(SIGTERM);
        assert!(front_shutdown_requested());
        assert_eq!(FRONT_LAST_SIG.load(Ordering::SeqCst), SIGTERM);
        FRONT_SHUTDOWN.store(false, Ordering::SeqCst);
        FRONT_RELOAD.store(false, Ordering::SeqCst);
        FRONT_LAST_SIG.store(0, Ordering::SeqCst);
    }
}
