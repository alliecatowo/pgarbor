use super::*;
use crate::container::handle::Container;
use crate::container::options::{CreateOptions, OpenOptions, VerifyLevel};
use crate::io::MemVfs;
use pgarbor_common::{KvRead, KvWrite, PageId};

#[derive(Debug)]
struct MemRangeReader {
    files: HashMap<PathBuf, Vec<u8>>,
    max_chunk: Option<usize>,
    calls: Mutex<Vec<(u64, usize)>>,
    exists_calls: Mutex<Vec<PathBuf>>,
}

impl MemRangeReader {
    fn single(path: impl Into<PathBuf>, bytes: Vec<u8>) -> Self {
        let mut files = HashMap::new();
        files.insert(path.into(), bytes);
        Self { files, max_chunk: None, calls: Mutex::new(Vec::new()), exists_calls: Mutex::new(Vec::new()) }
    }

    fn with_max_chunk(mut self, max_chunk: usize) -> Self {
        self.max_chunk = Some(max_chunk);
        self
    }

    fn recorded_calls(&self) -> Vec<(u64, usize)> {
        self.calls.lock().unwrap().clone()
    }

    fn recorded_exists(&self) -> Vec<PathBuf> {
        self.exists_calls.lock().unwrap().clone()
    }
}

impl RangeReader for MemRangeReader {
    fn exists(&self, path: &Path) -> io::Result<bool> {
        self.exists_calls.lock().unwrap().push(path.to_path_buf());
        match self.content_length(path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn content_length(&self, path: &Path) -> io::Result<u64> {
        self.files
            .get(path)
            .map(|b| b.len() as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "object not found"))
    }

    fn read_range(&self, path: &Path, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let data = self
            .files
            .get(path)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "object not found"))?;
        self.calls.lock().unwrap().push((offset, len));
        if offset >= data.len() as u64 {
            return Ok(Vec::new());
        }
        let start = offset as usize;
        let capped = self.max_chunk.map_or(len, |m| len.min(m));
        let end = (start + capped).min(data.len());
        Ok(data[start..end].to_vec())
    }
}

fn build_sample_container(path: &Path, count: usize) -> Vec<u8> {
    let mem = Arc::new(MemVfs::new());
    let opts = CreateOptions { page_size: 8192, ..CreateOptions::default() };
    let c = Container::create_with(mem.clone(), path, &opts).unwrap();
    let mut wt = c.begin_write().unwrap();
    let root = {
        let mut tree = wt.tree(PageId::NONE);
        for i in 0..count {
            let k = format!("key-{i:04}");
            let v = format!("value-{i:04}-payload-bytes");
            tree.put(k.as_bytes(), v.as_bytes()).unwrap();
        }
        tree.root()
    };
    wt.set_directory_root(root);
    wt.commit().unwrap();
    drop(c);
    mem.read_bytes(path).unwrap()
}

#[test]
fn opens_real_container_with_minimal_ranges_and_cache_hits() {
    let path = Path::new("remote/sample.pga");
    let bytes = build_sample_container(path, 250);
    let reader = Arc::new(MemRangeReader::single(path, bytes));
    let vfs = Arc::new(RangeVfs::new(reader.clone()));

    let open_opts = OpenOptions {
        read_only: true,
        verify: VerifyLevel::Full,
        ..OpenOptions::default()
    };
    let c = Container::open_with(vfs.clone(), path, &open_opts).unwrap();
    let snap1 = c.snapshot();
    assert_eq!(snap1.directory().get(b"key-0000").unwrap().as_deref(), Some(b"value-0000-payload-bytes".as_slice()));
    assert_eq!(snap1.directory().get(b"key-0249").unwrap().as_deref(), Some(b"value-0249-payload-bytes".as_slice()));
    let after_first = vfs.stats();
    assert!(after_first.range_requests > 0);
    // Both 4 KiB superblock slots must coalesce into one single 8 KiB range fetch at offset 0.
    let calls = reader.recorded_calls();
    assert_eq!(calls[0], (0, 8192));

    // Re-opening a second handle hits the fresh handle cache after one fetch; reading through
    // the same Container hits the RangeFile cache if pager cache is bypassed via direct handle.
    let rf = vfs.open_range_file(path).unwrap();
    let mut buf = vec![0u8; 4096];
    assert_eq!(rf.read_at(0, &mut buf).unwrap(), 4096);
    let s1 = rf.stats();
    assert_eq!(rf.read_at(4096, &mut buf).unwrap(), 4096);
    let s2 = rf.stats();
    // Second 4 KiB slot is served straight from the cached 8 KiB block!
    assert_eq!(s2.range_requests, s1.range_requests);
    assert_eq!(s2.cache_hits, s1.cache_hits + 1);
    assert_eq!(rf.cached_blocks().unwrap(), 1);
}

