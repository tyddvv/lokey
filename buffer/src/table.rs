//! Shared buffer mapping table (`buf_table.c`): the buffer pool's "page table".
//!
//! Maps a [`BufferTag`] to the [`BufferId`] of the frame currently holding that block.
//! Like PostgreSQL's `SharedBufHash`, the table is split into
//! [`NUM_BUFFER_PARTITIONS`] independently locked partitions (`BufMappingLock`s) chosen
//! by the tag's hash code, so lookups of unrelated blocks never contend.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::tag::{BufferId, BufferTag};

/// Number of buffer-mapping partitions (`NUM_BUFFER_PARTITIONS`).
pub const NUM_BUFFER_PARTITIONS: usize = 128;

pub(crate) type Partition = HashMap<BufferTag, BufferId>;

#[derive(Debug)]
pub(crate) struct BufTable {
    hasher: RandomState,
    partitions: Box<[RwLock<Partition>]>,
}

impl BufTable {
    pub(crate) fn new(nbuffers: usize) -> Self {
        let per_part = nbuffers.div_ceil(NUM_BUFFER_PARTITIONS) + 1;
        let partitions = (0..NUM_BUFFER_PARTITIONS)
            .map(|_| RwLock::new(HashMap::with_capacity(per_part)))
            .collect();
        Self {
            hasher: RandomState::new(),
            partitions,
        }
    }

    #[inline]
    fn partition(&self, tag: &BufferTag) -> &RwLock<Partition> {
        let hash = self.hasher.hash_one(tag);
        &self.partitions[(hash as usize) % NUM_BUFFER_PARTITIONS]
    }

    /// Acquires the partition lock for `tag` in shared mode.
    pub(crate) fn read(&self, tag: &BufferTag) -> RwLockReadGuard<'_, Partition> {
        self.partition(tag)
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Acquires the partition lock for `tag` in exclusive mode.
    pub(crate) fn write(&self, tag: &BufferTag) -> RwLockWriteGuard<'_, Partition> {
        self.partition(tag)
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Total number of mapped tags across all partitions (diagnostics).
    pub(crate) fn len(&self) -> usize {
        self.partitions
            .iter()
            .map(|p| p.read().unwrap_or_else(PoisonError::into_inner).len())
            .sum()
    }
}
