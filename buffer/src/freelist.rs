//! Buffer replacement policy (`freelist.c`): free list, clock sweep, and ring strategies.
//!
//! PostgreSQL picks eviction victims with a **clock sweep** over every shared buffer:
//!
//! 1. A shared `next_victim_buffer` hand advances one frame per tick (atomically, so
//!    many backends sweep concurrently). Each full revolution bumps `complete_passes`.
//! 2. A pinned frame (`refcount > 0`) is skipped.
//! 3. An unpinned frame with `usage_count > 0` gets its usage count decremented and is
//!    skipped ("second chance"); every successful pin bumps the count again, up to
//!    [`BM_MAX_USAGE_COUNT`](crate::desc::BM_MAX_USAGE_COUNT) = 5.
//! 4. The first unpinned frame found with `usage_count == 0` becomes the victim.
//! 5. If the hand passes `NBuffers` frames in a row that are all pinned, the pool is
//!    exhausted and `"no unpinned buffers available"` is raised.
//!
//! Before sweeping, a **free list** of never-used / explicitly invalidated frames is
//! consulted. Large sequential scans, bulk writes, and `VACUUM` use a small private
//! **ring buffer** ([`BufferAccessStrategy`]) so they recycle the same few frames
//! instead of flushing the whole cache.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};

use lokey_storage::BLCKSZ;

use crate::desc::{BUF_USAGECOUNT_ONE, BufferDesc, refcount, usage_count};
use crate::error::BufferError;
use crate::tag::BufferId;

const FREENEXT_END_OF_LIST: i64 = -1;
const FREENEXT_NOT_IN_LIST: i64 = -2;

#[derive(Debug)]
struct FreeList {
    first: i64,
    last: i64,
    next: Box<[i64]>,
}

/// Shared replacement-policy state (`BufferStrategyControl`).
#[derive(Debug)]
pub(crate) struct StrategyControl {
    nbuffers: u32,
    /// Clock hand. Grows past `nbuffers` between wraps; always read modulo `nbuffers`.
    next_victim_buffer: AtomicU32,
    /// Protected by `buffer_strategy_lock` (the free-list mutex) when incremented.
    complete_passes: AtomicU32,
    /// Allocations since the background writer last reset the counter.
    num_buffer_allocs: AtomicU32,
    buffer_strategy_lock: Mutex<FreeList>,
}

/// Result of [`StrategyControl::get_buffer`]: a victim whose header spinlock is held.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Victim {
    pub(crate) id: BufferId,
    /// Locked state word (`BM_LOCKED` set); caller must unlock.
    pub(crate) state: u32,
    pub(crate) from_ring: bool,
}

impl StrategyControl {
    /// All buffers start out on the free list (`StrategyInitialize`).
    pub(crate) fn new(nbuffers: u32) -> Self {
        let n = nbuffers as usize;
        let next: Box<[i64]> = (0..n)
            .map(|i| {
                if i + 1 < n {
                    (i + 1) as i64
                } else {
                    FREENEXT_END_OF_LIST
                }
            })
            .collect();
        Self {
            nbuffers,
            next_victim_buffer: AtomicU32::new(0),
            complete_passes: AtomicU32::new(0),
            num_buffer_allocs: AtomicU32::new(0),
            buffer_strategy_lock: Mutex::new(FreeList {
                first: if n > 0 { 0 } else { FREENEXT_END_OF_LIST },
                last: n as i64 - 1,
                next,
            }),
        }
    }

    /// Advances the clock hand by one frame and returns the frame under it
    /// (`ClockSweepTick`), folding the counter back and counting a completed pass
    /// whenever it wraps.
    pub(crate) fn clock_sweep_tick(&self) -> BufferId {
        let n = self.nbuffers;
        let original = self.next_victim_buffer.fetch_add(1, Ordering::Relaxed);
        if original < n {
            return original;
        }
        let victim = original % n;
        if victim == 0 {
            // We are the backend that pushed the hand across the wrap point: fold the
            // counter back into range and account for the completed pass.
            let mut expected = original.wrapping_add(1);
            let _guard = self
                .buffer_strategy_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            loop {
                let wrapped = expected % n;
                match self.next_victim_buffer.compare_exchange(
                    expected,
                    wrapped,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        self.complete_passes.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                    Err(actual) => expected = actual,
                }
            }
        }
        victim
    }

