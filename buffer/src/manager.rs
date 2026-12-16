//! The shared buffer manager (`bufmgr.c`), layered directly on [`MdStorageManager`].
//!
//! ```text
//!  read_buffer(rel, fork, blk)
//!        │
//!        ▼
//!  BufTable lookup ──hit──► PinBuffer (refcount++, usage_count++) ──► PinnedBuffer
//!        │ miss
//!        ▼
//!  StrategyGetBuffer (ring → free list → clock sweep)
//!        │ victim (unpinned, usage_count == 0)
//!        ▼
//!  dirty? ── yes ──► XLogFlush(pd_lsn) ──► smgr.write_page
//!        │
//!        ▼
//!  remove old tag, insert new tag ──► smgr.read_page ──► BM_VALID ──► PinnedBuffer
//! ```

use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};

use lokey_common::{BlockNumber, ForkNumber, RelFileLocator};
use lokey_storage::{BLCKSZ, MdStorageManager, Page, PgConfig};

use crate::desc::{
    BM_CHECKPOINT_NEEDED, BM_DIRTY, BM_IO_ERROR, BM_IO_IN_PROGRESS, BM_JUST_DIRTIED, BM_LOCKED,
    BM_MAX_USAGE_COUNT, BM_TAG_VALID, BM_VALID, BUF_FLAG_MASK, BUF_REFCOUNT_ONE,
    BUF_USAGECOUNT_MASK, BUF_USAGECOUNT_ONE, BufferDesc, BufferStateSnapshot, refcount,
    usage_count,
};
use crate::error::BufferError;
use crate::freelist::{BufferAccessStrategy, BufferAccessStrategyType, StrategyControl};
use crate::guard::PinnedBuffer;
use crate::table::BufTable;
use crate::tag::{BufferId, BufferTag};
use crate::wal::{NoopWal, WalFlusher};

/// How [`BufferPool::read_buffer_extended`] fills a buffer on a miss (`ReadBufferMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReadBufferMode {
    /// Read the block from disk and verify its checksum (`RBM_NORMAL`).
    #[default]
    Normal,
    /// Don't read; hand back an all-zero page for the caller to initialize (`RBM_ZERO`),
    /// e.g. during WAL redo of a full-page image.
    Zero,
}

/// Cumulative buffer-pool counters (`pg_stat_io`-style).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BufferPoolStats {
    /// Requests satisfied by a block already resident in the pool.
    pub hits: u64,
    /// Blocks read from disk through the storage manager.
    pub reads: u64,
    /// Dirty blocks written back through the storage manager.
    pub writes: u64,
    /// Valid frames evicted to make room for another block.
    pub evictions: u64,
    /// Blocks appended to relations via [`BufferPool::extend_buffer`].
    pub extends: u64,
}

#[derive(Debug, Default)]
struct Stats {
    hits: AtomicU64,
    reads: AtomicU64,
    writes: AtomicU64,
    evictions: AtomicU64,
    extends: AtomicU64,
}

