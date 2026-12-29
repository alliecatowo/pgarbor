use super::*;

fn bounds() -> std::sync::Arc<PartitionBounds> {
    std::sync::Arc::new(PartitionBounds { parts: Vec::new(), default: None, null: None, keys: Vec::new(), bounds: Bounds::Hash(HashBounds::default()) })
}

/// PostgreSQL's `Subplans Removed`: the children that stay are numbered anew, at every level.
#[test]
fn keeping_children_renumbers_them() {
    let tree = |members| PruneTree { bounds: bounds(), start: Vec::new(), scan: Vec::new(), members };
    let below = tree(vec![(0, PruneMember::Child(1)), (1, PruneMember::Child(2))]);
    let mut top = tree(vec![(0, PruneMember::Child(0)), (1, PruneMember::Below(Box::new(below))), (2, PruneMember::Child(3))]);
    top.keep(&BTreeSet::from([2, 3]));
    let below = tree(vec![(1, PruneMember::Child(0))]);
    assert_eq!(top, tree(vec![(1, PruneMember::Below(Box::new(below))), (2, PruneMember::Child(1))]));
}

/// The bounds of a hash partitioned table take room for its partitions, not for their moduli.
#[test]
fn hash_bounds_hold_one_entry_per_partition() {
    let mut hash = HashBounds::default();
    hash.add(2, 1, 0);
    hash.add(1 << 30, 4, 1);
    assert_eq!((hash.greatest, hash.parts.len()), (1 << 30, 2));
    assert_eq!([3, 4, 6, (1 << 30) - 1].map(|r| hash.owner(r)), [Some(0), Some(1), None, Some(0)]);
}
