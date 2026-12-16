//! Shared buffer descriptors (`BufferDesc` in PostgreSQL `buf_internals.h`).
//!
//! Each descriptor packs its reference count, usage count, and flag bits into one
//! 32-bit atomic `state` word exactly like PostgreSQL:
//!
//! ```text
//!  31                    22 21      18 17                         0
//! +------------------------+----------+----------------------------+
//! |         flags          |  usage   |          refcount          |
//! +------------------------+----------+----------------------------+
//! ```
//!
//! `BM_LOCKED` doubles as the per-buffer header spinlock that protects the tag and
//! multi-field state transitions; pin/unpin and dirtying use lock-free CAS loops that
//! merely wait while the header is locked.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};

use crate::tag::{BufferId, BufferTag};

pub(crate) const BUF_REFCOUNT_ONE: u32 = 1;
pub(crate) const BUF_REFCOUNT_MASK: u32 = (1 << 18) - 1;
pub(crate) const BUF_USAGECOUNT_SHIFT: u32 = 18;
pub(crate) const BUF_USAGECOUNT_ONE: u32 = 1 << BUF_USAGECOUNT_SHIFT;
pub(crate) const BUF_USAGECOUNT_MASK: u32 = 0b1111 << BUF_USAGECOUNT_SHIFT;
pub(crate) const BUF_FLAG_MASK: u32 = !(BUF_REFCOUNT_MASK | BUF_USAGECOUNT_MASK);

/// Maximum usage count a buffer can accumulate (`BM_MAX_USAGE_COUNT`).
pub const BM_MAX_USAGE_COUNT: u32 = 5;

/// Buffer header spinlock bit.
pub(crate) const BM_LOCKED: u32 = 1 << 22;
/// Page contents differ from disk.
pub(crate) const BM_DIRTY: u32 = 1 << 23;
/// Page contents are valid (read in or initialized).
pub(crate) const BM_VALID: u32 = 1 << 24;
/// The tag is assigned and present in the buffer mapping table.
pub(crate) const BM_TAG_VALID: u32 = 1 << 25;
/// A read or write of this buffer is underway.
pub(crate) const BM_IO_IN_PROGRESS: u32 = 1 << 26;
/// The previous I/O attempt on this buffer failed.
pub(crate) const BM_IO_ERROR: u32 = 1 << 27;
/// Dirtied again since the current write-out started.
pub(crate) const BM_JUST_DIRTIED: u32 = 1 << 28;
/// Must be written by the in-progress checkpoint.
pub(crate) const BM_CHECKPOINT_NEEDED: u32 = 1 << 30;

#[inline]
pub(crate) const fn refcount(state: u32) -> u32 {
    state & BUF_REFCOUNT_MASK
}

#[inline]
pub(crate) const fn usage_count(state: u32) -> u32 {
    (state & BUF_USAGECOUNT_MASK) >> BUF_USAGECOUNT_SHIFT
}

/// Point-in-time decoded copy of a descriptor's state word (diagnostics / tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferStateSnapshot {
    pub refcount: u32,
    pub usage_count: u32,
    pub dirty: bool,
    pub valid: bool,
    pub tag_valid: bool,
    pub io_in_progress: bool,
}

impl BufferStateSnapshot {
    pub(crate) const fn decode(state: u32) -> Self {
        Self {
            refcount: refcount(state),
            usage_count: usage_count(state),
            dirty: state & BM_DIRTY != 0,
            valid: state & BM_VALID != 0,
            tag_valid: state & BM_TAG_VALID != 0,
            io_in_progress: state & BM_IO_IN_PROGRESS != 0,
        }
    }
}

/// Per-frame header. The 8 KB page itself lives in the separate block arena
/// (`BufferBlocks`) guarded by its content lock.
#[derive(Debug)]
pub(crate) struct BufferDesc {
    pub(crate) id: BufferId,
    state: AtomicU32,
    /// Protected by `BM_LOCKED`; additionally immutable while any pin is held
    /// (changing it requires holding the only pin plus the header lock).
    tag: UnsafeCell<BufferTag>,
    io_lock: Mutex<()>,
    io_cv: Condvar,
}

// SAFETY: every field except `tag` is already `Sync`. `tag` is only written while the
// writer holds the `BM_LOCKED` header spinlock *and* is the sole pinner of the buffer,
// and is only read either under the header spinlock or while the reader holds a pin
// (which prevents any writer from passing the `refcount == 1` check). This mirrors the
// PostgreSQL invariant that a pinned buffer's tag cannot change.
unsafe impl Sync for BufferDesc {}

impl BufferDesc {
    pub(crate) fn new(id: BufferId) -> Self {
        Self {
            id,
            state: AtomicU32::new(0),
            tag: UnsafeCell::new(BufferTag::INVALID),
            io_lock: Mutex::new(()),
            io_cv: Condvar::new(),
        }
    }

