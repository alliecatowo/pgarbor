use super::*;

impl Container {
    /// Create through any `Vfs`. Steps: `recovery::initialize(vfs, path, opts)` (validates page
    /// size, creates + locks + writes slots + syncs file and dir), wrap the file in a `Pager`
    /// (`opts.cache_pages`), build `ContainerInner` (read_only false, sync/spill from opts,
    /// state = {pager, sb, slot 0}, empty PinTable, recovery report with `created = true`).
    /// Errors: existing path → 58P02 via `error::open_failed`; invalid page size → 22023
    /// `invalid page size <n>` (detail "Page size must be a power of two between 4096 and 65536.").
    pub fn create_with(vfs: Arc<dyn Vfs>, path: &Path, opts: &CreateOptions) -> Result<Container> {
        if opts.micro_wal && vfs.is_encrypted() { return Err(crate::wal::wal_enc_error()); }
        if opts.micro_wal { crate::wal::validate_wal_ring_bytes(opts.wal_ring_bytes)?; }
        let rec = crate::container::recovery::initialize(vfs.as_ref(), path, opts)?;
        let sb = rec.choice.superblock;
        let slot = rec.choice.slot;
        let pager = Arc::new(Pager::new(rec.file, path.to_path_buf(), sb.page_size, opts.cache_pages));
        let meta = DurabilityMeta::new(&pager, sb, slot);
        let c = Container {
            inner: Arc::new(ContainerInner {
                vfs, path: path.to_path_buf(), read_only: false, sync: opts.sync,
                cache_pages: opts.cache_pages, spill_threshold: opts.spill_threshold_bytes,
                state: RwLock::new(ContainerState { pager, sb, slot }),
                writer: Mutex::new(WriterState::new()), slot_sync: Mutex::new(()),
                meta: Mutex::new(meta), poison: Mutex::new(None), pins: PinTable::new(),
                recovery: rec.report, has_pending: AtomicBool::new(false),
                flush_requested: AtomicBool::new(false), wal: Mutex::new(None),
                wal_group: crate::wal::WalGroupCommit::new(),
                wal_sync_method: std::sync::atomic::AtomicU8::new(opts.wal_sync_method.to_u8()),
                wal_settings: crate::wal_config::AtomicWalSettings::default(),
                io_settings: crate::io_config::AtomicIoSettings::default(),
                wal_ring_bytes: opts.wal_ring_bytes,
                wal_page_generation: std::sync::atomic::AtomicU64::new(0),
                unlogged_deferred: AtomicBool::new(false), flush_waker: OnceLock::new(),
            }),
        };
        if opts.micro_wal { c.create_and_attach_wal(0)?; }
        Ok(c)
    }

