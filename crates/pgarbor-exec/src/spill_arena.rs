use std::io::{Read, Seek, SeekFrom, Write};

use pgarbor_common::Result;

#[cfg(not(target_arch = "wasm32"))]
use super::ARENA_BLOCK_SIZE;
use super::SpillDiskUsage;

/// Platform-gated backing store: block-mapped slice inside the operator's single unnamed OS temp
/// file on native targets (1 FD per operator), in-memory cursor on wasm32.
pub(super) struct SpillStore {
    #[cfg(not(target_arch = "wasm32"))]
    disk: SpillDiskUsage,
    #[cfg(not(target_arch = "wasm32"))]
    blocks: Vec<u64>,
    #[cfg(not(target_arch = "wasm32"))]
    len: u64,
    #[cfg(not(target_arch = "wasm32"))]
    pos: u64,
    #[cfg(not(target_arch = "wasm32"))]
    attached: bool,
    #[cfg(target_arch = "wasm32")]
    inner: std::io::Cursor<Vec<u8>>,
}

impl SpillStore {
    pub(super) fn create(disk: &SpillDiskUsage) -> Result<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Ok(Self { disk: disk.clone(), blocks: Vec::new(), len: 0, pos: 0, attached: false })
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = disk;
            Ok(Self { inner: std::io::Cursor::new(Vec::new()) })
        }
    }

    pub(super) const fn is_disk() -> bool {
        cfg!(not(target_arch = "wasm32"))
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for SpillStore {
    fn drop(&mut self) {
        if !self.attached {
            return;
        }
        let mut slot = self.disk.arena().borrow_mut();
        if let Some(arena) = slot.as_mut() {
            arena.free_blocks.extend(self.blocks.drain(..));
            arena.active_stores = arena.active_stores.saturating_sub(1);
            if arena.active_stores == 0 {
                *slot = None;
            }
        }
        self.attached = false;
    }
}

impl Read for SpillStore {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if buf.is_empty() {
                return Ok(0);
            }
            let avail = self.len.saturating_sub(self.pos);
            if avail == 0 {
                return Ok(0);
            }
            let blk_size = ARENA_BLOCK_SIZE as u64;
            let blk_idx = (self.pos / blk_size) as usize;
            let off = self.pos % blk_size;
            let take = (buf.len() as u64).min(avail).min(blk_size - off) as usize;
            let Some(&phys) = self.blocks.get(blk_idx) else {
                return Ok(0);
            };
            let mut slot = self.disk.arena().borrow_mut();
            let Some(arena) = slot.as_mut() else {
                return Ok(0);
            };
            arena.file.seek(SeekFrom::Start(phys * blk_size + off))?;
            let n = arena.file.read(&mut buf[..take])?;
            self.pos += n as u64;
            Ok(n)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.inner.read(buf)
        }
    }
}

impl Write for SpillStore {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            if buf.is_empty() {
                return Ok(0);
            }
            let blk_size = ARENA_BLOCK_SIZE as u64;
            let mut slot = self.disk.arena().borrow_mut();
            if slot.is_none() {
                *slot = Some(super::ArenaFile::open()?);
            }
            let Some(arena) = slot.as_mut() else {
                return Err(std::io::Error::other("spill arena missing"));
            };
            if !self.attached {
                arena.active_stores = arena.active_stores.saturating_add(1);
                self.attached = true;
            }
            let mut written = 0usize;
            while written < buf.len() {
                let blk_idx = (self.pos / blk_size) as usize;
                let off = self.pos % blk_size;
                while self.blocks.len() <= blk_idx {
                    let blk = arena.alloc_block()?;
                    self.blocks.push(blk);
                }
                let take = (buf.len() - written).min((blk_size - off) as usize);
                let phys = self.blocks[blk_idx];
                arena.file.seek(SeekFrom::Start(phys * blk_size + off))?;
                arena.file.write_all(&buf[written..written + take])?;
                self.pos += take as u64;
                self.len = self.len.max(self.pos);
                written += take;
            }
            Ok(written)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.inner.write(buf)
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Ok(())
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.inner.flush()
        }
    }
}

impl Seek for SpillStore {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let target = match pos {
                SeekFrom::Start(p) => i128::from(p),
                SeekFrom::End(d) => i128::from(self.len).saturating_add(i128::from(d)),
                SeekFrom::Current(d) => i128::from(self.pos).saturating_add(i128::from(d)),
            };
            if target < 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid seek to a negative position"));
            }
            self.pos = u64::try_from(target).unwrap_or(u64::MAX);
            Ok(self.pos)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.inner.seek(pos)
        }
    }
}
