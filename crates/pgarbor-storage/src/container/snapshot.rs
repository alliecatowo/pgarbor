//! Read-only snapshots (STORE-06, STORE-13). CONTRACT. Fully implemented (delegates to btree).
//!
//! A [`Snapshot`] freezes one committed superblock (commit_seq, directory_root, page_count) plus an
//! `Arc<Pager>` of the file generation it came from. It is `Clone + Send + Sync`, cheap to clone,
//! and stays valid forever: later commits only append pages, and compaction swaps in a new
//! Pager while this snapshot keeps reading the old file handle (Unix: renamed-over inode stays
//! readable; MemVfs/FaultVfs emulate this).
//!
//! [`TreeSnapshot`] = snapshot + one tree root; it implements `pgarbor_common::KvRead` and is what
//! pgarbor-core uses as a transaction's read snapshot of a branch.
use crate::btree::long_key::{get, KeyIter, RevKeyIter};
use crate::container::pins::PinGuard;
use crate::error;
use crate::format::page::PageRef;
use crate::format::superblock::Superblock;
use crate::pager::{PageSource, Pager};
use pgarbor_common::{CommitSeq, DatabaseUuid, KvIter, KvRead, PageId, Result};
use std::ops::Bound;
use std::sync::Arc;

#[derive(Debug)]
struct SnapshotInner {
    pager: Arc<Pager>,
    sb: Superblock,
    _pin: Option<PinGuard>,
}

// CONTRACT
#[derive(Clone, Debug)]
pub struct Snapshot {
    inner: Arc<SnapshotInner>,
}

impl Snapshot {
    /// Used by `Container::snapshot`, compaction and doctor. `pin` is `None` for internal
    /// short-lived snapshots.
    pub(crate) fn new(pager: Arc<Pager>, sb: Superblock, pin: Option<PinGuard>) -> Snapshot {
        Snapshot { inner: Arc::new(SnapshotInner { pager, sb, _pin: pin }) }
    }
    pub fn commit_seq(&self) -> CommitSeq {
        self.inner.sb.commit_seq
    }
    pub fn directory_root(&self) -> PageId {
        self.inner.sb.directory_root
    }
    pub fn page_count(&self) -> u64 {
        self.inner.sb.page_count
    }
    pub fn db_uuid(&self) -> DatabaseUuid {
        self.inner.sb.db_uuid
    }
    pub fn superblock(&self) -> &Superblock {
        &self.inner.sb
    }
    pub fn pager(&self) -> &Arc<Pager> {
        &self.inner.pager
    }
    /// A tree of this snapshot. `root` must be NONE or within `1..=page_count`, else
    /// `error::page_out_of_range` (XX001).
    pub fn tree(&self, root: PageId) -> Result<TreeSnapshot> {
        if root.0 > self.page_count() {
            return Err(error::page_out_of_range(root, self.page_count()));
        }
        Ok(TreeSnapshot { snap: self.clone(), root })
    }
    /// The directory tree of this snapshot.
    pub fn directory(&self) -> TreeSnapshot {
        TreeSnapshot { snap: self.clone(), root: self.directory_root() }
    }
}

impl PageSource for Snapshot {
    fn page_size(&self) -> u32 {
        self.inner.pager.page_size()
    }
    fn read_page(&self, id: PageId) -> Result<PageRef> {
        if id.is_none() || id.0 > self.page_count() {
            return Err(error::page_out_of_range(id, self.page_count()));
        }
        let page = self.inner.pager.read_page(id)?;
        if page.commit_seq > self.commit_seq() {
            return Err(error::invalid_page(
                id,
                format!(
                    "page written by commit {}, newer than snapshot commit {}",
                    page.commit_seq.0,
                    self.commit_seq().0
                ),
            ));
        }
        Ok(page)
    }
}

// CONTRACT
/// One tree as of a snapshot. Implements `KvRead`. `Clone + Send + Sync`.
#[derive(Clone, Debug)]
pub struct TreeSnapshot {
    snap: Snapshot,
    root: PageId,
}

impl TreeSnapshot {
    pub fn root(&self) -> PageId {
        self.root
    }
    pub fn snapshot(&self) -> &Snapshot {
        &self.snap
    }
    /// Typed range iterator (same as `scan` without boxing).
    pub fn range(&self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KeyIter<'_>> {
        KeyIter::new(&self.snap, self.root, lower, upper)
    }
}

