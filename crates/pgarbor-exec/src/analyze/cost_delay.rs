//! Cost-based VACUUM delay accounting (PG 18.7 `commands/vacuum.c` `vacuum_delay_point`).
use pgarbor_common::Result;

use crate::context::GucAccess;

/// Parsed PG 18.7 `vacuum_cost_*` policy parameters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct VacuumCostPolicy {
    pub delay_ms: f64,
    pub limit: i64,
    pub page_hit: i64,
    pub page_miss: i64,
    pub page_dirty: i64,
}

impl Default for VacuumCostPolicy {
    fn default() -> Self {
        Self {
            delay_ms: 0.0,
            limit: 200,
            page_hit: 1,
            page_miss: 2,
            page_dirty: 20,
        }
    }
}

/// Parse `vacuum_cost_delay` from raw or `SHOW`-formatted text into milliseconds, clamped to
/// `0.0..=100.0`. Non-finite, negative, or unparseable values yield `0.0`.
fn parse_delay_ms(raw: &str) -> f64 {
    let trimmed = raw.trim().to_ascii_lowercase();
    let (num_str, scale) = if let Some(s) = trimmed.strip_suffix("min") {
        (s, 60_000.0)
    } else if let Some(s) = trimmed.strip_suffix("ms") {
        (s, 1.0)
    } else if let Some(s) = trimmed.strip_suffix("us") {
        (s, 1.0 / 1000.0)
    } else if let Some(s) = trimmed.strip_suffix('s') {
        (s, 1000.0)
    } else {
        (trimmed.as_str(), 1.0)
    };
    let Ok(val) = num_str.trim().parse::<f64>() else {
        return 0.0;
    };
    if !val.is_finite() || val <= 0.0 {
        return 0.0;
    }
    let ms = val * scale;
    if ms.is_finite() {
        ms.min(100.0)
    } else {
        100.0
    }
}

fn parse_clamped_i64(guc: &dyn GucAccess, name: &str, default: i64, min: i64, max: i64) -> i64 {
    guc.get(name)
        .and_then(|s| s.trim().parse::<i128>().ok())
        .map_or(default, |v| v.clamp(i128::from(min), i128::from(max)) as i64)
}

impl VacuumCostPolicy {
    pub fn from_guc(guc: &dyn GucAccess) -> Self {
        let delay_ms = guc
            .get("vacuum_cost_delay")
            .map_or(0.0, |s| parse_delay_ms(&s));
        if delay_ms <= 0.0 {
            return Self::default();
        }
        let limit = parse_clamped_i64(guc, "vacuum_cost_limit", 200, 1, 10_000);
        let page_hit = parse_clamped_i64(guc, "vacuum_cost_page_hit", 1, 0, 10_000);
        let page_miss = parse_clamped_i64(guc, "vacuum_cost_page_miss", 2, 0, 10_000);
        let page_dirty = parse_clamped_i64(guc, "vacuum_cost_page_dirty", 20, 0, 10_000);
        Self {
            delay_ms,
            limit,
            page_hit,
            page_miss,
            page_dirty,
        }
    }

    pub fn is_active(&self) -> bool {
        self.delay_ms > 0.0
    }
}

/// Per-operation cost accumulator and interruptible delay controller.
#[derive(Clone, Debug)]
pub(super) struct VacuumCostBalance {
    policy: VacuumCostPolicy,
    balance: i64,
    #[cfg(test)]
    total_delay_ms: f64,
    #[cfg(test)]
    sleep_count: u64,
}

impl VacuumCostBalance {
    pub fn new(policy: VacuumCostPolicy) -> Self {
        Self {
            policy,
            balance: 0,
            #[cfg(test)]
            total_delay_ms: 0.0,
            #[cfg(test)]
            sleep_count: 0,
        }
    }

    pub fn is_active(&self) -> bool {
        self.policy.is_active()
    }

    fn charge(&mut self, unit_cost: i64, pages: u64) {
        let count = i64::try_from(pages).unwrap_or(i64::MAX);
        self.balance = self.balance.saturating_add(count.saturating_mul(unit_cost));
    }