    /// Selects a replacement victim (`StrategyGetBuffer`). On success the returned
    /// frame has `refcount == 0` and its header spinlock is **held**.
    pub(crate) fn get_buffer(
        &self,
        descs: &[BufferDesc],
        mut strategy: Option<&mut BufferAccessStrategy>,
    ) -> Result<Victim, BufferError> {
        // 1. Ring buffer of a bulk-access strategy.
        if let Some(ring) = strategy.as_deref_mut()
            && let Some((id, state)) = ring.get_buffer_from_ring(descs)
        {
            return Ok(Victim {
                id,
                state,
                from_ring: true,
            });
        }

        self.num_buffer_allocs.fetch_add(1, Ordering::Relaxed);

        // 2. Free list of never-used / invalidated frames.
        while let Some(id) = self.pop_free() {
            let desc = &descs[id as usize];
            let state = desc.lock_hdr();
            if refcount(state) == 0 && usage_count(state) == 0 {
                if let Some(ring) = strategy.as_deref_mut() {
                    ring.add_buffer_to_ring(id);
                }
                return Ok(Victim {
                    id,
                    state,
                    from_ring: false,
                });
            }
            desc.unlock_hdr(state);
        }

        // 3. Clock sweep.
        let mut trycounter = self.nbuffers;
        loop {
            let id = self.clock_sweep_tick();
            let desc = &descs[id as usize];
            let mut state = desc.lock_hdr();
            if refcount(state) == 0 {
                if usage_count(state) != 0 {
                    state -= BUF_USAGECOUNT_ONE;
                    trycounter = self.nbuffers;
                } else {
                    if let Some(ring) = strategy.as_deref_mut() {
                        ring.add_buffer_to_ring(id);
                    }
                    return Ok(Victim {
                        id,
                        state,
                        from_ring: false,
                    });
                }
            } else {
                trycounter -= 1;
                if trycounter == 0 {
                    desc.unlock_hdr(state);
                    return Err(BufferError::NoUnpinnedBuffers);
                }
            }
            desc.unlock_hdr(state);
        }
    }

    fn pop_free(&self) -> Option<BufferId> {
        let mut fl = self
            .buffer_strategy_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if fl.first < 0 {
            return None;
        }
        let id = fl.first as usize;
        fl.first = fl.next[id];
        if fl.first < 0 {
            fl.last = FREENEXT_END_OF_LIST;
        }
        fl.next[id] = FREENEXT_NOT_IN_LIST;
        Some(id as BufferId)
    }

    /// Returns an invalidated frame to the head of the free list (`StrategyFreeBuffer`).
    pub(crate) fn free_buffer(&self, id: BufferId) {
        let mut fl = self
            .buffer_strategy_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let idx = id as usize;
        if fl.next[idx] == FREENEXT_NOT_IN_LIST {
            fl.next[idx] = fl.first;
            if fl.first < 0 {
                fl.last = id as i64;
            }
            fl.first = id as i64;
        }
    }

    /// Clock position, completed passes, and allocations since the last call, which
    /// resets the allocation counter (`StrategySyncStart`). Used by the background writer.
    pub(crate) fn sync_start(&self) -> (BufferId, u32, u32) {
        let _guard = self
            .buffer_strategy_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let next = self.next_victim_buffer.load(Ordering::Relaxed);
        let passes = self.complete_passes.load(Ordering::Relaxed) + next / self.nbuffers;
        let allocs = self.num_buffer_allocs.swap(0, Ordering::Relaxed);
        (next % self.nbuffers, passes, allocs)
    }

    #[cfg(test)]
    fn free_len(&self) -> usize {
        let fl = self
            .buffer_strategy_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut n = 0;
        let mut cur = fl.first;
        while cur >= 0 {
            n += 1;
            cur = fl.next[cur as usize];
        }
        n
    }
}

/// Kind of bulk access a [`BufferAccessStrategy`] is tuned for (`BufferAccessStrategyType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferAccessStrategyType {
    /// Ordinary random access: no ring, use the shared clock sweep.
    Normal,
    /// Large sequential scan (256 KB ring).
    BulkRead,
    /// `COPY IN` / `CREATE TABLE AS` (16 MB ring).
    BulkWrite,
    /// `VACUUM` (256 KB ring).
    Vacuum,
}

impl BufferAccessStrategyType {
    /// Ring size in bytes before clamping to `NBuffers / 8` (`GetAccessStrategy`).
    pub const fn ring_size_bytes(self) -> usize {
        match self {
            Self::Normal => 0,
            Self::BulkRead | Self::Vacuum => 256 * 1024,
            Self::BulkWrite => 16 * 1024 * 1024,
        }
    }
}

/// Private per-scan ring of recycled buffers (`BufferAccessStrategyData`).
///
/// Obtain one with [`crate::BufferPool::access_strategy`] and pass it to
/// [`crate::BufferPool::read_buffer_extended`] for every page of the bulk operation.
#[derive(Debug)]
pub struct BufferAccessStrategy {
    btype: BufferAccessStrategyType,
    current: usize,
    ring: Box<[Option<BufferId>]>,
}

impl BufferAccessStrategy {
    /// Builds a ring for `btype` sized against a pool of `nbuffers` frames, or `None`
    /// for [`BufferAccessStrategyType::Normal`] / pools too small for a ring.
    pub fn new(btype: BufferAccessStrategyType, nbuffers: usize) -> Option<Self> {
        let ring_buffers = (btype.ring_size_bytes() / BLCKSZ).min(nbuffers / 8);
        if ring_buffers == 0 {
            return None;
        }
        Some(Self {
            btype,
            current: 0,
            ring: vec![None; ring_buffers].into_boxed_slice(),
        })
    }

    #[inline]
    pub const fn strategy_type(&self) -> BufferAccessStrategyType {
        self.btype
    }