impl KvRead for TreeSnapshot {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        get(&self.snap, self.root, key)
    }
    fn scan<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        Ok(Box::new(KeyIter::new(&self.snap, self.root, lower, upper)?))
    }
    fn visit_range(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
    ) -> Result<()> {
        // Long keys are stored under stand-ins whose first `shared` bytes match the whole key
        // followed by a 32-byte digest; fall back to `KeyIter` if a bound or encountered key
        // reaches `shared`.
        let shared = crate::btree::node::max_key_len(self.snap.page_size())
            .saturating_add(1)
            .saturating_sub(32);
        let bound_long = |b: Bound<&[u8]>| match b {
            Bound::Included(k) | Bound::Excluded(k) => k.len() >= shared,
            Bound::Unbounded => false,
        };
        if bound_long(lower) || bound_long(upper) {
            let mut iter = KeyIter::new(&self.snap, self.root, lower, upper)?;
            while let Some(pair) = iter.next() {
                let (k, v) = pair?;
                if !f(&k, &v)? {
                    break;
                }
            }
            return Ok(());
        }
        let mut fallback_prefix: Option<Vec<u8>> = None;
        crate::btree::read::visit_range(&self.snap, self.root, lower, upper, &mut |k, v| {
            if k.len() >= shared {
                fallback_prefix = Some(k[..shared].to_vec());
                return Ok(false);
            }
            f(k, v)
        })?;
        if let Some(prefix) = fallback_prefix {
            let mut iter = KeyIter::new(&self.snap, self.root, Bound::Included(&prefix), upper)?;
            while let Some(pair) = iter.next() {
                let (k, v) = pair?;
                if !f(&k, &v)? {
                    break;
                }
            }
        }
        Ok(())
    }
    fn scan_rev<'a>(&'a self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Result<KvIter<'a>> {
        Ok(Box::new(RevKeyIter::new(&self.snap, self.root, lower, upper)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::handle::Container;
    use crate::io::MemVfs;
    use crate::container::options::CreateOptions;
    use pgarbor_common::KvWrite;

    #[test]
    fn tree_snapshot_visit_range_handles_mixed_short_and_long_keys() {
        let vfs = Arc::new(MemVfs::new());
        let opts = CreateOptions { page_size: 4096, ..CreateOptions::default() };
        let c = Container::create_with(vfs, "snap-visit.pga".as_ref(), &opts).unwrap();
        let shared = crate::btree::node::max_key_len(4096) + 1 - 32;
        let mut keys = vec![
            b"a".to_vec(),
            vec![1u8; shared - 1],
            vec![1u8; shared + 10],
            vec![1u8; crate::btree::node::max_key_len(4096) + 200],
            b"z".to_vec(),
        ];
        keys.sort();
        let mut wt = c.begin_write().unwrap();
        let root = {
            let mut tw = wt.tree(PageId::NONE);
            for (i, k) in keys.iter().enumerate() {
                tw.put(k, format!("v{i}").as_bytes()).unwrap();
            }
            tw.root()
        };
        wt.set_directory_root(root);
        wt.commit().unwrap();

        let snap = c.snapshot();
        let tree = snap.directory();

        let expected: Vec<_> = tree.scan(Bound::Unbounded, Bound::Unbounded).unwrap().map(|r| r.unwrap()).collect();
        let mut got = Vec::new();
        tree.visit_range(Bound::Unbounded, Bound::Unbounded, &mut |k, v| {
            got.push((k.to_vec(), v.to_vec()));
            Ok(true)
        })
        .unwrap();
        assert_eq!(got, expected);

        let lo = vec![1u8; shared + 5];
        let expected_sub: Vec<_> = tree
            .scan(Bound::Included(lo.as_slice()), Bound::Unbounded)
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let mut got_sub = Vec::new();
        tree.visit_range(Bound::Included(lo.as_slice()), Bound::Unbounded, &mut |k, v| {
            got_sub.push((k.to_vec(), v.to_vec()));
            Ok(true)
        })
        .unwrap();
        assert_eq!(got_sub, expected_sub);
    }
}
