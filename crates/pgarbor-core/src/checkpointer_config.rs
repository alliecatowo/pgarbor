//! Live checkpointer and background writer tuning parameters (PG 18.7 GUCs).
//!
//! Covers `checkpoint_timeout`, `checkpoint_warning`, `checkpoint_completion_target`,
//! `wal_writer_delay`, `bgwriter_delay`, `max_wal_size`, and `min_wal_size`.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Callback invoked when the background checkpointer emits a server log message.
pub type CheckpointerLogSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Snapshot of PG 18.7 checkpointer / WAL-writer / bgwriter SIGHUP parameters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CheckpointerSettings {
    pub checkpoint_timeout_s: u64,
    pub checkpoint_warning_s: u64,
    pub checkpoint_completion_target: f64,
    pub wal_writer_delay_ms: u64,
    pub bgwriter_delay_ms: u64,
    pub max_wal_size_mb: u64,
    pub min_wal_size_mb: u64,
}

impl Default for CheckpointerSettings {
    fn default() -> Self {
        Self {
            checkpoint_timeout_s: 300,
            checkpoint_warning_s: 30,
            checkpoint_completion_target: 0.9,
            wal_writer_delay_ms: 200,
            bgwriter_delay_ms: 200,
            max_wal_size_mb: 1024,
            min_wal_size_mb: 80,
        }
    }
}

/// Lock-free atomic container shared between [`crate::Engine`] and its background checkpointer.
#[derive(Debug)]
pub struct AtomicCheckpointerConfig {
    checkpoint_timeout_s: AtomicU64,
    checkpoint_warning_s: AtomicU64,
    checkpoint_completion_target_bits: AtomicU64,
    wal_writer_delay_ms: AtomicU64,
    bgwriter_delay_ms: AtomicU64,
    max_wal_size_mb: AtomicU64,
    min_wal_size_mb: AtomicU64,
}

impl Default for AtomicCheckpointerConfig {
    fn default() -> Self {
        Self::new(CheckpointerSettings::default())
    }
}

impl AtomicCheckpointerConfig {
    /// Construct from an initial [`CheckpointerSettings`] snapshot.
    pub fn new(settings: CheckpointerSettings) -> Self {
        Self {
            checkpoint_timeout_s: AtomicU64::new(settings.checkpoint_timeout_s),
            checkpoint_warning_s: AtomicU64::new(settings.checkpoint_warning_s),
            checkpoint_completion_target_bits: AtomicU64::new(
                settings.checkpoint_completion_target.clamp(0.0, 1.0).to_bits(),
            ),
            wal_writer_delay_ms: AtomicU64::new(settings.wal_writer_delay_ms),
            bgwriter_delay_ms: AtomicU64::new(settings.bgwriter_delay_ms),
            max_wal_size_mb: AtomicU64::new(settings.max_wal_size_mb),
            min_wal_size_mb: AtomicU64::new(settings.min_wal_size_mb),
        }
    }

    /// Atomically store all checkpointer parameters (each field relaxed-safe after release fence).
    pub fn store(&self, settings: CheckpointerSettings) {
        self.checkpoint_timeout_s.store(settings.checkpoint_timeout_s, Ordering::Release);
        self.checkpoint_warning_s.store(settings.checkpoint_warning_s, Ordering::Release);
        self.checkpoint_completion_target_bits.store(
            settings.checkpoint_completion_target.clamp(0.0, 1.0).to_bits(),
            Ordering::Release,
        );
        self.wal_writer_delay_ms.store(settings.wal_writer_delay_ms, Ordering::Release);
        self.bgwriter_delay_ms.store(settings.bgwriter_delay_ms, Ordering::Release);
        self.max_wal_size_mb.store(settings.max_wal_size_mb, Ordering::Release);
        self.min_wal_size_mb.store(settings.min_wal_size_mb, Ordering::Release);
    }

    /// Read a snapshot of the current checkpointer parameters.
    pub fn load(&self) -> CheckpointerSettings {
        CheckpointerSettings {
            checkpoint_timeout_s: self.checkpoint_timeout_s.load(Ordering::Acquire),
            checkpoint_warning_s: self.checkpoint_warning_s.load(Ordering::Acquire),
            checkpoint_completion_target: f64::from_bits(
                self.checkpoint_completion_target_bits.load(Ordering::Acquire),
            ),
            wal_writer_delay_ms: self.wal_writer_delay_ms.load(Ordering::Acquire),
            bgwriter_delay_ms: self.bgwriter_delay_ms.load(Ordering::Acquire),
            max_wal_size_mb: self.max_wal_size_mb.load(Ordering::Acquire),
            min_wal_size_mb: self.min_wal_size_mb.load(Ordering::Acquire),
        }
    }