    /// Open through any `Vfs`. Steps: `recovery::recover(vfs, path, opts)`; Pager over the file;
    /// build inner; then verification per `opts.verify`: `Roots` → if directory_root != NONE,
    /// read it through a fresh `Snapshot` and `btree::node::decode_node` it (any error fails the
    /// open); `Full` → `doctor::verify::verify_tree(&snapshot, directory_root, ..)` and fail with
    /// the first Error-severity issue as XX001 `database file "<path>" failed verification: <msg>`.
    /// Errors: missing file → 58P01; locked → 55006 (`error::locked`); format errors per
    /// `format::superblock::choose_slot`.
    pub fn open_with(vfs: Arc<dyn Vfs>, path: &Path, opts: &OpenOptions) -> Result<Container> {
        if opts.micro_wal && !opts.read_only {
            crate::wal::validate_wal_ring_bytes(opts.wal_ring_bytes)?;
        }
        let rec = crate::container::recovery::recover(vfs.as_ref(), path, opts)?;
        let sb = rec.choice.superblock;
        let slot = rec.choice.slot;
        let pager = Arc::new(Pager::new(rec.file, path.to_path_buf(), sb.page_size, opts.cache_pages));
        match opts.verify {
            VerifyLevel::None => {}
            VerifyLevel::Roots => {
                if !sb.directory_root.is_none() {
                    let snap = Snapshot::new(pager.clone(), sb, None);
                    let page = snap.pager().read_page(sb.directory_root)?;
                    crate::btree::node::decode_node(&page)?;
                }
            }
            VerifyLevel::Full => {
                let snap = Snapshot::new(pager.clone(), sb, None);
                let mut issues: Vec<Issue> = Vec::new();
                let mut seen = ReachSet::new(sb.page_count);
                crate::doctor::verify::verify_tree(&snap, sb.directory_root, "directory", &mut seen, &mut issues)?;
                if let Some(first) = issues.iter().find(|i| i.severity == IssueSeverity::Error) {
                    return Err(PgError::corruption(format!(
                        "database file \"{}\" failed verification: {}",
                        path.display(),
                        first.message
                    )));
                }
            }
        }
        let meta = DurabilityMeta::new(&pager, sb, slot);
        let c = Container {
            inner: Arc::new(ContainerInner {
                vfs, path: path.to_path_buf(), read_only: opts.read_only, sync: opts.sync,
                cache_pages: opts.cache_pages, spill_threshold: opts.spill_threshold_bytes,
                state: RwLock::new(ContainerState { pager, sb, slot }),
                writer: Mutex::new(WriterState::new()), slot_sync: Mutex::new(()),
                meta: Mutex::new(meta), poison: Mutex::new(None), pins: PinTable::new(),
                recovery: rec.report, has_pending: AtomicBool::new(false),
                flush_requested: AtomicBool::new(false), wal: Mutex::new(None),
                wal_group: crate::wal::WalGroupCommit::new(),
                wal_sync_method: std::sync::atomic::AtomicU8::new(opts.wal_sync_method.to_u8()),
                wal_settings: crate::wal_config::AtomicWalSettings::default(),
                io_settings: crate::io_config::AtomicIoSettings::default(),
                wal_ring_bytes: opts.wal_ring_bytes,
                wal_page_generation: std::sync::atomic::AtomicU64::new(0),
                unlogged_deferred: AtomicBool::new(false), flush_waker: OnceLock::new(),
            }),
        };
        let wal_path = crate::wal::wal_path_for(path);
        let wal_exists = if !c.vfs().supports_wal_sidecar() && !opts.micro_wal && opts.read_only {
            false
        } else {
            c.vfs().exists(&wal_path).map_err(|e| error::open_failed(&wal_path, &e))?
        };
        let is_encrypted = c.vfs().is_encrypted()
            || (sb.feature_flags & crate::format::consts::FEATURE_ENCRYPTED_PAGES) != 0;
        if (wal_exists || opts.micro_wal) && is_encrypted {
            return Err(crate::wal::wal_enc_error());
        }
        if wal_exists || (opts.micro_wal && !opts.read_only) {
            let page_gen = crate::wal::read_directory_page_generation(&c.snapshot())?;
            if wal_exists {
                if opts.read_only {
                    let file = c.vfs().open(&wal_path, crate::io::OpenMode::ReadOnly)
                        .map_err(|e| error::open_failed(&wal_path, &e))?;
                    let report = crate::wal::read_valid_frames(file.as_ref(), &wal_path, &sb, page_gen)?;
                    if !report.frames.is_empty() {
                        return Err(PgError::new(
                            pgarbor_common::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            format!(
                                "cannot open database \"{}\" read-only: micro-WAL \"{}\" contains {} un-checkpointed frame(s); open read-write first to checkpoint",
                                path.display(), wal_path.display(), report.frames.len()
                            ),
                        ));
                    }
                } else {
                    let magic = {
                        let f = c.vfs().open(&wal_path, crate::io::OpenMode::ReadOnly)
                            .map_err(|e| error::open_failed(&wal_path, &e))?;
                        crate::wal::peek_wal_magic(f.as_ref(), &wal_path)?
                    };
                    match magic {
                        crate::wal::WAL_MAGIC => {
                            let (mut wal, _rep) = crate::wal::MicroWal::open(
                                Arc::clone(c.vfs()), &wal_path, &sb, page_gen, opts.sync,
                            )?;
                            wal.checkpoint_into(&c, page_gen)?;
                            drop(wal);
                            match c.vfs().remove_file(&wal_path) {
                                Ok(()) => {}
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                Err(e) => return Err(PgError::io(&format!("could not remove file \"{}\"", wal_path.display()), &e)),
                            }
                            if opts.sync == SyncMode::Full {
                                let dir = crate::io::parent_dir(&wal_path);
                                c.vfs().sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
                            }
                            if opts.micro_wal {
                                let page_gen_after = crate::wal::read_directory_page_generation(&c.snapshot())?;
                                c.create_and_attach_wal(page_gen_after)?;
                            }
                        }
                        crate::wal::WAL_V2_MAGIC => {
                            let (mut ring, _rep) = crate::wal::WalRing::open(
                                Arc::clone(c.vfs()), &wal_path, &sb, page_gen, opts.sync, opts.wal_sync_method,
                            )?;
                            ring.checkpoint_into(&c, page_gen)?;
                            let page_gen_after = crate::wal::read_directory_page_generation(&c.snapshot())?;
                            if opts.micro_wal {
                                if page_gen_after != page_gen {
                                    ring.reset(c.commit_seq(), page_gen_after)?;
                                }
                                c.attach_wal_ring(ring, page_gen_after);
                            } else {
                                drop(ring);
                                match c.vfs().remove_file(&wal_path) {
                                    Ok(()) => {}
                                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                    Err(e) => return Err(PgError::io(&format!("could not remove file \"{}\"", wal_path.display()), &e)),
                                }
                                if opts.sync == SyncMode::Full {
                                    let dir = crate::io::parent_dir(&wal_path);
                                    c.vfs().sync_dir(&dir).map_err(|e| error::fsync_failed(&dir, &e))?;
                                }
                            }
                        }
                        _ => return Err(error::corrupt("micro-WAL header has bad magic")),
                    }
                }
            } else {
                c.create_and_attach_wal(page_gen)?;
            }
        } else if !opts.read_only && !opts.micro_wal && c.vfs().supports_wal_sidecar() {
            // Best-effort cleanup of an orphan `<path>.wal.tmp` left by a crash during MicroWal::create.
            let wal_tmp = crate::wal::wal_tmp_path_for(path);
            if c.vfs().remove_file(&wal_tmp).is_ok() && opts.sync == SyncMode::Full {
                let dir = crate::io::parent_dir(&wal_tmp);
                let _ = c.vfs().sync_dir(&dir);
            }
        }
        Ok(c)
    }

}
