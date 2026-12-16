//! Buffer identity: [`BufferTag`] (`buf_internals.h`) and frame indices.

use std::fmt;

use lokey_common::{BlockNumber, ForkNumber, RelFileLocator};

/// Zero-based index of a frame in the shared buffer pool (PostgreSQL's `buf_id`;
/// the 1-based `Buffer` handle is `buf_id + 1`).
pub type BufferId = u32;

/// Identifies which disk block a shared buffer holds, mirroring PostgreSQL `BufferTag`
/// (`spcOid`, `dbOid`, `relNumber`, `forkNum`, `blockNum`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BufferTag {
    pub rlocator: RelFileLocator,
    pub fork: ForkNumber,
    pub block: BlockNumber,
}

impl BufferTag {
    #[inline]
    pub const fn new(rlocator: RelFileLocator, fork: ForkNumber, block: BlockNumber) -> Self {
        Self {
            rlocator,
            fork,
            block,
        }
    }

    /// Placeholder tag stored in frames that hold no block (`ClearBufferTag`).
    pub(crate) const INVALID: Self = Self {
        rlocator: RelFileLocator {
            spc_oid: 0,
            db_oid: 0,
            rel_number: 0,
        },
        fork: ForkNumber::Main,
        block: lokey_common::INVALID_BLOCK_NUMBER,
    };

    /// Physical-order sort key used by checkpoints to issue writes sequentially per file
    /// (`ckpt_buforder_comparator`: tablespace, relation, fork, block).
    #[inline]
    pub(crate) const fn sort_key(&self) -> (u32, u32, u32, u8, BlockNumber) {
        (
            self.rlocator.spc_oid,
            self.rlocator.db_oid,
            self.rlocator.rel_number,
            self.fork as u8,
            self.block,
        )
    }

    /// `true` if this tag refers to `(rlocator, fork)` at a block `>= first_block`.
    #[inline]
    pub(crate) fn matches_from(
        &self,
        rlocator: RelFileLocator,
        fork: ForkNumber,
        first_block: BlockNumber,
    ) -> bool {
        self.rlocator == rlocator && self.fork == fork && self.block >= first_block
    }
}

impl fmt::Display for BufferTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}/{}/{} fork={:?} blk={}]",
            self.rlocator.spc_oid,
            self.rlocator.db_oid,
            self.rlocator.rel_number,
            self.fork,
            self.block
        )
    }
}