    /// Effective background checkpointer wakeup interval (`min(wal_writer_delay, bgwriter_delay)`
    /// clamped to `10..=10_000` ms).
    pub fn wakeup_interval(&self) -> Duration {
        let wal = self.wal_writer_delay_ms.load(Ordering::Acquire);
        let bg = self.bgwriter_delay_ms.load(Ordering::Acquire);
        Duration::from_millis(wal.min(bg).clamp(10, 10_000))
    }

    /// Effective maximum interval between timed checkpoints (`30..=86_400` s).
    pub fn checkpoint_timeout(&self) -> Duration {
        let secs = self.checkpoint_timeout_s.load(Ordering::Acquire).clamp(30, 86_400);
        Duration::from_secs(secs)
    }

    /// Effective `checkpoint_warning` threshold in seconds (`0` disables warnings).
    pub fn checkpoint_warning_secs(&self) -> u64 {
        self.checkpoint_warning_s.load(Ordering::Acquire)
    }
}

/// Format PG 18.7's frequent-checkpoint warning when `warning_secs > 0` and
/// `elapsed_secs < warning_secs`.
pub fn should_warn_frequent_checkpoint(elapsed_secs: u64, warning_secs: u64) -> Option<String> {
    if warning_secs == 0 || elapsed_secs >= warning_secs {
        return None;
    }
    let unit = if elapsed_secs == 1 { "second" } else { "seconds" };
    Some(format!(
        "LOG:  checkpoints are occurring too frequently ({elapsed_secs} {unit} apart)\n\
         HINT:  Consider increasing the configuration parameter \"max_wal_size\"."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_atomic_roundtrip() {
        let cfg = AtomicCheckpointerConfig::default();
        assert_eq!(cfg.load(), CheckpointerSettings::default());
        assert_eq!(cfg.wakeup_interval(), Duration::from_millis(200));
        assert_eq!(cfg.checkpoint_timeout(), Duration::from_secs(300));
        assert_eq!(cfg.checkpoint_warning_secs(), 30);

        let updated = CheckpointerSettings {
            checkpoint_timeout_s: 600,
            checkpoint_warning_s: 45,
            checkpoint_completion_target: 0.75,
            wal_writer_delay_ms: 50,
            bgwriter_delay_ms: 150,
            max_wal_size_mb: 2048,
            min_wal_size_mb: 160,
        };
        cfg.store(updated);
        assert_eq!(cfg.load(), updated);
        assert_eq!(cfg.wakeup_interval(), Duration::from_millis(50));
        assert_eq!(cfg.checkpoint_timeout(), Duration::from_secs(600));
        assert_eq!(cfg.checkpoint_warning_secs(), 45);
    }

    #[test]
    fn wakeup_interval_and_timeout_clamp() {
        let cfg = AtomicCheckpointerConfig::new(CheckpointerSettings {
            wal_writer_delay_ms: 1,
            bgwriter_delay_ms: 5,
            checkpoint_timeout_s: 5,
            ..Default::default()
        });
        assert_eq!(cfg.wakeup_interval(), Duration::from_millis(10));
        assert_eq!(cfg.checkpoint_timeout(), Duration::from_secs(30));

        cfg.store(CheckpointerSettings {
            wal_writer_delay_ms: 50_000,
            bgwriter_delay_ms: 20_000,
            checkpoint_timeout_s: 100_000,
            ..Default::default()
        });
        assert_eq!(cfg.wakeup_interval(), Duration::from_millis(10_000));
        assert_eq!(cfg.checkpoint_timeout(), Duration::from_secs(86_400));
    }

    #[test]
    fn frequent_checkpoint_warning_formatting_and_disable() {
        assert_eq!(should_warn_frequent_checkpoint(5, 0), None);
        assert_eq!(should_warn_frequent_checkpoint(30, 30), None);
        assert_eq!(should_warn_frequent_checkpoint(31, 30), None);
        let msg = should_warn_frequent_checkpoint(7, 30).expect("warning expected");
        assert_eq!(
            msg,
            "LOG:  checkpoints are occurring too frequently (7 seconds apart)\n\
             HINT:  Consider increasing the configuration parameter \"max_wal_size\"."
        );
        let one = should_warn_frequent_checkpoint(1, 30).expect("singular warning expected");
        assert_eq!(
            one,
            "LOG:  checkpoints are occurring too frequently (1 second apart)\n\
             HINT:  Consider increasing the configuration parameter \"max_wal_size\"."
        );
    }
}
