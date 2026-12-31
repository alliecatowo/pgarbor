//! Cursor motion (`FETCH` / `MOVE`) and active-portal execution for [`super::Portal`].
use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_common::{PgError, Result, SqlState};

use super::{with_portal, Direction, Place, Portal, Source, ALL};
use crate::context::{ExecContext, SessionKey};
use crate::runtime::Row;

/// Rows a MOVE reads at a time.
const MOVE_BATCH: usize = 1000;

/// One FETCH or MOVE.
struct Motion<'c, 'a> {
    cx: Option<&'c mut ExecContext<'a>>,
    scroll: bool,
    place: Place,
    source: Source,
}

impl Motion<'_, '_> {
    /// Read `count` rows in one direction, to `out` if somebody wants them.
    fn read(&mut self, forward: bool, count: i64, mut out: Option<&mut Vec<Row>>) -> Result<u64> {
        let mut left = (count != ALL).then_some(count.max(0) as u64);
        let mut read = 0;
        while left != Some(0) {
            let batch = if out.is_some() { left } else { Some(left.unwrap_or(u64::MAX).min(MOVE_BATCH as u64)) };
            let rows = self.source.read(self.cx.as_deref_mut(), forward, batch)?;
            let got = rows.len() as u64;
            read += got;
            if let Some(out) = &mut out {
                out.extend(rows);
            }
            if batch.is_none_or(|wanted| got < wanted) {
                break;
            }
            left = left.map(|n| n - got);
        }
        Ok(read)
    }

    /// PG `PortalRunSelect`.
    fn run_select(&mut self, forward: bool, count: i64, out: Option<&mut Vec<Row>>) -> Result<u64> {
        if !forward && !self.scroll {
            return Err(only_forward());
        }
        let at_limit = if forward { self.place.at_end } else { self.place.at_start };
        if at_limit || count <= 0 {
            return Ok(0);
        }
        let n = self.read(forward, count, out)?;
        let ended = count == ALL || n < count as u64;
        let place = &mut self.place;
        if forward {
            place.at_start &= n == 0;
            place.at_end = ended;
            place.pos += n;
        } else {
            if n > 0 && place.at_end {
                place.at_end = false;
                place.pos += 1;
            }
            place.at_start = ended;
            place.pos = if ended { 0 } else { place.pos.saturating_sub(n) };
        }
        Ok(n)
    }

    /// PG `DoPortalRewind`.
    fn rewind(&mut self) -> Result<()> {
        if self.place.at_start && !self.place.at_end {
            return Ok(());
        }
        if !self.scroll {
            return Err(only_forward());
        }
        self.source.rewind(self.cx.as_deref_mut())?;
        self.place = Place::START;
        Ok(())
    }

    /// PG `DoPortalRunFetch`: the rows go to `out` (FETCH), or nowhere (MOVE). Returns the processed count.
    fn run(&mut self, dir: Direction, count: i64, mut out: Option<&mut Vec<Row>>) -> Result<u64> {
        // A query that changes data runs all of its rows at its first motion, even one that fetches none (PG
        // `PORTAL_ONE_RETURNING` materializes before the fetch count is applied). The rows then start at the beginning.
        self.source.start(self.cx.as_deref_mut())?;
        let (mut forward, mut count) = match dir {
            Direction::Forward if count < 0 => (false, count.saturating_neg()),
            Direction::Forward => (true, count),
            Direction::Backward if count < 0 => (true, count.saturating_neg()),
            Direction::Backward => (false, count),
            Direction::Absolute if count > 0 => {
                let pos = i64::try_from(self.place.pos).unwrap_or(i64::MAX);
                if count - 1 <= pos / 2 {
                    self.rewind()?;
                    self.run_select(true, count - 1, None)?;
                } else {
                    let pos = pos + i64::from(self.place.at_end);
                    if count <= pos {
                        self.run_select(false, pos - count + 1, None)?;
                    } else {
                        self.run_select(true, count - pos - 1, None)?;
                    }
                }
                return self.run_select(true, 1, out);
            }
            Direction::Absolute if count < 0 => {
                self.run_select(true, ALL, None)?;
                if count < -1 {
                    self.run_select(false, -(count + 1), None)?;
                }
                return self.run_select(false, 1, out);
            }
            Direction::Absolute => {
                self.rewind()?;
                return Ok(0);
            }
            Direction::Relative if count > 0 => {
                self.run_select(true, count - 1, None)?;
                return self.run_select(true, 1, out);
            }
            Direction::Relative if count < 0 => {
                if count < -1 {
                    self.run_select(false, -(count + 1), None)?;
                }
                return self.run_select(false, 1, out);
            }
            Direction::Relative => (true, 0),
        };
        if count == 0 {
            let on_row = !self.place.at_start && !self.place.at_end;
            if out.is_none() {
                return Ok(u64::from(on_row));
            }
            // Back up one row, to fetch it again.
            if on_row {
                self.run_select(false, 1, None)?;
                (forward, count) = (true, 1);
            }
        }
        if !forward && count == ALL && out.is_none() {
            let passed = self.place.pos.saturating_sub(u64::from(!self.place.at_end));
            self.rewind()?;
            return Ok(passed);
        }
        self.run_select(forward, count, out.take())
    }
}

