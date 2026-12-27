//! `pgarbor history <branch>`: show recorded commit timestamps (with zone) and LSNs.
use pgarbor_branches::options::{AtTarget, BranchRef};
use serde::Serialize;

use crate::cli::DbFlag;
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::table::{self, Table};
use crate::{open, paths};

#[derive(Debug, Clone, Serialize)]
pub struct HistoryRow {
    pub commit_seq: u64,
    pub lsn: String,
    pub time: String,
    pub time_unix_us: i64,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HistoryReport {
    pub branch: String,
    pub oldest_time: Option<String>,
    pub oldest_lsn: Option<String>,
    pub entries: Vec<HistoryRow>,
}

pub fn run(ctx: &mut Ctx, branch: &str, db_flag: &DbFlag) -> CliResult<Exit> {
    let path = paths::resolve_db(None, db_flag.db.as_deref())?;
    let db = open::open_database(&path, &open::OpenSpec::read_only())?;
    let res = db.engine().branches().history_points(&BranchRef::name(branch)).map_err(CliError::from);
    let _ = db.close();
    let points = res?;

    let entries: Vec<HistoryRow> = points
        .iter()
        .map(|p| HistoryRow {
            commit_seq: p.commit_seq.0,
            lsn: AtTarget::format_lsn(p.lsn),
            time: AtTarget::format_timestamp_utc(p.time_unix_us),
            time_unix_us: p.time_unix_us,
            kind: p.kind.clone(),
        })
        .collect();
    let oldest_time = entries.first().map(|e| e.time.clone());
    let oldest_lsn = entries.first().map(|e| e.lsn.clone());
    let report = HistoryReport {
        branch: branch.to_string(),
        oldest_time,
        oldest_lsn,
        entries,
    };

    if ctx.json {
        ctx.emit_json(&report)?;
    } else if report.entries.is_empty() {
        ctx.out_line(&format!("no recorded history for branch \"{branch}\""));
    } else {
        let rows = report
            .entries
            .iter()
            .map(|e| vec![Some(e.time.clone()), Some(e.lsn.clone()), Some(e.commit_seq.to_string()), Some(e.kind.clone())])
            .collect();
        let rendered = table::render_aligned(
            &Table {
                headers: vec!["TIME".into(), "LSN".into(), "SEQ".into(), "KIND".into()],
                rows,
                right_align: vec![false, false, true, false],
            },
            false,
        )?;
        if !rendered.is_empty() {
            ctx.out_line(&rendered);
        }
        if let (Some(t), Some(l)) = (&report.oldest_time, &report.oldest_lsn) {
            ctx.info(&format!("oldest recorded: {t} (LSN {l})"));
        }
    }
    Ok(Exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_row_formats_lsn_and_zone() {
        let row = HistoryRow {
            commit_seq: 42,
            lsn: AtTarget::format_lsn(42 * 4096),
            time: AtTarget::format_timestamp_utc(1_700_000_000_000_000),
            time_unix_us: 1_700_000_000_000_000,
            kind: "head".to_string(),
        };
        assert_eq!(row.lsn, "0/2A000");
        assert!(row.time.ends_with("+00"));
    }
}
