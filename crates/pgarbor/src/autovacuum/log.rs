//! What autovacuum writes to the server log (PG `do_autovacuum`, `log_autovacuum_min_duration`).
use pgarbor_common::relstats::RelStats;
use pgarbor_common::{PgError, SqlState};

use crate::database::Database;
use crate::types::StatementOutput;

/// The table a command worked on, and how long one has to take to be logged.
pub(super) struct Subject<'a> {
    /// `database.schema.table`.
    pub table: &'a str,
    /// Milliseconds; -1 logs none, 0 all.
    pub min_duration_ms: i64,
    pub wraparound: bool,
}

impl Subject<'_> {
    /// Log the vacuum and the analyze that were counted between `before` and `after`.
    pub fn done(&self, db: &Database, before: RelStats, after: RelStats, outputs: &[StatementOutput]) {
        if self.min_duration_ms < 0 {
            return;
        }
        for notice in outputs.iter().flat_map(|o| &o.notices) {
            if notice.sqlstate == SqlState::LOCK_NOT_AVAILABLE {
                db.server_log(&format!("LOG:  {}", notice.message));
            }
        }
        let vacuum = if self.wraparound {
            "automatic aggressive vacuum to prevent wraparound of table"
        } else {
            "automatic vacuum of table"
        };
        let done = [
            (vacuum, after.autovacuum_count - before.autovacuum_count, after.total_autovacuum_us - before.total_autovacuum_us),
            (
                "automatic analyze of table",
                after.autoanalyze_count - before.autoanalyze_count,
                after.total_autoanalyze_us - before.total_autoanalyze_us,
            ),
        ];
        for (action, count, elapsed_us) in done {
            if count > 0 && elapsed_us / 1000 >= self.min_duration_ms {
                let seconds = elapsed_us as f64 / 1e6;
                db.server_log(&format!("LOG:  {action} \"{}\"\n\tsystem usage: elapsed: {seconds:.2} s", self.table));
            }
        }
    }

    /// Every failure is logged, whatever `log_autovacuum_min_duration` says.
    pub fn failed(&self, db: &Database, vacuum: bool, error: &PgError) {
        let message = if error.sqlstate == SqlState::QUERY_CANCELED && error.message.ends_with("due to user request") {
            "canceling autovacuum task"
        } else {
            &error.message
        };
        let action = if vacuum { "vacuum" } else { "analyze" };
        let mut line = format!("ERROR:  {message}");
        if let Some(detail) = &error.detail {
            line.push_str(&format!("\nDETAIL:  {detail}"));
        }
        line.push_str("\nCONTEXT:  ");
        if let Some(context) = &error.context {
            line.push_str(&format!("{context}\n\t"));
        }
        line.push_str(&format!("automatic {action} of table \"{}\"", self.table));
        db.server_log(&line);
    }
}