    #[inline]
    pub(crate) fn load_state(&self) -> u32 {
        self.state.load(Ordering::Acquire)
    }

    /// Acquires the header spinlock (`LockBufHdr`), returning the state with `BM_LOCKED` set.
    pub(crate) fn lock_hdr(&self) -> u32 {
        let mut spins = 0u32;
        loop {
            let old = self.state.fetch_or(BM_LOCKED, Ordering::Acquire);
            if old & BM_LOCKED == 0 {
                return old | BM_LOCKED;
            }
            backoff(&mut spins);
        }
    }

    /// Publishes `state` and releases the header spinlock (`UnlockBufHdr`).
    #[inline]
    pub(crate) fn unlock_hdr(&self, state: u32) {
        debug_assert!(state & BM_LOCKED != 0, "unlock_hdr without header lock");
        self.state.store(state & !BM_LOCKED, Ordering::Release);
    }

    /// Spins until the header lock is free and returns the observed unlocked state
    /// (`WaitBufHdrUnlocked`).
    pub(crate) fn wait_hdr_unlocked(&self) -> u32 {
        let mut spins = 0u32;
        loop {
            let st = self.state.load(Ordering::Acquire);
            if st & BM_LOCKED == 0 {
                return st;
            }
            backoff(&mut spins);
        }
    }

    /// Lock-free CAS loop applying `f` to the unlocked state word. Returns the new state.
    pub(crate) fn update_state(&self, mut f: impl FnMut(u32) -> u32) -> u32 {
        let mut old = self.state.load(Ordering::Relaxed);
        loop {
            if old & BM_LOCKED != 0 {
                old = self.wait_hdr_unlocked();
            }
            let new = f(old);
            match self
                .state
                .compare_exchange_weak(old, new, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return new,
                Err(actual) => old = actual,
            }
        }
    }

    /// Reads the tag. Caller must hold the header lock or a pin on this buffer.
    #[inline]
    pub(crate) fn tag(&self) -> BufferTag {
        // SAFETY: per the type-level invariant, callers hold either the header spinlock
        // or a pin, both of which exclude concurrent writers of `tag`.
        unsafe { *self.tag.get() }
    }

    /// Overwrites the tag. Caller must hold the header lock *and* be the only pinner
    /// (or the buffer must be unreachable from the mapping table and unpinned by others).
    #[inline]
    pub(crate) fn set_tag_locked(&self, tag: BufferTag) {
        // SAFETY: the caller holds `BM_LOCKED` and the sole pin, so no reader can be
        // inspecting the tag concurrently (readers need the lock or a pin).
        unsafe { *self.tag.get() = tag }
    }

    /// Blocks until `BM_IO_IN_PROGRESS` clears (`WaitIO`).
    pub(crate) fn wait_io(&self) {
        let mut guard = self.io_lock.lock().unwrap_or_else(PoisonError::into_inner);
        while self.load_state() & BM_IO_IN_PROGRESS != 0 {
            guard = self
                .io_cv
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Wakes every thread blocked in [`Self::wait_io`]. Must be called *after* the
    /// `BM_IO_IN_PROGRESS` bit has been cleared.
    pub(crate) fn wake_io_waiters(&self) {
        drop(self.io_lock.lock().unwrap_or_else(PoisonError::into_inner));
        self.io_cv.notify_all();
    }
}

#[inline]
fn backoff(spins: &mut u32) {
    *spins += 1;
    if *spins < 64 {
        std::hint::spin_loop();
    } else {
        std::thread::yield_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_word_layout_matches_postgres() {
        assert_eq!(BUF_REFCOUNT_MASK, 0x3_FFFF);
        assert_eq!(BUF_USAGECOUNT_MASK, 0x3C_0000);
        assert_eq!(BM_LOCKED, 1 << 22);
        assert_eq!(BUF_FLAG_MASK & BUF_REFCOUNT_MASK, 0);
        assert_eq!(BUF_FLAG_MASK & BUF_USAGECOUNT_MASK, 0);
        const {
            assert!(BM_MAX_USAGE_COUNT < (BUF_USAGECOUNT_MASK >> BUF_USAGECOUNT_SHIFT));
        }

        let st = 3 * BUF_REFCOUNT_ONE + 4 * BUF_USAGECOUNT_ONE + BM_DIRTY + BM_VALID;
        assert_eq!(refcount(st), 3);
        assert_eq!(usage_count(st), 4);
        let snap = BufferStateSnapshot::decode(st);
        assert!(snap.dirty && snap.valid && !snap.tag_valid);
    }

    #[test]
    fn header_lock_round_trip() {
        let d = BufferDesc::new(0);
        let st = d.lock_hdr();
        assert!(st & BM_LOCKED != 0);
        d.unlock_hdr(st | BM_VALID);
        assert_eq!(d.load_state(), BM_VALID);
        let new = d.update_state(|s| s + BUF_REFCOUNT_ONE);
        assert_eq!(refcount(new), 1);
    }
}
