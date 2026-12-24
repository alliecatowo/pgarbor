//! Which tables need work (PG `relation_needs_vacanalyze`).
use pgarbor_common::relstats::RelStats;

/// The server's thresholds, which a table's options of the same names override.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Thresholds {
    pub vacuum_threshold: f64,
    pub vacuum_max_threshold: f64,
    pub vacuum_scale_factor: f64,
    /// -1 turns vacuums for insertions off.
    pub insert_threshold: f64,
    pub insert_scale_factor: f64,
    pub analyze_threshold: f64,
    pub analyze_scale_factor: f64,
    pub freeze_max_age: u64,
}

/// What the catalog records of a table.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Size {
    /// -1 = never counted.
    pub tuples: f64,
    pub pages: i32,
    pub all_frozen: i32,
    /// `age(relfrozenxid)`.
    pub xid_age: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Work {
    pub vacuum: bool,
    pub analyze: bool,
    /// The table is so old that it is vacuumed whatever else is set, and waits for its lock.
    pub wraparound: bool,
}

fn option<'a>(options: &'a [String], name: &str) -> Option<&'a str> {
    options.iter().find_map(|o| o.strip_prefix(name)?.strip_prefix('='))
}

/// `enabled`: the server's `autovacuum` and `track_counts` are both on.
pub(super) fn needs(server: &Thresholds, enabled: bool, options: &[String], size: Size, counts: &RelStats) -> Work {
    // Stored values were validated when they were set; -1 means the server's, except where it is a
    // value of its own.
    let own = |name: &str, or: f64, lowest: f64| {
        option(options, name).and_then(|v| v.parse::<f64>().ok()).filter(|v| *v >= lowest).unwrap_or(or)
    };
    let freeze_max_age = option(options, "autovacuum_freeze_max_age")
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(server.freeze_max_age, |v| v.min(server.freeze_max_age));
    let wraparound = size.xid_age > freeze_max_age;
    let on = enabled
        && !option(options, "autovacuum_enabled")
            .is_some_and(|v| matches!(crate::guc_value::parse_bool(v), Ok(Some(false))));
    if !on {
        return Work { vacuum: wraparound, analyze: false, wraparound };
    }
    let tuples = size.tuples.max(0.0);
    let mut vacuum_limit = own("autovacuum_vacuum_threshold", server.vacuum_threshold, 0.0)
        + own("autovacuum_vacuum_scale_factor", server.vacuum_scale_factor, 0.0) * tuples;
    let max = own("autovacuum_vacuum_max_threshold", server.vacuum_max_threshold, -1.0);
    if max >= 0.0 && vacuum_limit > max {
        vacuum_limit = max;
    }
    let mut unfrozen = 1.0;
    if size.pages > 0 && size.all_frozen > 0 {
        unfrozen -= f64::from(size.all_frozen.min(size.pages)) / f64::from(size.pages);
    }
    let insert_base = own("autovacuum_vacuum_insert_threshold", server.insert_threshold, -1.0);
    let insert_limit = insert_base
        + own("autovacuum_vacuum_insert_scale_factor", server.insert_scale_factor, 0.0) * tuples * unfrozen;
    let analyze_limit = own("autovacuum_analyze_threshold", server.analyze_threshold, 0.0)
        + own("autovacuum_analyze_scale_factor", server.analyze_scale_factor, 0.0) * tuples;
    Work {
        vacuum: wraparound
            || counts.dead_tuples as f64 > vacuum_limit
            || (insert_base >= 0.0 && counts.ins_since_vacuum as f64 > insert_limit),
        analyze: counts.mod_since_analyze as f64 > analyze_limit,
        wraparound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PostgreSQL 18's defaults.
    fn server() -> Thresholds {
        Thresholds {
            vacuum_threshold: 50.0,
            vacuum_max_threshold: 100_000_000.0,
            vacuum_scale_factor: 0.2,
            insert_threshold: 1000.0,
            insert_scale_factor: 0.2,
            analyze_threshold: 50.0,
            analyze_scale_factor: 0.1,
            freeze_max_age: 200_000_000,
        }
    }

    fn counts(dead: i64, modified: i64, inserted: i64) -> RelStats {
        RelStats { dead_tuples: dead, mod_since_analyze: modified, ins_since_vacuum: inserted, ..RelStats::default() }
    }

    fn work(options: &[&str], tuples: f64, c: RelStats) -> (bool, bool) {
        let options: Vec<String> = options.iter().map(|o| o.to_string()).collect();
        let w = needs(&server(), true, &options, Size { tuples, ..Size::default() }, &c);
        (w.vacuum, w.analyze)
    }

    #[test]
    fn thresholds_are_exceeded_not_reached() {
        assert_eq!(work(&[], -1.0, counts(50, 50, 1000)), (false, false));
        assert_eq!(work(&[], -1.0, counts(51, 51, 0)), (true, true));
        assert_eq!(work(&[], -1.0, counts(0, 0, 1001)), (true, false));
        // 50 + 0.2 * 1000 and 50 + 0.1 * 1000.
        assert_eq!(work(&[], 1000.0, counts(250, 150, 0)), (false, false));
        assert_eq!(work(&[], 1000.0, counts(251, 151, 0)), (true, true));
    }

    #[test]
    fn table_options_override_the_server() {
        let off = ["autovacuum_enabled=off"];
        assert_eq!(work(&off, -1.0, counts(1000, 1000, 5000)), (false, false));
        let low = ["autovacuum_vacuum_threshold=0", "autovacuum_analyze_threshold=0", "autovacuum_vacuum_insert_threshold=-1"];
        assert_eq!(work(&low, 0.0, counts(1, 1, 5000)), (true, true));
        assert_eq!(work(&["autovacuum_vacuum_max_threshold=10"], 1000.0, counts(11, 0, 0)), (true, false));
    }

    #[test]
    fn an_old_table_is_vacuumed_even_when_autovacuum_is_off() {
        let size = Size { xid_age: 200_000_001, ..Size::default() };
        let w = needs(&server(), false, &["autovacuum_enabled=false".to_string()], size, &counts(0, 500, 0));
        assert_eq!(w, Work { vacuum: true, analyze: false, wraparound: true });
    }
}