#[test]
fn coalesces_runs_handles_short_chunks_and_evicts_lru() {
    let path = Path::new("archive.pga");
    let payload: Vec<u8> = (0..16 * 4096).map(|i| (i % 251) as u8).collect();
    let reader = Arc::new(MemRangeReader::single(path, payload.clone()).with_max_chunk(3000));
    let cfg = RangeVfsConfig { block_size: 4096, max_cached_blocks: 2 };
    let vfs = RangeVfs::with_config(reader.clone(), cfg).unwrap();
    let rf = vfs.open_range_file(path).unwrap();

    let mut buf = vec![0u8; 10000];
    let n = rf.read_at(100, &mut buf).unwrap();
    assert_eq!(n, 10000);
    assert_eq!(&buf[..n], &payload[100..10100]);
    // Blocks 0, 1, 2 were fetched, capacity is 2 -> block 0 evicted, blocks 1 & 2 remain.
    assert_eq!(rf.cached_blocks().unwrap(), 2);
    let stats = rf.stats();
    assert_eq!(stats.evictions, 1);

    // Reading block 1 is a cache hit; reading block 0 misses again.
    let mut one = [0u8; 128];
    let before_req = rf.stats().range_requests;
    rf.read_at(4096, &mut one).unwrap();
    assert_eq!(&one, &payload[4096..4224]);
    assert_eq!(rf.stats().range_requests, before_req);
    rf.read_at(0, &mut one).unwrap();
    assert_eq!(&one, &payload[0..128]);
    assert!(rf.stats().range_requests > before_req);

    // Past EOF returns 0; partial read near EOF clamps cleanly.
    assert_eq!(rf.read_at(payload.len() as u64, &mut one).unwrap(), 0);
    assert_eq!(rf.read_at(payload.len() as u64 - 10, &mut one).unwrap(), 10);
    assert_eq!(&one[..10], &payload[payload.len() - 10..]);
}

#[test]
fn rejects_all_mutations_and_bad_config() {
    let path = Path::new("ro.pga");
    let reader = Arc::new(MemRangeReader::single(path, vec![1u8; 8192]));
    assert_eq!(
        RangeVfs::with_config(reader.clone(), RangeVfsConfig { block_size: 3000, max_cached_blocks: 4 })
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let vfs = RangeVfs::new(reader);
    for mode in [OpenMode::ReadWrite, OpenMode::CreateNew, OpenMode::CreateTruncate] {
        assert_eq!(vfs.open(path, mode).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
    assert_eq!(vfs.rename(path, Path::new("b.pga")).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(vfs.rename_noreplace(path, Path::new("b.pga")).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(vfs.remove_file(path).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    let f = vfs.open(path, OpenMode::ReadOnly).unwrap();
    assert_eq!(f.write_at(0, b"nope").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(f.set_len(0).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(f.punch_hole(0, 4096).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(f.try_lock(LockMode::Exclusive).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert!(f.try_lock(LockMode::Shared).is_ok());
    assert!(vfs.exists(path).unwrap());
    assert!(!vfs.exists(Path::new("missing.pga")).unwrap());
}

#[test]
fn fetch_run_enforces_max_range_fetch_bytes() {
    let path = Path::new("huge.pga");
    let len = (MAX_RANGE_FETCH_BYTES as u64) + 8192;
    #[derive(Debug)]
    struct ZeroReader(u64);
    impl RangeReader for ZeroReader {
        fn content_length(&self, _: &Path) -> io::Result<u64> { Ok(self.0) }
        fn read_range(&self, _: &Path, _: u64, n: usize) -> io::Result<Vec<u8>> { Ok(vec![0u8; n]) }
    }
    let vfs = RangeVfs::new(Arc::new(ZeroReader(len)));
    let rf = vfs.open_range_file(path).unwrap();
    let blocks = ((MAX_RANGE_FETCH_BYTES / DEFAULT_RANGE_BLOCK_SIZE) + 1) as u64;
    assert_eq!(rf.fetch_run(0, blocks).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    // Oversized config block_size is rejected as well.
    assert!(RangeVfs::with_config(Arc::new(ZeroReader(len)), RangeVfsConfig { block_size: MAX_RANGE_FETCH_BYTES * 2, max_cached_blocks: 1 }).is_err());
}

#[test]
fn a_p2_1_open_with_does_not_probe_wal_sidecar_and_encrypted_delegates() {
    let path = Path::new("remote/no_wal_probe.pga");
    let bytes = build_sample_container(path, 10);
    let reader = Arc::new(MemRangeReader::single(path, bytes));
    let vfs = Arc::new(RangeVfs::new(reader.clone()));
    assert!(!vfs.supports_wal_sidecar());
    let enc = crate::io::EncryptedVfs::new(vfs.clone(), crate::io::EncryptionKey::from_raw([0x11; 32]));
    assert!(!enc.supports_wal_sidecar());
    let enc_mem = crate::io::EncryptedVfs::new(MemVfs::new(), crate::io::EncryptionKey::from_raw([0x11; 32]));
    assert!(enc_mem.supports_wal_sidecar());

    let open_opts = OpenOptions {
        read_only: true,
        micro_wal: false,
        verify: VerifyLevel::Roots,
        ..OpenOptions::default()
    };
    let c = Container::open_with(vfs, path, &open_opts).unwrap();
    assert_eq!(c.snapshot().directory().get(b"key-0000").unwrap().as_deref(), Some(b"value-0000-payload-bytes".as_slice()));
    let wal_path = crate::wal::wal_path_for(path);
    let probed = reader.recorded_exists();
    assert!(!probed.iter().any(|p| p == &wal_path || p.extension().is_some_and(|e| e == "wal")), "unexpected .wal probe: {probed:?}");
}
