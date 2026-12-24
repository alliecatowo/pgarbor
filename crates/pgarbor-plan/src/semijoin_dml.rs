//! The `EXISTS` and `IN` conditions of `UPDATE` and `DELETE` as joins of the target's rows (PG `pull_up_sublinks`).
use pgarbor_common::Result;
use pgarbor_sql::ir::{BoundExpr, BoundSelect, FromItem, RangeEntry};

use crate::build::ScanExtras;
use crate::context::PlannerState;
use crate::semijoin::PulledUp;

/// The statement's rows with the conditions that are joins taken out.
pub(crate) struct DmlPulled {
    /// The range table with the entries of the sub-queries behind those of the statement.
    pub sel: BoundSelect,
    pub pulled: Vec<PulledUp>,
    pub extras: ScanExtras,
}

pub(crate) fn pull_up(
    st: &mut PlannerState,
    entries: &[RangeEntry],
    target_rt: u32,
    from: &[FromItem],
    where_: Option<&BoundExpr>,
    extras: &ScanExtras,
) -> Result<DmlPulled> {
    let mut sel = BoundSelect::empty();
    sel.range_table = entries.to_vec();
    sel.from = std::iter::once(FromItem::Range(target_rt)).chain(from.iter().cloned()).collect();
    sel.where_ = where_.cloned();
    sel.has_sublinks = true;
    let mut extras = extras.clone();
    let Some((out, pulled)) = crate::semijoin::pull_up(st, &sel)? else {
        return Ok(DmlPulled { sel, pulled: Vec::new(), extras });
    };
    let level = st.current_level() as usize;
    if let Some(names) = st.range_names.get_mut(level) {
        *names = crate::build::range_names(&out.range_table);
    }
    crate::placeholder::register(st, &out.range_table)?;
    let (mut inner_from, mut quals) = (Vec::new(), Vec::new());
    pulled.iter().for_each(|p| p.collect(&mut inner_from, &mut quals));
    let read: Vec<&BoundExpr> = quals.iter().collect();
    let added = out.range_table.get(entries.len()..).unwrap_or_default();
    let inner = crate::build::dml_extras(added, &inner_from, &read)?;
    let new = |rt: &u32| *rt as usize > entries.len();
    extras.system.extend(inner.system.into_iter().filter(|(rt, _)| new(rt)));
    extras.identity.extend(inner.identity.into_iter().filter(|(rt, _)| new(rt)));
    Ok(DmlPulled { sel: out, pulled, extras })
}
