//! Join tree deconstruction into [`Item`] lists for [`Problem::deconstruct`].
//! Split from `initsplan.rs`.
use super::*;

impl Problem {
    /// Take the join tree apart (PG `deconstruct_jointree`). Returns what is to be joined with what.
    pub fn deconstruct(&mut self, st: &PlannerState, tree: Tree) -> Result<Vec<Group>> {
        self.domains = vec![Relids::EMPTY];
        let mut items = Vec::new();
        let groups = self.collect(tree, 0, &mut items)?;
        for i in 0..items.len() {
            self.distribute(st, &mut items, i)?;
        }
        for i in 0..items.len() {
            if !items[i].postponed.is_empty() {
                self.distribute_postponed(st, &mut items, i)?;
            }
        }
        self.reconsider_waiting(st)?;
        Ok(groups)
    }

    fn collect(&mut self, tree: Tree, domain: usize, items: &mut Vec<Item>) -> Result<Vec<Group>> {
        pgarbor_common::stack::check()?;
        let blank = Item {
            parent: None,
            domain,
            scope: Relids::EMPTY,
            inner: Relids::EMPTY,
            left: Relids::EMPTY,
            right: Relids::EMPTY,
            keeps: Relids::EMPTY,
            kind: None,
            quals: Vec::new(),
            moved_up: Vec::new(),
            special: None,
            postponed: Vec::new(),
        };
        match tree {
            Tree::Entry(id) => {
                self.domains[domain] = self.domains[domain].with(id);
                items.push(Item { scope: Relids::one(id), ..blank });
                Ok(vec![Group::Entry(id)])
            }
            Tree::Where { input, quals } => {
                let groups = self.collect(*input, domain, items)?;
                let below = items.len() - 1;
                items[below].parent = Some(items.len());
                let (scope, inner) = (items[below].scope, items[below].inner);
                items.push(Item { scope, inner, quals, ..blank });
                Ok(groups)
            }
            Tree::Join { kind, left, right, quals, id, list } => {
                let new_domain = |p: &mut Problem| {
                    p.domains.push(Relids::EMPTY);
                    p.domains.len() - 1
                };
                let own = if matches!(kind, Kind::Inner | Kind::Semi) { domain } else { new_domain(self) };
                let left_domain = match kind {
                    Kind::Full => new_domain(self),
                    _ => domain,
                };
                let extends_list = list.is_some_and(|(of, _)| left.comma_list_id() == Some(of));
                let mut groups = self.collect(*left, left_domain, items)?;
                let l = items.len() - 1;
                let right_domain = match kind {
                    Kind::Full => new_domain(self),
                    _ => own,
                };
                let right_groups = self.collect(*right, right_domain, items)?;
                let r = items.len() - 1;
                if own != domain {
                    let mut below = self.domains[right_domain];
                    if kind == Kind::Full {
                        below = below.or(self.domains[left_domain]);
                        self.domains[own] = below;
                    }
                    self.domains[domain] = self.domains[domain].or(below);
                }
                let (left, right) = (items[l].scope, items[r].scope);
                let mut scope = left.or(right);
                if id != 0 {
                    scope = scope.with(id);
                    self.domains[domain] = self.domains[domain].with(id);
                    self.outer = self.outer.with(id);
                    let nulled = if kind == Kind::Full { left.or(right) } else { right };
                    for e in nulled.iter() {
                        if let Some(e) = self.entry_mut(e) {
                            e.nulled_by = e.nulled_by.with(id);
                        }
                    }
                }
                let inner = if kind == Kind::Inner { left.or(right) } else { items[l].inner.or(items[r].inner) };
                let keeps = match kind {
                    Kind::Inner | Kind::Semi => Relids::EMPTY,
                    Kind::Left | Kind::Anti => left,
                    Kind::Full => scope,
                };
                items[l].parent = Some(items.len());
                items[r].parent = Some(items.len());
                items.push(Item { domain: own, scope, inner, left, right, keeps, kind: Some((kind, id)), quals, ..blank });
                let most = self.limits.1;
                if kind == Kind::Full {
                    return Ok(vec![Group::Of(vec![Group::Of(groups), Group::Of(right_groups)])]);
                }
                if let Some((_, after)) = list {
                    // PG `deconstruct_recurse` for a `FromExpr`: a part with several members is merged while the
                    // list, with the items still to come, stays within `from_collapse_limit`.
                    let mut all = Vec::new();
                    let add = |all: &mut Vec<Group>, mut part: Vec<Group>, left_over: usize| {
                        if part.len() <= 1 || all.len() + part.len() + left_over <= self.limits.0 {
                            all.append(&mut part);
                        } else {
                            all.push(Group::Of(part));
                        }
                    };
                    if extends_list {
                        all = groups;
                    } else {
                        add(&mut all, groups, after + 1);
                    }
                    add(&mut all, right_groups, after);
                    return Ok(all);
                }
                if groups.len() + right_groups.len() <= most {
                    groups.extend(right_groups);
                    return Ok(groups);
                }
                let part = |mut g: Vec<Group>| if g.len() == 1 { g.remove(0) } else { Group::Of(g) };
                Ok(vec![part(groups), part(right_groups)])
            }
        }
    }
}
