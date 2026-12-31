//! Optional synchronous in-engine `pg_cron` job runner.
//!
//! Reads active jobs from `cron.job`, evaluates their 5-field cron schedule (or `N seconds`
//! interval) using [`pgarbor_types::contrib::supabase::parse_cron_schedule`], executes due
//! commands through an ordinary SQL session, and records status in `cron.job_run_details`.
//!
//! Background thread support is enabled only on non-`wasm32` targets; [`run_due_jobs`] is
//! available everywhere for deterministic testing.

#[cfg(not(target_arch = "wasm32"))]
use pgarbor_common::time::{SystemTime, UNIX_EPOCH};
#[cfg(not(target_arch = "wasm32"))]
use pgarbor_common::PgError;
use pgarbor_common::{Result, SqlState};
use pgarbor_types::contrib::supabase::parse_cron_schedule;
use pgarbor_types::Datum;

use crate::database::Database;
use crate::types::{SessionOptions, StatementResult};

#[derive(Debug)]
struct ScheduledJob {
    jobid: i64,
    schedule: String,
    command: String,
    database: String,
    username: String,
}

fn quote_literal(s: &str) -> String {
    let escaped = s.replace('\'', "''");
    format!("'{escaped}'")
}

fn datum_i64(d: &Datum) -> Option<i64> {
    match d {
        Datum::Int8(n) => Some(*n),
        Datum::Int4(n) => Some(i64::from(*n)),
        _ => None,
    }
}

fn datum_text(d: &Datum) -> Option<String> {
    d.as_str().map(str::to_owned)
}

/// Evaluate all active `cron.job` entries against `now_unix_secs`, execute due jobs, and record
/// each run in `cron.job_run_details`. Returns the number of jobs executed.
///
/// If the `pg_cron` extension is not installed on `branch`, returns `Ok(0)`.
pub fn run_due_jobs(db: &Database, branch: &str, now_unix_secs: i64) -> Result<usize> {
    let mut ctrl = db.session(branch, SessionOptions::default())?;
    let probe = ctrl.simple_query(
        "SELECT jobid, schedule, command, database, username FROM cron.job WHERE active = true ORDER BY jobid",
    );
    let results = match probe {
        Ok(r) => r,
        Err(e) if e.sqlstate == SqlState::UNDEFINED_TABLE || e.sqlstate == SqlState::INVALID_SCHEMA_NAME => {
            return Ok(0);
        }
        Err(e) => return Err(e),
    };
    let mut jobs = Vec::new();
    for res in results {
        let StatementResult::Rows { rows, .. } = res.result else {
            continue;
        };
        for row in rows {
            if row.len() >= 5
                && let (Some(jobid), Some(schedule), Some(command), Some(database), Some(username)) = (
                    datum_i64(&row[0]),
                    datum_text(&row[1]),
                    datum_text(&row[2]),
                    datum_text(&row[3]),
                    datum_text(&row[4]),
                )
            {
                jobs.push(ScheduledJob { jobid, schedule, command, database, username });
            }
        }
    }

    let mut executed = 0usize;
    for job in jobs {
        let Ok(parsed) = parse_cron_schedule(&job.schedule) else {
            continue;
        };
        if !parsed.matches_unix(now_unix_secs) {
            continue;
        }
        let mut runner_opts = SessionOptions::default();
        if !job.database.is_empty() {
            runner_opts.database = job.database.clone();
        }
        if !job.username.is_empty() {
            runner_opts.user = job.username.clone();
        }
        let (status, message) = match db.session(branch, runner_opts) {
            Ok(mut session) => match session.simple_query(&job.command) {
                Ok(out) => {
                    let tag = out
                        .last()
                        .map(|r| r.result.tag().to_owned())
                        .unwrap_or_else(|| "OK".to_owned());
                    ("succeeded", tag)
                }
                Err(err) => ("failed", err.message.clone()),
            },
            Err(err) => ("failed", err.message.clone()),
        };
        let insert_sql = format!(
            "INSERT INTO cron.job_run_details (jobid, database, username, command, status, return_message, start_time, end_time) \
             VALUES ({}, {}, {}, {}, {}, {}, now(), now())",
            job.jobid,
            quote_literal(&job.database),
            quote_literal(&job.username),
            quote_literal(&job.command),
            quote_literal(status),
            quote_literal(&message),
        );
        let _ = ctrl.simple_query(&insert_sql);
        executed += 1;
    }
    Ok(executed)
}

/// Optional background `pg_cron` scheduler thread (non-`wasm32`).
#[cfg(not(target_arch = "wasm32"))]
pub struct CronScheduler {
    stop: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl CronScheduler {
    /// Spawn a synchronous background thread that polls `cron.job` every `poll_interval`.
    pub fn start(db: Database, branch: impl Into<String>, poll_interval: std::time::Duration) -> Result<Self> {
        let branch = branch.into();
        let stop = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let stop_bg = std::sync::Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("pgarbor-cron".into())
            .spawn(move || {
                let mut last_bucket: Option<i64> = None;
                loop {
                    let now_secs = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    if last_bucket != Some(now_secs) {
                        last_bucket = Some(now_secs);
                        let _ = run_due_jobs(&db, &branch, now_secs);
                    }
                    let (mu, cv) = &*stop_bg;
                    let guard = mu.lock().unwrap_or_else(|e| e.into_inner());
                    if *guard {
                        break;
                    }
                    let (guard, _) = cv
                        .wait_timeout(guard, poll_interval)
                        .unwrap_or_else(|e| e.into_inner());
                    if *guard {
                        break;
                    }
                }
            })
            .map_err(|e| PgError::new(SqlState::INTERNAL_ERROR, format!("failed to spawn pg_cron thread: {e}")))?;
        Ok(Self { stop, thread: std::sync::Mutex::new(Some(handle)) })
    }

    /// Stop the background scheduler thread and wait for it to exit.
    pub fn stop(&self) {
        let (mu, cv) = &*self.stop;
        {
            let mut stopped = mu.lock().unwrap_or_else(|e| e.into_inner());
            if *stopped {
                return;
            }
            *stopped = true;
        }
        cv.notify_all();
        let handle = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for CronScheduler {
    fn drop(&mut self) {
        self.stop();
    }
}