fn only_forward() -> PgError {
    PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, "cursor can only scan forward")
        .with_hint("Declare it with SCROLL option to enable backward scan.")
}

/// FETCH from cursor `name`, or MOVE it when the rows are not `wanted`. Returns the rows (none for MOVE) and the
/// processed count. A cursor whose query fails cannot be used any more, and neither can one while its query runs.
pub fn fetch(
    cx: &mut ExecContext,
    name: &str,
    dir: Direction,
    count: i64,
    wanted: bool,
) -> Result<(Vec<Row>, u64)> {
    let (session, txn_id) = (cx.se.services.session_key(), cx.txn.txn_id());
    run_motion(Some(cx), session, txn_id, name, dir, count, wanted)
}

/// [`fetch`] outside a statement, for a cursor whose rows have all been read ([`runs_query`]).
pub fn fetch_kept(session: SessionKey, txn_id: u64, name: &str, dir: Direction, count: i64, wanted: bool) -> Result<(Vec<Row>, u64)> {
    run_motion(None, session, txn_id, name, dir, count, wanted)
}

fn run_motion(
    cx: Option<&mut ExecContext>,
    session: SessionKey,
    txn_id: u64,
    name: &str,
    dir: Direction,
    count: i64,
    wanted: bool,
) -> Result<(Vec<Row>, u64)> {
    let (source, scroll, place, columns) =
        with_portal(session, txn_id, name, |p| Ok((Rc::clone(&p.source), p.scroll, p.place, p.columns.clone())))?;
    let taken = take_ready(&source, name)?;
    let was_kept_rows = matches!(&taken, Source::Rows { .. });
    if was_kept_rows
        && let Source::Rows { masked_for: Some((mat_role, mat_branch)), .. } = &taken {
            let matches = cx.as_deref().and_then(ExecContext::masking).is_some_and(|m| {
                &m.role == mat_role && &m.branch == mat_branch
            });
            if !matches {
                let op = if wanted { "fetch" } else { "move" };
                let message = format!(
                    "permission denied: cannot {op} cursor \"{name}\" materialized under masking role \"{mat_role}\""
                );
                source.replace(taken);
                return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, message));
            }
        }
    let saved_walk = match &taken {
        Source::Rows { walk, .. } => Some(*walk),
        _ => None,
    };
    let mut motion = Motion { cx, scroll, place, source: taken };
    let mut out = Vec::new();
    let processed = motion.run(dir, count, wanted.then_some(&mut out));
    let Motion { cx, place, source: mut taken, .. } = motion;
    let mask_res = if wanted && was_kept_rows && processed.is_ok() {
        if let Source::Rows { masked_for: None, .. } = &taken {
            if let Some(cx) = cx.as_deref() {
                if let Some(mask) = cx.masking().cloned() {
                    crate::execute::apply_result_masking(&mask, &columns, &mut out, cx)
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            }
        } else {
            Ok(())
        }
    } else {
        Ok(())
    };
    if mask_res.is_err()
        && let (Some(prev), Source::Rows { walk, .. }) = (saved_walk, &mut taken)
    {
        *walk = prev;
    }
    let under = match &taken {
        Source::Query(query) => query.stream.position(),
        _ => Vec::new(),
    };
    source.replace(if processed.is_ok() { taken } else { Source::Failed });
    let processed = processed?;
    mask_res?;
    with_portal(session, txn_id, name, |p: &mut Portal| {
        (p.place, p.under) = (place, under);
        Ok(())
    })?;
    Ok((out, processed))
}

/// Take the source of cursor `name` to run it, and leave it marked as running (PG `MarkPortalActive`).
pub(super) fn take_ready(source: &RefCell<Source>, name: &str) -> Result<Source> {
    let taken = source.replace(Source::Running);
    if matches!(taken, Source::Running | Source::Failed) {
        source.replace(taken);
        return Err(PgError::new(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("portal \"{name}\" cannot be run")));
    }
    Ok(taken)
}
