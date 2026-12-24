//! `Append` of sorted children that keeps their order (`Merge Append`). PG: `nodeMergeAppend.c`, `binaryheap.c`.
//!
//! The next row of each child waits in a heap with the first one on top. Which of several equal rows comes first depends on
//! how the heap is kept, so this follows PostgreSQL's steps.
use std::cmp::Ordering;

use pgarbor_common::Result;
use pgarbor_plan::partprune::PruneTree;
use pgarbor_plan::plan::AppendNode;
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::runtime::{Executor, Row, RowPosition, RowSource};
use crate::sortutil::{compare_keys, eval_keys, SortKeyRt};

/// The next row of a child, with its keys.
struct Waiting {
    child: usize,
    keys: Vec<Datum>,
    row: Row,
}

struct MergeAppendOp {
    children: Vec<Box<dyn RowSource>>,
    keys: Vec<SortKeyRt>,
    /// Steps that leave out children whenever the scan starts.
    prune: Option<Box<PruneTree>>,
    heap: Vec<Waiting>,
    /// The child of the row returned last, which has not been asked for its next row. `None` before the first row.
    last: Option<usize>,
    started: bool,
}

impl MergeAppendOp {
    fn read(&mut self, ex: &mut Executor, child: usize) -> Result<Option<Waiting>> {
        let Some(row) = self.children[child].next(ex)? else { return Ok(None) };
        let keys = eval_keys(ex, &self.keys, &row)?;
        Ok(Some(Waiting { child, keys, row }))
    }

    /// Move the row at `at` down to its place.
    fn sift_down(&mut self, ex: &mut Executor, mut at: usize) -> Result<()> {
        loop {
            let left = 2 * at + 1;
            if left >= self.heap.len() {
                return Ok(());
            }
            let mut first = left;
            if left + 1 < self.heap.len() && compare_keys(ex, &self.keys, &self.heap[left].keys, &self.heap[left + 1].keys)? == Ordering::Greater {
                first = left + 1;
            }
            if compare_keys(ex, &self.keys, &self.heap[at].keys, &self.heap[first].keys)? != Ordering::Greater {
                return Ok(());
            }
            self.heap.swap(at, first);
            at = first;
        }
    }

    fn start(&mut self, ex: &mut Executor) -> Result<()> {
        let live = self.prune.as_ref().map(|tree| crate::part_prune::live_children(ex, tree)).transpose()?;
        for child in 0..self.children.len() {
            if live.as_ref().is_none_or(|live| live.contains(&child)) {
                let row = self.read(ex, child)?;
                self.heap.extend(row);
            }
        }
        for at in (0..self.heap.len() / 2).rev() {
            self.sift_down(ex, at)?;
        }
        self.started = true;
        Ok(())
    }
}

impl RowSource for MergeAppendOp {
    /// The final step of a partitionwise aggregation merges the groups of the parts itself.
    fn take_partial(&mut self, ex: &mut Executor) -> Result<Option<Vec<crate::node_agg::PartialGroups>>> {
        let mut parts = Vec::with_capacity(self.children.len());
        let live = self.prune.as_ref().map(|tree| crate::part_prune::live_children(ex, tree)).transpose()?;
        for (i, child) in self.children.iter_mut().enumerate() {
            if live.as_ref().is_some_and(|live| !live.contains(&i)) {
                continue;
            }
            let Some(of_child) = child.take_partial(ex)? else { return Ok(None) };
            parts.extend(of_child);
        }
        Ok(Some(parts))
    }

    /// All children stand on a row, so `WHERE CURRENT OF` does not look below (PG `search_plan_tree`). What the child of the
    /// current row locked counts all the same.
    fn positions(&self, out: &mut Vec<RowPosition>) {
        let mut below = Vec::new();
        match self.last {
            Some(child) => self.children[child].positions(&mut below),
            None => self.children.iter().for_each(|c| c.positions(&mut below)),
        }
        out.extend(below.into_iter().filter(|p| p.locked));
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.started {
            self.start(ex)?;
        } else if let Some(child) = self.last.take() {
            match self.read(ex, child)? {
                Some(row) => self.heap[0] = row,
                None => {
                    self.heap.swap_remove(0);
                }
            }
            self.sift_down(ex, 0)?;
        }
        let Some(first) = self.heap.first_mut() else { return Ok(None) };
        self.last = Some(first.child);
        Ok(Some(std::mem::take(&mut first.row)))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        for child in self.children.iter_mut() {
            child.rescan(ex, params)?;
        }
        self.heap.clear();
        self.last = None;
        self.started = false;
        Ok(())
    }

    fn set_tuple_bound(&mut self, ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        self.children.iter_mut().try_for_each(|child| child.set_tuple_bound(ex, bound))
    }
}

pub fn build_merge_append(n: &AppendNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let children = n.children.iter().map(|c| b.child(c)).collect::<Result<Vec<_>>>()?;
    let prune = n.prune.as_ref().filter(|p| p.any_steps(false)).cloned();
    let keys = n.merge.iter().map(SortKeyRt::from_spec).collect();
    Ok(Box::new(MergeAppendOp { children, keys, prune, heap: Vec::new(), last: None, started: false }))
}