    pub fn charge_hit(&mut self, pages: u64) {
        self.charge(self.policy.page_hit, pages);
    }

    #[cfg(test)]
    pub fn charge_miss(&mut self, pages: u64) {
        self.charge(self.policy.page_miss, pages);
    }

    pub fn charge_dirty(&mut self, pages: u64) {
        self.charge(self.policy.page_dirty, pages);
    }

    #[cfg(test)]
    pub fn total_delay_ms(&self) -> f64 {
        self.total_delay_ms
    }

    #[cfg(test)]
    pub fn sleep_count(&self) -> u64 {
        self.sleep_count
    }

    /// Apply PG 18.7 `vacuum_delay_point` (`commands/vacuum.c:2362-2382`).
    ///
    /// Returns immediately with zero syscalls when cost delay is inactive or balance is below
    /// `limit`. On non-`wasm32` targets, sleeps in interruptible slices of at most 50ms.
    pub fn delay_point(&mut self, mut check_interrupts: impl FnMut() -> Result<()>) -> Result<()> {
        if !self.policy.is_active() || self.balance < self.policy.limit {
            return Ok(());
        }
        #[cfg(any(not(target_arch = "wasm32"), test))]
        let msec = {
            let limit = self.policy.limit.max(1) as f64;
            (self.policy.delay_ms * (self.balance as f64) / limit)
                .min(self.policy.delay_ms * 4.0)
        };
        self.balance = 0;

        #[cfg(not(target_arch = "wasm32"))]
        {
            const MAX_SLICE: std::time::Duration = std::time::Duration::from_millis(50);
            let nanos = (msec * 1_000_000.0).round();
            if nanos.is_finite() && nanos > 0.0 {
                let mut remaining = std::time::Duration::from_nanos(nanos.min(u64::MAX as f64) as u64);
                while !remaining.is_zero() {
                    check_interrupts()?;
                    let slice = remaining.min(MAX_SLICE);
                    std::thread::sleep(slice);
                    check_interrupts()?;
                    remaining = remaining.saturating_sub(slice);
                }
                #[cfg(test)]
                {
                    self.total_delay_ms += msec;
                    self.sleep_count = self.sleep_count.saturating_add(1);
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            check_interrupts()?;
            #[cfg(test)]
            {
                self.total_delay_ms += msec;
                self.sleep_count = self.sleep_count.saturating_add(1);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::NoGuc;
    use pgarbor_catalog::session::SettingRow;
    use pgarbor_common::{PgError, SqlState};

    struct TestGuc(&'static [(&'static str, &'static str)]);

    impl GucAccess for TestGuc {
        fn get(&self, name: &str) -> Option<String> {
            self.0
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| (*v).to_string())
        }
        fn set(&self, name: &str, value: &str, is_local: bool) -> Result<String> {
            NoGuc.set(name, value, is_local)
        }
        fn check_setting(&self, name: &str, value: &str) -> Result<()> {
            NoGuc.check_setting(name, value)
        }
        fn check_reset(&self, name: &str) -> Result<()> {
            NoGuc.check_reset(name)
        }
        fn check_parameter_name(&self, name: &str) -> Result<()> {
            NoGuc.check_parameter_name(name)
        }
        fn settings(&self) -> Result<Vec<SettingRow>> {
            NoGuc.settings()
        }
    }

    #[test]
    fn policy_defaults_and_unit_parsing() {
        let def = VacuumCostPolicy::from_guc(&NoGuc);
        assert_eq!(def, VacuumCostPolicy::default());
        assert!(!def.is_active());

        assert_eq!(parse_delay_ms("0"), 0.0);
        assert_eq!(parse_delay_ms("0ms"), 0.0);
        assert_eq!(parse_delay_ms("500us"), 0.5);
        assert_eq!(parse_delay_ms("2.5ms"), 2.5);
        assert_eq!(parse_delay_ms("2.5 ms"), 2.5);
        assert_eq!(parse_delay_ms("0.05s"), 50.0);
        assert_eq!(parse_delay_ms("1s"), 100.0);
        assert_eq!(parse_delay_ms("0.001min"), 60.0);
        assert_eq!(parse_delay_ms("1min"), 100.0);
        assert_eq!(parse_delay_ms("-5ms"), 0.0);
        assert_eq!(parse_delay_ms("NaN"), 0.0);
        assert_eq!(parse_delay_ms("inf"), 0.0);
        assert_eq!(parse_delay_ms("bogus"), 0.0);

        let custom = TestGuc(&[
            ("vacuum_cost_delay", "10ms"),
            ("vacuum_cost_limit", "0"),
            ("vacuum_cost_page_hit", "-3"),
            ("vacuum_cost_page_miss", "25000"),
            ("vacuum_cost_page_dirty", "42"),
        ]);
        let p = VacuumCostPolicy::from_guc(&custom);
        assert!(p.is_active());
        assert_eq!(p.delay_ms, 10.0);
        assert_eq!(p.limit, 1);
        assert_eq!(p.page_hit, 0);
        assert_eq!(p.page_miss, 10_000);
        assert_eq!(p.page_dirty, 42);
    }

    #[test]
    fn fast_path_skips_when_inactive_or_below_limit() {
        let mut inactive = VacuumCostBalance::new(VacuumCostPolicy::default());
        inactive.charge_dirty(1000);
        let mut calls = 0u32;
        inactive
            .delay_point(|| {
                calls += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(calls, 0);
        assert_eq!(inactive.sleep_count(), 0);
        assert_eq!(inactive.total_delay_ms(), 0.0);

        let active_policy = VacuumCostPolicy {
            delay_ms: 1.0,
            limit: 100,
            page_hit: 1,
            page_miss: 2,
            page_dirty: 20,
        };
        let mut active = VacuumCostBalance::new(active_policy);
        active.charge_hit(50);
        active.charge_miss(20);
        active.charge_dirty(0);
        assert_eq!(active.balance, 90);
        active
            .delay_point(|| {
                calls += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(calls, 0);
        assert_eq!(active.sleep_count(), 0);
    }

    #[test]
    fn delay_point_caps_at_four_times_delay_and_resets_balance() {
        let policy = VacuumCostPolicy {
            delay_ms: 0.5,
            limit: 10,
            page_hit: 1,
            page_miss: 2,
            page_dirty: 20,
        };
        let mut bal = VacuumCostBalance::new(policy);
        bal.charge_dirty(10); // balance = 200 (20x limit) -> capped at 4 * 0.5 = 2.0ms
        let mut checks = 0u32;
        bal.delay_point(|| {
            checks += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(bal.balance, 0);
        assert_eq!(bal.sleep_count(), 1);
        assert!((bal.total_delay_ms() - 2.0).abs() < 1e-9);
        assert!(checks >= 1);

        // Charge exactly 1.5x limit -> 0.5 * 1.5 = 0.75ms
        bal.charge_hit(15);
        bal.delay_point(|| Ok(())).unwrap();
        assert_eq!(bal.balance, 0);
        assert_eq!(bal.sleep_count(), 2);
        assert!((bal.total_delay_ms() - 2.75).abs() < 1e-9);
    }

    #[test]
    fn saturating_charge_and_interrupt_propagation() {
        let policy = VacuumCostPolicy {
            delay_ms: 1.0,
            limit: 10,
            page_hit: 1,
            page_miss: 2,
            page_dirty: 10_000,
        };
        let mut bal = VacuumCostBalance::new(policy);
        bal.charge_dirty(u64::MAX);
        assert_eq!(bal.balance, i64::MAX);

        let err = bal
            .delay_point(|| Err(PgError::new(SqlState::QUERY_CANCELED, "canceled")))
            .unwrap_err();
        assert_eq!(err.sqlstate, SqlState::QUERY_CANCELED);
        assert_eq!(bal.sleep_count(), 0);
    }
}
