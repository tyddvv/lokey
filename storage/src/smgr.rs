//! Magnetic disk relation segment manager (`smgr` / `md.c` + `vfd.c` in PostgreSQL).
//!
//! Splits relation forks (`Main`, `Fsm`, `Vm`, `Init`) into 1 GiB segment files
//! (`131,072` × 8 KB blocks: `16384`, `16384.1`, `16384.2`, ...), executing lock-free
//! concurrent positional `pread` / `pwrite` I/O through a bounded LRU file descriptor cache.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};

use lokey_common::{BlockNumber, ForkNumber, PgDataPaths, RELSEG_SIZE, RelFileLocator};

use crate::cluster::ClusterDataDir;
use crate::error::StorageError;
use crate::page::{BLCKSZ, Page};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SegmentKey {
    locator: RelFileLocator,
    fork: ForkNumber,
    seg_no: u32,
}

#[derive(Debug)]
struct CachedFd {
    file: Arc<File>,
    last_touch: u64,
}

#[derive(Debug)]
struct VfdPool {
    clock: u64,
    max_open: usize,
    entries: HashMap<SegmentKey, CachedFd>,
}

impl VfdPool {
    fn new(max_open: usize) -> Self {
        let cap = max_open.max(8);
        Self {
            clock: 0,
            max_open: cap,
            entries: HashMap::with_capacity(cap),
        }
    }

    fn get(&mut self, key: &SegmentKey) -> Option<Arc<File>> {
        self.clock += 1;
        let tick = self.clock;
        self.entries.get_mut(key).map(|entry| {
            entry.last_touch = tick;
            Arc::clone(&entry.file)
        })
    }

    fn insert(&mut self, key: SegmentKey, file: Arc<File>) {
        if self.entries.len() >= self.max_open
            && !self.entries.contains_key(&key)
            && let Some((&victim_key, _)) = self.entries.iter().min_by_key(|(_, v)| v.last_touch)
        {
            self.entries.remove(&victim_key);
        }
        self.clock += 1;
        self.entries.insert(
            key,
            CachedFd {
                file,
                last_touch: self.clock,
            },
        );
    }

    fn invalidate_fork(&mut self, locator: RelFileLocator, fork: ForkNumber) {
        self.entries
            .retain(|k, _| !(k.locator == locator && k.fork == fork));
    }

    fn invalidate_segments_after(
        &mut self,
        locator: RelFileLocator,
        fork: ForkNumber,
        keep_last_seg: u32,
    ) {
        self.entries
            .retain(|k, _| !(k.locator == locator && k.fork == fork && k.seg_no > keep_last_seg));
    }
}

/// Physical storage manager routing `(RelFileLocator, ForkNumber, BlockNumber)` requests
/// across `$PGDATA` segment files.
#[derive(Debug)]
pub struct MdStorageManager {
    paths: PgDataPaths,
    segment_blocks: u32,
    checksums_enabled: bool,
    fsync_enabled: bool,
    vfd_cache: Mutex<VfdPool>,
    extend_lock: Mutex<()>,
}

impl MdStorageManager {
    /// Constructs an [`MdStorageManager`] bound to a bootstrapped [`ClusterDataDir`].
    pub fn from_cluster(cluster: &ClusterDataDir) -> Self {
        Self::with_options(
            cluster.paths.clone(),
            cluster.control.relseg_size,
            cluster.control.checksums_enabled(),
            cluster.config.fsync,
            cluster.config.max_open_segments,
        )
    }

    /// Constructs a default manager over `paths` with 1 GiB (`RELSEG_SIZE`) segments.
    pub fn new(paths: PgDataPaths) -> Self {
        Self::with_options(paths, RELSEG_SIZE, true, true, 256)
    }

    /// Full constructor allowing custom `segment_blocks` (useful for fast multi-segment tests).
    pub fn with_options(
        paths: PgDataPaths,
        segment_blocks: u32,
        checksums_enabled: bool,
        fsync_enabled: bool,
        max_open_segments: usize,
    ) -> Self {
        assert!(segment_blocks > 0, "segment_blocks must be non-zero");
        Self {
            paths,
            segment_blocks,
            checksums_enabled,
            fsync_enabled,
            vfd_cache: Mutex::new(VfdPool::new(max_open_segments)),
            extend_lock: Mutex::new(()),
        }
    }

    #[inline]
    pub fn paths(&self) -> &PgDataPaths {
        &self.paths
    }

    #[inline]
    pub const fn segment_blocks(&self) -> u32 {
        self.segment_blocks
    }

    #[inline]
    pub const fn checksums_enabled(&self) -> bool {
        self.checksums_enabled
    }

    #[inline]
    const fn split_block(&self, block_num: BlockNumber) -> (u32, u64) {
        let seg_no = block_num / self.segment_blocks;
        let block_in_seg = (block_num % self.segment_blocks) as u64;
        (seg_no, block_in_seg * (BLCKSZ as u64))
    }

