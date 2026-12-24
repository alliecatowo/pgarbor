//! Grouping sets as rollups (`AggregateNode::rollups`, PG `nodeAgg.c` sorted and mixed strategies). All rows are read
//! once: hashed sets fill their tables, and the first sorted rollup is grouped as the rows come. Each further sorted rollup
//! sorts the kept rows again. The hashed groups are returned last.

use std::ops::Range;

use super::*;

/// The groups of one sorted rollup that are still open, one for each of its sets, longest set first.
struct Stream {
    sets: Range<usize>,
    open: Vec<Option<Group>>,
    last: Vec<Datum>,
}

impl Stream {
    fn new(sets: Range<usize>) -> Self {
        let open = sets.clone().map(|_| None).collect();
        Self { sets, open, last: Vec::new() }
    }
}

impl AggregateOp {
    /// Return the groups of the sets that a row with the keys `kv` does not belong to; all of them without one.
    fn close(&mut self, ex: &mut Executor, stream: &mut Stream, kv: Option<&[Datum]>) -> Result<()> {
        let Some(longest) = self.sets.get(stream.sets.start) else { return Ok(()) };
        // How many leading keys of the rollup stay the same.
        let mut same = 0;
        if let Some(kv) = kv {
            for &m in &longest.members {
                let (Some(&(ty, collation)), Some(last), Some(next)) = (self.key_types.get(m), stream.last.get(m), kv.get(m)) else {
                    break;
                };
                if !with_collation(&ex.se().env, collation, |env| compare::not_distinct(env, ty, last, next))? {
                    break;
                }
                same += 1;
            }
        }
        for (si, open) in stream.sets.clone().zip(&mut stream.open) {
            if kv.is_some() && self.sets[si].members.len() <= same {
                continue;
            }
            let Some(mut group) = open.take() else { continue };
            match emit_group(ex, &self.calls, &self.sets[si], self.grouping, &mut group, &self.having)? {
                Some(out) => self.queue.push_back(out),
                None => self.removed += 1,
            }
        }
        Ok(())
    }

    fn feed_stream(&mut self, ex: &mut Executor, stream: &mut Stream, kv: &[Datum], row: &[Datum]) -> Result<()> {
        self.close(ex, stream, Some(kv))?;
        for (si, open) in stream.sets.clone().zip(&mut stream.open) {
            if open.is_none() {
                let mut keys = vec![Datum::Null; kv.len()];
                for &k in &self.sets[si].members {
                    keys[k] = kv[k].clone();
                }
                *open = Some(Group { place: 0, keys, insts: new_instances(ex, &self.calls, row)? });
            }
            if let Some(group) = open {
                feed_row(ex, &self.calls, &mut group.insts, row, None)?;
            }
        }
        stream.last = kv.to_vec();
        Ok(())
    }

    /// The end of a sorted rollup. Without any row, the empty set still has its group.
    fn finish_stream(&mut self, ex: &mut Executor, stream: &mut Stream) -> Result<()> {
        if stream.last.is_empty() {
            for (si, open) in stream.sets.clone().zip(&mut stream.open) {
                if self.sets[si].members.is_empty() {
                    let keys = vec![Datum::Null; self.keys.len()];
                    *open = Some(Group { place: 0, keys, insts: new_instances(ex, &self.calls, &[])? });
                }
            }
        }
        self.close(ex, stream, None)
    }

    fn consume_rollups(&mut self, ex: &mut Executor) -> Result<()> {
        let mut hashed = Vec::new();
        let mut sorted = Vec::new();
        let mut at = 0;
        for rollup in &self.rollups {
            let sets = at..at + rollup.sets;
            at = sets.end;
            if rollup.hashed {
                hashed.extend(sets);
            } else {
                sorted.push((sets, rollup.keys.iter().map(SortKeyRt::from_spec).collect::<Vec<_>>()));
            }
        }
        let mut first = sorted.first().map(|(sets, _)| Stream::new(sets.clone()));
        let again = sorted.len() > 1;
        let mut kept: Vec<(Vec<Datum>, Row)> = Vec::new();
        while let Some(row) = self.input.next(ex)? {
            ex.tick(&mut self.ticks)?;
            let kv = eval_exprs(ex, &self.keys, &row)?;
            for (table, &si) in hashed.iter().enumerate() {
                let known = self.tables[si].groups.len();
                let gi = find_or_create(ex, &self.calls, &self.sets[si], &mut self.tables[si], &kv, &row)?;
                if gi == known && self.memory.is_some() {
                    let members = &self.sets[si].members;
                    let types: Vec<TypeId> = members.iter().map(|m| self.key_types[*m].0).collect();
                    let keys: Vec<Datum> = members.iter().map(|m| kv[*m].clone()).collect();
                    let sized = self.memory.as_mut().and_then(|m| m.add_group(ex.cx, table, &types, &keys));
                    if sized.is_none() {
                        self.memory = None;
                    }
                }
                let memory = self.memory.as_mut().map(|m| (m, table, gi));
                feed_row(ex, &self.calls, &mut self.tables[si].groups[gi].insts, &row, memory)?;
            }
            if let Some(stream) = first.as_mut() {
                self.feed_stream(ex, stream, &kv, &row)?;
            }
            if again {
                kept.push((kv, row));
            }
        }
        if let Some(stream) = first.as_mut() {
            self.finish_stream(ex, stream)?;
        }
        for (sets, keys) in sorted.into_iter().skip(1) {
            let members = self.sets.get(sets.start).map(|s| s.members.clone()).unwrap_or_default();
            let mut order: Vec<(Vec<Datum>, usize)> =
                kept.iter().enumerate().map(|(i, (kv, _))| (members.iter().map(|&m| kv[m].clone()).collect(), i)).collect();
            sort_pairs(ex, &keys, &mut order)?;
            let mut stream = Stream::new(sets);
            for (_, i) in order {
                ex.tick(&mut self.ticks)?;
                let (kv, row) = &kept[i];
                self.feed_stream(ex, &mut stream, kv, row)?;
            }
            self.finish_stream(ex, &mut stream)?;
        }
        for si in hashed {
            for mut group in std::mem::take(&mut self.tables[si].groups) {
                ex.tick(&mut self.ticks)?;
                match emit_group(ex, &self.calls, &self.sets[si], self.grouping, &mut group, &self.having)? {
                    Some(out) => self.queue.push_back(out),
                    None => self.removed += 1,
                }
            }
        }
        Ok(())
    }

    pub(super) fn next_rollup(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.consumed {
            self.consume_rollups(ex)?;
            self.consumed = true;
        }
        Ok(self.queue.pop_front())
    }
}