impl Stats {
    #[inline]
    fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// PostgreSQL-style shared buffer pool.
///
/// * `descs` — `BufferDescriptors`: per-frame tag + atomic state word.
/// * `blocks` — `BufferBlocks`: contiguous arena of 8 KB pages, each behind its
///   content lock (`BufferDescriptorGetContentLock`).
/// * `table` — partitioned buffer mapping table (`BufferTag → BufferId`).
/// * `strategy` — clock-sweep replacement policy and free list.
pub struct BufferPool {
    nbuffers: u32,
    descs: Box<[BufferDesc]>,
    blocks: Box<[RwLock<Page>]>,
    table: BufTable,
    strategy: StrategyControl,
    smgr: Arc<MdStorageManager>,
    wal: Arc<dyn WalFlusher>,
    /// Forks written since the last checkpoint that still need `fsync`
    /// (the checkpointer's `pendingOps` table).
    pending_sync: Mutex<HashSet<(RelFileLocator, ForkNumber)>>,
    stats: Stats,
}

impl fmt::Debug for BufferPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufferPool")
            .field("nbuffers", &self.nbuffers)
            .field("mapped", &self.table.len())
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl BufferPool {
    /// Creates a pool of `nbuffers` 8 KB frames over `smgr` with no WAL enforcement.
    pub fn new(smgr: Arc<MdStorageManager>, nbuffers: usize) -> Self {
        Self::with_wal(smgr, nbuffers, Arc::new(NoopWal))
    }

    /// Sizes the pool from `shared_buffers` in `postgresql.conf`.
    pub fn from_config(smgr: Arc<MdStorageManager>, config: &PgConfig) -> Self {
        Self::new(smgr, (config.shared_buffers_bytes / BLCKSZ).max(16))
    }

    /// Creates a pool whose page write-outs first flush WAL through `wal`.
    pub fn with_wal(
        smgr: Arc<MdStorageManager>,
        nbuffers: usize,
        wal: Arc<dyn WalFlusher>,
    ) -> Self {
        assert!(nbuffers > 0, "buffer pool needs at least one frame");
        let n = u32::try_from(nbuffers).expect("nbuffers fits in u32");
        let descs = (0..n).map(BufferDesc::new).collect();
        let blocks = (0..n)
            .map(|_| {
                RwLock::new(Page {
                    bytes: [0u8; BLCKSZ],
                })
            })
            .collect();
        Self {
            nbuffers: n,
            descs,
            blocks,
            table: BufTable::new(nbuffers),
            strategy: StrategyControl::new(n),
            smgr,
            wal,
            pending_sync: Mutex::new(HashSet::new()),
            stats: Stats::default(),
        }
    }

    #[inline]
    pub fn nbuffers(&self) -> usize {
        self.nbuffers as usize
    }

    #[inline]
    pub fn smgr(&self) -> &Arc<MdStorageManager> {
        &self.smgr
    }

    pub fn stats(&self) -> BufferPoolStats {
        BufferPoolStats {
            hits: self.stats.hits.load(Ordering::Relaxed),
            reads: self.stats.reads.load(Ordering::Relaxed),
            writes: self.stats.writes.load(Ordering::Relaxed),
            evictions: self.stats.evictions.load(Ordering::Relaxed),
            extends: self.stats.extends.load(Ordering::Relaxed),
        }
    }

    /// Creates a ring-buffer strategy for a bulk operation (`GetAccessStrategy`).
    pub fn access_strategy(&self, btype: BufferAccessStrategyType) -> Option<BufferAccessStrategy> {
        BufferAccessStrategy::new(btype, self.nbuffers())
    }

    /// Returns the frame currently holding `tag`, if any (diagnostics).
    pub fn lookup(&self, tag: &BufferTag) -> Option<BufferId> {
        self.table.read(tag).get(tag).copied()
    }

    /// Decoded state of frame `id` (diagnostics).
    pub fn buffer_state(&self, id: BufferId) -> BufferStateSnapshot {
        BufferStateSnapshot::decode(self.descs[id as usize].load_state())
    }

    // ------------------------------------------------------------------
    // Reading and extending
    // ------------------------------------------------------------------

    /// Pins block `block` of `(rlocator, fork)`, reading it from disk on a miss (`ReadBuffer`).
    pub fn read_buffer(
        &self,
        rlocator: RelFileLocator,
        fork: ForkNumber,
        block: BlockNumber,
    ) -> Result<PinnedBuffer<'_>, BufferError> {
        self.read_buffer_extended(rlocator, fork, block, ReadBufferMode::Normal, None)
    }

