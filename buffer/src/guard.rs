//! RAII handles for pinned buffers and their content locks.
//!
//! * [`PinnedBuffer`] — a pin (`ReadBuffer` … `ReleaseBuffer`). While it lives, the
//!   frame cannot be evicted or retagged.
//! * [`BufferReadGuard`] / [`BufferWriteGuard`] — the buffer content lock in share /
//!   exclusive mode (`LockBuffer(BUFFER_LOCK_SHARE | BUFFER_LOCK_EXCLUSIVE)`).

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::{RwLockReadGuard, RwLockWriteGuard};

use lokey_common::BlockNumber;
use lokey_storage::Page;

use crate::desc::{BM_DIRTY, BM_JUST_DIRTIED, BufferDesc};
use crate::manager::BufferPool;
use crate::tag::{BufferId, BufferTag};

/// A pinned shared buffer. Dropping it unpins the frame (`ReleaseBuffer`).
pub struct PinnedBuffer<'a> {
    pool: &'a BufferPool,
    id: BufferId,
}

impl<'a> PinnedBuffer<'a> {
    /// Wraps a pin the caller has already acquired on `id`.
    #[inline]
    pub(crate) fn new(pool: &'a BufferPool, id: BufferId) -> Self {
        Self { pool, id }
    }

    /// Frame index inside the pool.
    #[inline]
    pub fn id(&self) -> BufferId {
        self.id
    }

    /// Disk block this buffer holds (stable for the lifetime of the pin).
    #[inline]
    pub fn tag(&self) -> BufferTag {
        self.pool.desc(self.id).tag()
    }

    #[inline]
    pub fn block_number(&self) -> BlockNumber {
        self.tag().block
    }

    /// Acquires the content lock in share mode.
    pub fn read(&self) -> BufferReadGuard<'_> {
        BufferReadGuard {
            desc: self.pool.desc(self.id),
            page: self.pool.read_block(self.id),
        }
    }

    /// Acquires the content lock in exclusive mode.
    pub fn write(&self) -> BufferWriteGuard<'_> {
        BufferWriteGuard {
            desc: self.pool.desc(self.id),
            page: self.pool.write_block(self.id),
        }
    }
}

impl Clone for PinnedBuffer<'_> {
    /// Takes an additional pin on the same frame (`IncrBufferRefCount`).
    fn clone(&self) -> Self {
        self.pool.incr_ref_count(self.id);
        Self {
            pool: self.pool,
            id: self.id,
        }
    }
}

impl Drop for PinnedBuffer<'_> {
    fn drop(&mut self) {
        self.pool.unpin_buffer(self.id);
    }
}

impl fmt::Debug for PinnedBuffer<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedBuffer")
            .field("id", &self.id)
            .field("tag", &self.tag())
            .finish()
    }
}

/// Share-mode content lock on a pinned buffer.
#[derive(Debug)]
pub struct BufferReadGuard<'b> {
    desc: &'b BufferDesc,
    page: RwLockReadGuard<'b, Page>,
}

impl BufferReadGuard<'_> {
    /// Marks the buffer dirty for a non-critical change such as a hint bit
    /// (`MarkBufferDirtyHint`).
    pub fn mark_dirty_hint(&self) {
        mark_dirty(self.desc);
    }
}

impl Deref for BufferReadGuard<'_> {
    type Target = Page;

    fn deref(&self) -> &Page {
        &self.page
    }
}

/// Exclusive-mode content lock on a pinned buffer.
#[derive(Debug)]
pub struct BufferWriteGuard<'b> {
    desc: &'b BufferDesc,
    page: RwLockWriteGuard<'b, Page>,
}

impl BufferWriteGuard<'_> {
    /// Marks the buffer dirty after modifying it (`MarkBufferDirty`). The page will be
    /// written back on eviction, by the background writer, or at the next checkpoint.
    pub fn mark_dirty(&self) {
        mark_dirty(self.desc);
    }
}

impl Deref for BufferWriteGuard<'_> {
    type Target = Page;

    fn deref(&self) -> &Page {
        &self.page
    }
}

impl DerefMut for BufferWriteGuard<'_> {
    fn deref_mut(&mut self) -> &mut Page {
        &mut self.page
    }
}

fn mark_dirty(desc: &BufferDesc) {
    desc.update_state(|old| old | BM_DIRTY | BM_JUST_DIRTIED);
}