    /// Creates an empty segment 0 file for `(locator, fork)` if it does not already exist.
    pub fn create_fork(
        &self,
        locator: RelFileLocator,
        fork: ForkNumber,
    ) -> Result<(), StorageError> {
        let seg0_path = self.paths.relation_segment_path(locator, fork, 0)?;
        if let Some(parent) = seg0_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&seg0_path)?;

        let mut guard = self
            .vfd_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(
            SegmentKey {
                locator,
                fork,
                seg_no: 0,
            },
            Arc::new(file),
        );
        Ok(())
    }

    /// Returns `true` if segment 0 of `(locator, fork)` exists on disk.
    pub fn fork_exists(
        &self,
        locator: RelFileLocator,
        fork: ForkNumber,
    ) -> Result<bool, StorageError> {
        let seg0_path = self.paths.relation_segment_path(locator, fork, 0)?;
        Ok(seg0_path.exists())
    }

    /// Total number of 8 KB blocks currently allocated across all segments of `(locator, fork)`,
    /// matching PostgreSQL `mdnblocks`.
    pub fn nblocks(
        &self,
        locator: RelFileLocator,
        fork: ForkNumber,
    ) -> Result<BlockNumber, StorageError> {
        let mut total: u64 = 0;
        let mut seg_no: u32 = 0;

        loop {
            let path = self.paths.relation_segment_path(locator, fork, seg_no)?;
            let meta = match fs::metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == ErrorKind::NotFound => break,
                Err(e) => return Err(StorageError::Io(e)),
            };

            let len = meta.len();
            if !(len as usize).is_multiple_of(BLCKSZ) {
                return Err(StorageError::PageCorrupted {
                    reason: "relation segment file size is not a multiple of BLCKSZ (8192)",
                });
            }

            let seg_blocks = (len / (BLCKSZ as u64)) as u32;
            total += seg_blocks as u64;

            if seg_blocks < self.segment_blocks {
                break;
            }
            seg_no += 1;
        }

        Ok(total as BlockNumber)
    }

    /// Reads 8 KB block `block_num` into `out` via `pread` and verifies its page checksum.
    pub fn read_page(
        &self,
        locator: RelFileLocator,
        fork: ForkNumber,
        block_num: BlockNumber,
        out: &mut Page,
    ) -> Result<(), StorageError> {
        let (seg_no, byte_offset) = self.split_block(block_num);
        let file = match self.open_segment(locator, fork, seg_no, false) {
            Ok(f) => f,
            Err(StorageError::Io(e)) if e.kind() == ErrorKind::NotFound => {
                let total = self.nblocks(locator, fork)?;
                return Err(StorageError::BlockOutOfRange {
                    block_num,
                    total_blocks: total,
                });
            }
            Err(other) => return Err(other),
        };

        if let Err(e) = read_exact_at(&file, &mut out.bytes, byte_offset) {
            if e.kind() == ErrorKind::UnexpectedEof {
                let total = self.nblocks(locator, fork)?;
                return Err(StorageError::BlockOutOfRange {
                    block_num,
                    total_blocks: total,
                });
            }
            return Err(StorageError::Io(e));
        }

        out.verify_checksum(block_num, self.checksums_enabled)?;
        Ok(())
    }

    /// Stamps `pd_checksum` (when enabled) and writes `page` at an existing `block_num` via `pwrite`.
    pub fn write_page(
        &self,
        locator: RelFileLocator,
        fork: ForkNumber,
        block_num: BlockNumber,
        page: &mut Page,
    ) -> Result<(), StorageError> {
        let total = self.nblocks(locator, fork)?;
        if block_num >= total {
            return Err(StorageError::BlockOutOfRange {
                block_num,
                total_blocks: total,
            });
        }

        if self.checksums_enabled && !page.is_new_uninitialized() {
            page.set_checksum(block_num);
        }

        let (seg_no, byte_offset) = self.split_block(block_num);
        let file = self.open_segment(locator, fork, seg_no, false)?;
        write_all_at(&file, &page.bytes, byte_offset)?;
        Ok(())
    }

    /// Appends `page` as a new 8 KB block at the end of `(locator, fork)`, rolling over into
    /// `.1`, `.2`, ... segment files whenever `segment_blocks` is reached, and returns its [`BlockNumber`].
    pub fn extend_page(
        &self,
        locator: RelFileLocator,
        fork: ForkNumber,
        page: &mut Page,
    ) -> Result<BlockNumber, StorageError> {
        let _ext_guard = self
            .extend_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let block_num = self.nblocks(locator, fork)?;
        if self.checksums_enabled && !page.is_new_uninitialized() {
            page.set_checksum(block_num);
        }

        let (seg_no, byte_offset) = self.split_block(block_num);
        let file = self.open_segment(locator, fork, seg_no, true)?;
        write_all_at(&file, &page.bytes, byte_offset)?;
        Ok(block_num)
    }

    /// Ensures `(locator, fork)` has at least `target_blocks` blocks by extending with
    /// newly initialized pages produced by `init_fn`.
    pub fn extend_with<F>(
        &self,
        locator: RelFileLocator,
        fork: ForkNumber,
        target_blocks: BlockNumber,
        mut init_fn: F,
    ) -> Result<(), StorageError>
    where
        F: FnMut(BlockNumber) -> Page,
    {
        let _ext_guard = self
            .extend_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let mut cur = self.nblocks(locator, fork)?;
        while cur < target_blocks {
            let mut page = init_fn(cur);
            if self.checksums_enabled && !page.is_new_uninitialized() {
                page.set_checksum(cur);
            }
            let (seg_no, byte_offset) = self.split_block(cur);
            let file = self.open_segment(locator, fork, seg_no, true)?;
            write_all_at(&file, &page.bytes, byte_offset)?;
            cur += 1;
        }
        Ok(())
    }

    /// Flushes all open/existing segment files of `(locator, fork)` to stable storage (`fsync`).
    pub fn sync_fork(&self, locator: RelFileLocator, fork: ForkNumber) -> Result<(), StorageError> {
        if !self.fsync_enabled {
            return Ok(());
        }
        let mut seg_no = 0u32;
        loop {
            let path = self.paths.relation_segment_path(locator, fork, seg_no)?;
            if !path.exists() {
                break;
            }
            let file = self.open_segment(locator, fork, seg_no, false)?;
            file.sync_data()?;
            seg_no += 1;
        }
        Ok(())
    }

    /// Shrinks `(locator, fork)` down to `target_blocks` 8 KB blocks (`mdtruncate` in PostgreSQL),
    /// resizing the tail retained segment and unlinking any higher `.1`, `.2`, ... segment files.
    /// Segment 0 itself is retained as a 0-byte file when `target_blocks == 0`.
    pub fn truncate_fork(
        &self,
        locator: RelFileLocator,
        fork: ForkNumber,
        target_blocks: BlockNumber,
    ) -> Result<(), StorageError> {
        let _ext_guard = self
            .extend_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let current_blocks = self.nblocks(locator, fork)?;
        if target_blocks > current_blocks {
            return Err(StorageError::BlockOutOfRange {
                block_num: target_blocks,
                total_blocks: current_blocks,
            });
        }
        if target_blocks == current_blocks {
            return Ok(());
        }

        let (keep_last_seg, blocks_in_last_seg) = if target_blocks == 0 {
            (0u32, 0u32)
        } else {
            let last_blk = target_blocks - 1;
            let seg = last_blk / self.segment_blocks;
            let retain_in_seg = target_blocks - seg * self.segment_blocks;
            (seg, retain_in_seg)
        };

        let retained_file = self.open_segment(locator, fork, keep_last_seg, false)?;
        retained_file.set_len((blocks_in_last_seg as u64) * (BLCKSZ as u64))?;
        if self.fsync_enabled {
            retained_file.sync_data()?;
        }

        {
            let mut guard = self
                .vfd_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.invalidate_segments_after(locator, fork, keep_last_seg);
        }

        let mut drop_seg = keep_last_seg + 1;
        loop {
            let path = self.paths.relation_segment_path(locator, fork, drop_seg)?;
            match fs::remove_file(&path) {
                Ok(()) => drop_seg += 1,
                Err(e) if e.kind() == ErrorKind::NotFound => break,
                Err(e) => return Err(StorageError::Io(e)),
            }
        }

        Ok(())
    }

    /// Closes cached descriptors and deletes all segment files (`0, 1, ...`) of `(locator, fork)`.
    pub fn unlink_fork(
        &self,
        locator: RelFileLocator,
        fork: ForkNumber,
    ) -> Result<(), StorageError> {
        {
            let mut guard = self
                .vfd_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.invalidate_fork(locator, fork);
        }

        let mut seg_no = 0u32;
        loop {
            let path = self.paths.relation_segment_path(locator, fork, seg_no)?;
            match fs::remove_file(&path) {
                Ok(()) => seg_no += 1,
                Err(e) if e.kind() == ErrorKind::NotFound => break,
                Err(e) => return Err(StorageError::Io(e)),
            }
        }
        Ok(())
    }

    fn open_segment(
        &self,
        locator: RelFileLocator,
        fork: ForkNumber,
        seg_no: u32,
        create_if_missing: bool,
    ) -> Result<Arc<File>, StorageError> {
        let key = SegmentKey {
            locator,
            fork,
            seg_no,
        };

        {
            let mut guard = self
                .vfd_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(file) = guard.get(&key) {
                return Ok(file);
            }
        }

        let path = self.paths.relation_segment_path(locator, fork, seg_no)?;
        if create_if_missing && let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let file = OpenOptions::new()
            .create(create_if_missing)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        let arc_file = Arc::new(file);

        let mut guard = self
            .vfd_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.get(&key) {
            return Ok(existing);
        }
        guard.insert(key, Arc::clone(&arc_file));
        Ok(arc_file)
    }
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF during page pread",
                ));
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match file.write_at(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write whole page via pwrite",
                ));
            }
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