    /// Full-featured read (`ReadBufferExtended`) with a fill mode and optional ring strategy.
    pub fn read_buffer_extended(
        &self,
        rlocator: RelFileLocator,
        fork: ForkNumber,
        block: BlockNumber,
        mode: ReadBufferMode,
        strategy: Option<&mut BufferAccessStrategy>,
    ) -> Result<PinnedBuffer<'_>, BufferError> {
        let tag = BufferTag::new(rlocator, fork, block);
        let id = self.buffer_alloc(tag, strategy)?;
        // From here on the pin is released automatically on every error path.
        let pinned = PinnedBuffer::new(self, id);
        let desc = self.desc(id);

        if desc.load_state() & BM_VALID != 0 || !self.start_buffer_io(desc, true) {
            Stats::bump(&self.stats.hits);
            return Ok(pinned);
        }

        let result = {
            let mut page = self.write_block(id);
            match mode {
                ReadBufferMode::Normal => self.smgr.read_page(rlocator, fork, block, &mut page),
                ReadBufferMode::Zero => {
                    page.bytes.fill(0);
                    Ok(())
                }
            }
        };

        match result {
            Ok(()) => {
                if mode == ReadBufferMode::Normal {
                    Stats::bump(&self.stats.reads);
                }
                self.terminate_buffer_io(desc, false, BM_VALID);
                Ok(pinned)
            }
            Err(err) => {
                self.abort_buffer_io(desc);
                Err(err.into())
            }
        }
    }

    /// Appends a new zero-filled block to `(rlocator, fork)` and returns it pinned
    /// (`ExtendBufferedRel`). Callers initialize it under the exclusive content lock
    /// and mark it dirty.
    pub fn extend_buffer(
        &self,
        rlocator: RelFileLocator,
        fork: ForkNumber,
        strategy: Option<&mut BufferAccessStrategy>,
    ) -> Result<PinnedBuffer<'_>, BufferError> {
        let has_strategy = strategy.is_some();
        let victim = self.get_victim_buffer(strategy)?;
        let victim_pin = PinnedBuffer::new(self, victim);
        self.write_block(victim).bytes.fill(0);

        // The storage manager serializes extensions, so `block` is unique to us.
        let mut zero = Box::new(Page {
            bytes: [0u8; BLCKSZ],
        });
        let block = self.smgr.extend_page(rlocator, fork, &mut zero)?;
        Stats::bump(&self.stats.extends);
        let tag = BufferTag::new(rlocator, fork, block);

        let mut part = self.table.write(&tag);
        if let Some(&existing) = part.get(&tag) {
            // Another backend already pulled the brand-new block in (it read zeros from
            // disk). Share its frame and give ours back.
            self.pin_buffer(existing, has_strategy);
            drop(part);
            drop(victim_pin);
            self.strategy.free_buffer(victim);
            let pinned = PinnedBuffer::new(self, existing);
            let desc = self.desc(existing);
            if desc.load_state() & BM_VALID == 0 && self.start_buffer_io(desc, true) {
                self.write_block(existing).bytes.fill(0);
                self.terminate_buffer_io(desc, false, BM_VALID);
            }
            return Ok(pinned);
        }

        part.insert(tag, victim);
        let desc = self.desc(victim);
        let mut st = desc.lock_hdr();
        desc.set_tag_locked(tag);
        st &= !(BUF_FLAG_MASK | BUF_USAGECOUNT_MASK);
        st |= BM_LOCKED | BM_TAG_VALID | BM_VALID | BUF_USAGECOUNT_ONE;
        desc.unlock_hdr(st);
        drop(part);
        Ok(victim_pin)
    }

    /// Finds or allocates a frame for `tag` and returns it pinned (`BufferAlloc`).
    /// The frame may not be `BM_VALID` yet; the caller performs the read I/O.
    fn buffer_alloc(
        &self,
        tag: BufferTag,
        strategy: Option<&mut BufferAccessStrategy>,
    ) -> Result<BufferId, BufferError> {
        let has_strategy = strategy.is_some();
        {
            let part = self.table.read(&tag);
            if let Some(&id) = part.get(&tag) {
                // Pin while holding the partition lock so the frame cannot be evicted
                // and retagged between lookup and pin.
                self.pin_buffer(id, has_strategy);
                return Ok(id);
            }
        }

        // Miss: obtain a clean, untagged, pinned victim frame. No mapping lock is held
        // while we possibly write out a dirty page.
        let victim = self.get_victim_buffer(strategy)?;

        let mut part = self.table.write(&tag);
        if let Some(&existing) = part.get(&tag) {
            // Lost the race: someone else loaded the block meanwhile.
            self.pin_buffer(existing, has_strategy);
            drop(part);
            self.unpin_buffer(victim);
            self.strategy.free_buffer(victim);
            return Ok(existing);
        }

        part.insert(tag, victim);
        let desc = self.desc(victim);
        let mut st = desc.lock_hdr();
        desc.set_tag_locked(tag);
        st &= !(BUF_FLAG_MASK | BUF_USAGECOUNT_MASK);
        st |= BM_LOCKED | BM_TAG_VALID | BUF_USAGECOUNT_ONE;
        desc.unlock_hdr(st);
        Ok(victim)
    }

    /// Runs the replacement policy until it yields a frame that is pinned by us alone,
    /// clean, and removed from the mapping table (`GetVictimBuffer`).
    fn get_victim_buffer(
        &self,
        mut strategy: Option<&mut BufferAccessStrategy>,
    ) -> Result<BufferId, BufferError> {
        loop {
            let victim = self
                .strategy
                .get_buffer(&self.descs, strategy.as_deref_mut())?;
            let id = victim.id;
            let desc = self.desc(id);
            // Pin while the header lock from the sweep is still held.
            desc.unlock_hdr(victim.state + BUF_REFCOUNT_ONE);

            if desc.load_state() & BM_DIRTY != 0 {
                // Never block on a content lock here: if someone holds it exclusively,
                // just pick another victim.
                let page = match self.blocks[id as usize].try_read() {
                    Ok(guard) => guard,
                    Err(TryLockError::Poisoned(p)) => p.into_inner(),
                    Err(TryLockError::WouldBlock) => {
                        self.unpin_buffer(id);
                        continue;
                    }
                };

                // Bulk reads prefer recycling a different frame over forcing a WAL flush.
                if victim.from_ring
                    && let Some(ring) = strategy.as_deref_mut()
                    && self.wal.needs_flush(page.header().pd_lsn)
                    && ring.reject_buffer(id, victim.from_ring)
                {
                    drop(page);
                    self.unpin_buffer(id);
                    continue;
                }

                if let Err(err) = self.flush_buffer_locked(id, page) {
                    self.unpin_buffer(id);
                    return Err(err);
                }
            }

            if desc.load_state() & BM_TAG_VALID != 0 {
                if !self.invalidate_victim_buffer(desc) {
                    // Re-pinned or re-dirtied by someone else; try another frame.
                    self.unpin_buffer(id);
                    continue;
                }
                Stats::bump(&self.stats.evictions);
            }
            return Ok(id);
        }
    }

    /// Removes a pinned victim's old identity from the mapping table, provided nobody
    /// else pinned or dirtied it in the meantime (`InvalidateVictimBuffer`).
    fn invalidate_victim_buffer(&self, desc: &BufferDesc) -> bool {
        let old_tag = desc.tag();
        let mut part = self.table.write(&old_tag);
        let mut st = desc.lock_hdr();
        if refcount(st) != 1 || st & BM_DIRTY != 0 {
            desc.unlock_hdr(st);
            return false;
        }
        desc.set_tag_locked(BufferTag::INVALID);
        st &= !(BUF_FLAG_MASK | BUF_USAGECOUNT_MASK);
        desc.unlock_hdr(st | BM_LOCKED);
        part.remove(&old_tag);
        true
    }

    // ------------------------------------------------------------------
    // Pinning
    // ------------------------------------------------------------------

    /// `PinBuffer`: increments the refcount and bumps the usage count (to at most
    /// [`BM_MAX_USAGE_COUNT`]; ring-strategy accesses only lift it to 1 so bulk scans
    /// cannot make pages look hot). Returns whether the buffer is `BM_VALID`.
    pub(crate) fn pin_buffer(&self, id: BufferId, has_strategy: bool) -> bool {
        let st = self.desc(id).update_state(|old| {
            let mut new = old + BUF_REFCOUNT_ONE;
            let usage = usage_count(old);
            if (!has_strategy && usage < BM_MAX_USAGE_COUNT) || (has_strategy && usage == 0) {
                new += BUF_USAGECOUNT_ONE;
            }
            new
        });
        st & BM_VALID != 0
    }

    /// Adds another reference to an already-pinned buffer without touching its usage
    /// count (`IncrBufferRefCount`).
    pub(crate) fn incr_ref_count(&self, id: BufferId) {
        self.desc(id).update_state(|old| old + BUF_REFCOUNT_ONE);
    }

    /// `UnpinBuffer`.
    pub(crate) fn unpin_buffer(&self, id: BufferId) {
        self.desc(id).update_state(|old| {
            debug_assert!(refcount(old) > 0, "unpinning an unpinned buffer");
            old - BUF_REFCOUNT_ONE
        });
    }

    // ------------------------------------------------------------------
    // I/O state machine
    // ------------------------------------------------------------------

    /// `StartBufferIO`: waits out any I/O in progress, then claims the buffer for a read
    /// (`for_input`) or write. Returns `false` if the I/O is no longer needed.
    fn start_buffer_io(&self, desc: &BufferDesc, for_input: bool) -> bool {
        let mut st;
        loop {
            st = desc.lock_hdr();
            if st & BM_IO_IN_PROGRESS == 0 {
                break;
            }
            desc.unlock_hdr(st);
            desc.wait_io();
        }
        let done = if for_input {
            st & BM_VALID != 0
        } else {
            st & BM_DIRTY == 0
        };
        if done {
            desc.unlock_hdr(st);
            return false;
        }
        st |= BM_IO_IN_PROGRESS;
        if !for_input {
            // Any re-dirtying from now on must keep the buffer dirty after the write.
            st &= !BM_JUST_DIRTIED;
        }
        desc.unlock_hdr(st);
        true
    }

    /// `TerminateBufferIO`.
    fn terminate_buffer_io(&self, desc: &BufferDesc, clear_dirty: bool, set_flags: u32) {
        let mut st = desc.lock_hdr();
        st &= !(BM_IO_IN_PROGRESS | BM_IO_ERROR);
        if clear_dirty && st & BM_JUST_DIRTIED == 0 {
            st &= !(BM_DIRTY | BM_CHECKPOINT_NEEDED);
        }
        st |= set_flags;
        desc.unlock_hdr(st);
        desc.wake_io_waiters();
    }

    /// `AbortBufferIO`: leaves the buffer invalid / still dirty and flags the failure.
    fn abort_buffer_io(&self, desc: &BufferDesc) {
        let mut st = desc.lock_hdr();
        st &= !BM_IO_IN_PROGRESS;
        st |= BM_IO_ERROR;
        desc.unlock_hdr(st);
        desc.wake_io_waiters();
    }

    // ------------------------------------------------------------------
    // Writing
    // ------------------------------------------------------------------

    /// `FlushBuffer`: writes a pinned buffer whose content lock is held in share mode.
    /// The page is copied so the content lock is released before the actual I/O;
    /// `BM_JUST_DIRTIED` catches modifications made while the write is in flight.
    fn flush_buffer_locked(
        &self,
        id: BufferId,
        page: RwLockReadGuard<'_, Page>,
    ) -> Result<bool, BufferError> {
        let desc = self.desc(id);
        if !self.start_buffer_io(desc, false) {
            return Ok(false);
        }
        let mut copy = Box::new(page.clone());
        drop(page);

        // WAL-before-data: the log describing this page must be durable first.
        if let Err(err) = self.wal.flush(copy.header().pd_lsn) {
            self.abort_buffer_io(desc);
            return Err(BufferError::WalFlush(err));
        }

        let tag = desc.tag();
        if let Err(err) = self
            .smgr
            .write_page(tag.rlocator, tag.fork, tag.block, &mut copy)
        {
            self.abort_buffer_io(desc);
            return Err(err.into());
        }
        Stats::bump(&self.stats.writes);
        self.pending_sync
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((tag.rlocator, tag.fork));
        self.terminate_buffer_io(desc, true, 0);
        Ok(true)
    }

    /// Writes `buf` to disk if it is dirty. Returns `true` if a write was issued.
    ///
    /// Must not be called while the caller holds `buf`'s exclusive content lock.
    pub fn flush_buffer(&self, buf: &PinnedBuffer<'_>) -> Result<bool, BufferError> {
        let id = buf.id();
        self.flush_buffer_locked(id, self.read_block(id))
    }

    /// `SyncOneBuffer`: pins and writes frame `id` if valid and dirty.
    /// `skip_recently_used` limits it to reclaimable frames (background writer);
    /// `checkpoint_only` limits it to frames tagged by the current checkpoint.
    fn sync_one_buffer(
        &self,
        id: BufferId,
        skip_recently_used: bool,
        checkpoint_only: bool,
    ) -> Result<bool, BufferError> {
        let desc = self.desc(id);
        let st = desc.lock_hdr();
        let wanted = st & (BM_VALID | BM_DIRTY) == (BM_VALID | BM_DIRTY)
            && (!checkpoint_only || st & BM_CHECKPOINT_NEEDED != 0)
            && (!skip_recently_used || (refcount(st) == 0 && usage_count(st) == 0));
        if !wanted {
            desc.unlock_hdr(st);
            return Ok(false);
        }
        desc.unlock_hdr(st + BUF_REFCOUNT_ONE);
        let result = self.flush_buffer_locked(id, self.read_block(id));
        self.unpin_buffer(id);
        result
    }

    /// Writes every dirty buffer of `rlocator` (all forks) (`FlushRelationBuffers`).
    pub fn flush_relation_buffers(&self, rlocator: RelFileLocator) -> Result<usize, BufferError> {
        let mut written = 0;
        for id in 0..self.nbuffers {
            let desc = self.desc(id);
            let st = desc.lock_hdr();
            let matches = st & BM_TAG_VALID != 0 && desc.tag().rlocator == rlocator;
            desc.unlock_hdr(st);
            if matches && self.sync_one_buffer(id, false, false)? {
                written += 1;
            }
        }
        Ok(written)
    }

    /// Checkpoint (`BufferSync` + `ProcessSyncRequests`): marks every dirty buffer
    /// `BM_CHECKPOINT_NEEDED`, writes them in physical file order, then `fsync`s every
    /// fork written since the previous checkpoint. Returns the number of pages written.
    pub fn checkpoint(&self) -> Result<usize, BufferError> {
        let mut to_write = Vec::new();
        for id in 0..self.nbuffers {
            let desc = self.desc(id);
            let mut st = desc.lock_hdr();
            if st & (BM_VALID | BM_DIRTY) == (BM_VALID | BM_DIRTY) {
                st |= BM_CHECKPOINT_NEEDED;
                to_write.push((desc.tag(), id));
            }
            desc.unlock_hdr(st);
        }
        to_write.sort_unstable_by_key(|(tag, _)| tag.sort_key());

        let mut written = 0;
        for &(_, id) in &to_write {
            if self.sync_one_buffer(id, false, true)? {
                written += 1;
            }
        }

        let forks: Vec<_> = self
            .pending_sync
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain()
            .collect();
        for (rlocator, fork) in forks {
            self.smgr.sync_fork(rlocator, fork)?;
        }
        Ok(written)
    }

    /// One background-writer LRU pass (`BgBufferSync`, simplified): starting at the
    /// clock hand, cleans up to `max_pages` dirty frames that the sweep is about to
    /// reclaim (unpinned, `usage_count == 0`), so backends find clean victims.
    pub fn bgwriter_lru_scan(&self, max_pages: usize) -> Result<usize, BufferError> {
        let (start, _passes, _allocs) = self.strategy.sync_start();
        let mut written = 0;
        for i in 0..self.nbuffers {
            if written >= max_pages {
                break;
            }
            let id = (start + i) % self.nbuffers;
            if self.sync_one_buffer(id, true, false)? {
                written += 1;
            }
        }
        Ok(written)
    }

    // ------------------------------------------------------------------
    // Invalidation (truncate / drop)
    // ------------------------------------------------------------------

    /// Discards, *without writing*, every buffer of `(rlocator, fork)` at or beyond
    /// `first_block` (`DropRelationBuffers`). Fails if one of them is pinned.
    pub fn drop_relation_buffers(
        &self,
        rlocator: RelFileLocator,
        fork: ForkNumber,
        first_block: BlockNumber,
    ) -> Result<(), BufferError> {
        for id in 0..self.nbuffers {
            let desc = self.desc(id);
            let st = desc.lock_hdr();
            let tag = desc.tag();
            let matches = st & BM_TAG_VALID != 0 && tag.matches_from(rlocator, fork, first_block);
            desc.unlock_hdr(st);
            if matches {
                self.invalidate_buffer(desc, tag)?;
            }
        }
        Ok(())
    }

    /// `InvalidateBuffer`: removes an unpinned frame from the pool and frees it.
    fn invalidate_buffer(&self, desc: &BufferDesc, old_tag: BufferTag) -> Result<(), BufferError> {
        loop {
            let mut part = self.table.write(&old_tag);
            let mut st = desc.lock_hdr();
            if st & BM_TAG_VALID == 0 || desc.tag() != old_tag {
                // Already evicted and possibly reused for another block.
                desc.unlock_hdr(st);
                return Ok(());
            }
            if refcount(st) != 0 {
                desc.unlock_hdr(st);
                if st & BM_IO_IN_PROGRESS != 0 {
                    drop(part);
                    desc.wait_io();
                    continue;
                }
                return Err(BufferError::BufferPinned(old_tag));
            }
            desc.set_tag_locked(BufferTag::INVALID);
            st &= !(BUF_FLAG_MASK | BUF_USAGECOUNT_MASK);
            desc.unlock_hdr(st | BM_LOCKED);
            part.remove(&old_tag);
            drop(part);
            self.strategy.free_buffer(desc.id);
            return Ok(());
        }
    }

    /// Drops cached blocks past `nblocks` and truncates the fork on disk (`smgrtruncate`).
    pub fn truncate_relation(
        &self,
        rlocator: RelFileLocator,
        fork: ForkNumber,
        nblocks: BlockNumber,
    ) -> Result<(), BufferError> {
        self.drop_relation_buffers(rlocator, fork, nblocks)?;
        self.smgr.truncate_fork(rlocator, fork, nblocks)?;
        Ok(())
    }

    /// Drops every cached block of the fork and deletes its segment files (`smgrunlink`).
    pub fn unlink_relation(
        &self,
        rlocator: RelFileLocator,
        fork: ForkNumber,
    ) -> Result<(), BufferError> {
        self.drop_relation_buffers(rlocator, fork, 0)?;
        self.pending_sync
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(rlocator, fork));
        self.smgr.unlink_fork(rlocator, fork)?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Accessors used by guards
    // ------------------------------------------------------------------

    #[inline]
    pub(crate) fn desc(&self, id: BufferId) -> &BufferDesc {
        &self.descs[id as usize]
    }

    pub(crate) fn read_block(&self, id: BufferId) -> RwLockReadGuard<'_, Page> {
        self.blocks[id as usize]
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn write_block(&self, id: BufferId) -> RwLockWriteGuard<'_, Page> {
        self.blocks[id as usize]
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