    /// Number of frames in the ring.
    #[inline]
    pub fn ring_len(&self) -> usize {
        self.ring.len()
    }

    /// Reuses the next ring slot if its frame is unpinned and not hot elsewhere
    /// (`usage_count <= 1`), returning it with the header spinlock held (`GetBufferFromRing`).
    fn get_buffer_from_ring(&mut self, descs: &[BufferDesc]) -> Option<(BufferId, u32)> {
        self.current += 1;
        if self.current >= self.ring.len() {
            self.current = 0;
        }
        let id = self.ring[self.current]?;
        let desc = &descs[id as usize];
        let state = desc.lock_hdr();
        if refcount(state) == 0 && usage_count(state) <= 1 {
            return Some((id, state));
        }
        // Someone else is using the frame: leave it in shared use and let the caller
        // fetch a fresh frame via the clock sweep, which will replace this ring slot.
        desc.unlock_hdr(state);
        None
    }

    #[inline]
    fn add_buffer_to_ring(&mut self, id: BufferId) {
        self.ring[self.current] = Some(id);
    }

    /// Drops a dirty ring victim whose eviction would force a WAL flush, so bulk reads
    /// pick another frame instead of stalling on WAL (`StrategyRejectBuffer`).
    pub(crate) fn reject_buffer(&mut self, id: BufferId, from_ring: bool) -> bool {
        if self.btype != BufferAccessStrategyType::BulkRead || !from_ring {
            return false;
        }
        if self.ring[self.current] != Some(id) {
            return false;
        }
        self.ring[self.current] = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desc::{BUF_REFCOUNT_ONE, BUF_USAGECOUNT_ONE};

    fn descs(n: u32) -> Vec<BufferDesc> {
        (0..n).map(BufferDesc::new).collect()
    }

    fn release(descs: &[BufferDesc], v: Victim, extra: u32) {
        descs[v.id as usize].unlock_hdr(v.state + extra);
    }

    #[test]
    fn clock_hand_wraps_and_counts_passes() {
        let sc = StrategyControl::new(4);
        let seq: Vec<_> = (0..10).map(|_| sc.clock_sweep_tick()).collect();
        assert_eq!(seq, vec![0, 1, 2, 3, 0, 1, 2, 3, 0, 1]);
        let (pos, passes, _) = sc.sync_start();
        assert_eq!(pos, 2);
        assert_eq!(passes, 2);
    }

    #[test]
    fn free_list_is_drained_before_clock_sweep() {
        let d = descs(3);
        let sc = StrategyControl::new(3);
        assert_eq!(sc.free_len(), 3);
        for expected in 0..3 {
            let v = sc.get_buffer(&d, None).expect("victim");
            assert_eq!(v.id, expected);
            // Pin it so the sweep cannot reuse it.
            release(&d, v, BUF_REFCOUNT_ONE);
        }
        assert_eq!(sc.free_len(), 0);
        assert!(matches!(
            sc.get_buffer(&d, None),
            Err(BufferError::NoUnpinnedBuffers)
        ));

        sc.free_buffer(1);
        sc.free_buffer(1); // idempotent
        assert_eq!(sc.free_len(), 1);
    }

    #[test]
    fn clock_sweep_gives_hot_buffers_a_second_chance() {
        let d = descs(4);
        let sc = StrategyControl::new(4);
        // Drain the free list; give frame 0 usage 3, frames 1..3 usage 1, all unpinned.
        for _ in 0..4 {
            let v = sc.get_buffer(&d, None).expect("victim");
            let usage = if v.id == 0 { 3 } else { 1 };
            release(&d, v, usage * BUF_USAGECOUNT_ONE);
        }
        // Lap 1 decrements everyone (0: 3->2, others 1->0); lap 2 decrements frame 0
        // again (2->1) and then evicts frame 1, the first frame found at usage 0.
        let v = sc.get_buffer(&d, None).expect("victim");
        assert_eq!(v.id, 1);
        release(&d, v, 0);
        assert_eq!(usage_count(d[0].load_state()), 1);
        let v = sc.get_buffer(&d, None).expect("victim");
        assert_eq!(v.id, 2);
        release(&d, v, 0);
    }

    #[test]
    fn ring_recycles_its_own_frames() {
        let d = descs(64);
        let sc = StrategyControl::new(64);
        let mut ring =
            BufferAccessStrategy::new(BufferAccessStrategyType::BulkRead, 64).expect("ring");
        assert_eq!(ring.ring_len(), 8);
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..40 {
            let v = sc.get_buffer(&d, Some(&mut ring)).expect("victim");
            seen.insert(v.id);
            // Retagging a victim resets its usage count to exactly 1.
            let st = (v.state & !crate::desc::BUF_USAGECOUNT_MASK) | BUF_USAGECOUNT_ONE;
            d[v.id as usize].unlock_hdr(st);
        }
        assert_eq!(seen.len(), 8, "bulk read must stay inside its 8-frame ring");
        assert!(BufferAccessStrategy::new(BufferAccessStrategyType::Normal, 64).is_none());
        assert!(BufferAccessStrategy::new(BufferAccessStrategyType::BulkRead, 7).is_none());
    }
}
