//! Shared hash table coordination for parallel `HashJoin` under a `Gather`, split from
//! `node_hashjoin.rs`.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};

use pgarbor_common::{PgError, Result};
use pgarbor_plan::explain_fmt::HashTableReport;

use crate::runtime::{Executor, Row};

/// Shared hash table built cooperatively by all participants of a `Gather` (PG `Parallel Hash`).
struct SharedHashState {
    table: HashMap<Vec<u8>, Vec<usize>>,
    rows: Vec<Row>,
    build_arrived: usize,
    built: Option<Arc<SharedBuilt>>,
    probe_arrived: usize,
    aborted: bool,
}

pub(super) struct SharedBuilt {
    pub(super) table: HashMap<Vec<u8>, Vec<usize>>,
    pub(super) rows: Vec<Row>,
    pub(super) matched: Vec<AtomicBool>,
    pub(super) report: Option<HashTableReport>,
}

/// Coordinator for one parallel `HashJoin` node under a `Gather`.
pub(crate) struct SharedHashTable {
    participants: usize,
    state: Mutex<SharedHashState>,
    cond: Condvar,
}

fn hash_worker_failed() -> PgError {
    PgError::internal("a parallel worker failed during a hash join")
}

impl SharedHashTable {
    pub(crate) fn new(participants: usize) -> SharedHashTable {
        SharedHashTable {
            participants: participants.max(1),
            state: Mutex::new(SharedHashState {
                table: HashMap::new(),
                rows: Vec::new(),
                build_arrived: 0,
                built: None,
                probe_arrived: 0,
                aborted: false,
            }),
            cond: Condvar::new(),
        }
    }

    pub(super) fn participants(&self) -> usize {
        self.participants
    }

    /// Wake any participant waiting at the build or probe barrier so errors never deadlock.
    pub(crate) fn abort(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.aborted = true;
            self.cond.notify_all();
        }
    }

    pub(super) fn build_and_sync(
        &self,
        ex: &mut Executor,
        local_rows: Vec<(Row, Option<Vec<u8>>)>,
        need_tail: bool,
        measure: impl FnOnce(&mut Executor, &[Row]) -> Result<Option<HashTableReport>>,
    ) -> Result<Arc<SharedBuilt>> {
        let finalized = {
            let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            for (row, key) in local_rows {
                match key {
                    Some(key) => {
                        let idx = state.rows.len();
                        state.rows.push(row);
                        state.table.entry(key).or_default().push(idx);
                    }
                    None if need_tail => state.rows.push(row),
                    None => {}
                }
            }
            state.build_arrived += 1;
            if state.build_arrived == self.participants {
                Some((std::mem::take(&mut state.table), std::mem::take(&mut state.rows)))
            } else {
                None
            }
        };
        if let Some((table, rows)) = finalized {
            let report = match measure(ex, &rows) {
                Ok(report) => report,
                Err(err) => {
                    self.abort();
                    return Err(err);
                }
            };
            let matched = std::iter::repeat_with(|| AtomicBool::new(false)).take(rows.len()).collect();
            let built = Arc::new(SharedBuilt { table, rows, matched, report });
            let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            state.built = Some(Arc::clone(&built));
            self.cond.notify_all();
            return Ok(built);
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
            loop {
                if state.aborted {
                    ex.check_interrupts()?;
                    return Err(hash_worker_failed());
                }
                if let Some(built) = &state.built {
                    return Ok(Arc::clone(built));
                }
                state = self.cond.wait(state).map_err(|_| hash_worker_failed())?;
            }
        }
        #[cfg(target_family = "wasm")]
        {
            let state = self.state.lock().map_err(|_| hash_worker_failed())?;
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            if let Some(built) = &state.built {
                return Ok(Arc::clone(built));
            }
            Err(hash_worker_failed())
        }
    }

    /// Wait until every participant has finished probing; returns `true` for exactly one
    /// participant (the last to arrive), which emits the unmatched inner rows.
    pub(super) fn finish_probe(&self, ex: &Executor) -> Result<bool> {
        let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
        if state.aborted {
            ex.check_interrupts()?;
            return Err(hash_worker_failed());
        }
        state.probe_arrived += 1;
        if state.probe_arrived == self.participants {
            self.cond.notify_all();
            return Ok(true);
        }
        #[cfg(not(target_family = "wasm"))]
        loop {
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            if state.probe_arrived == self.participants {
                return Ok(false);
            }
            state = self.cond.wait(state).map_err(|_| hash_worker_failed())?;
        }
        #[cfg(target_family = "wasm")]
        {
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            if state.probe_arrived == self.participants {
                return Ok(false);
            }
            Err(hash_worker_failed())
        }
    }
}

/// Ensures an early drop (e.g. error or unwind) aborts any sibling waiting at a barrier.
pub(super) struct SharedHandle {
    pub(super) table: Arc<SharedHashTable>,
    pub(super) build_done: bool,
    pub(super) probe_done: bool,
}

impl Drop for SharedHandle {
    fn drop(&mut self) {
        if !self.build_done || !self.probe_done {
            self.table.abort();
        }
    }
}
