//! Physical identifiers and PostgreSQL-compatible tuple addressing primitives.

/// Write-ahead log sequence number (byte offset in the WAL stream).
pub type Lsn = u64;

/// Sentinel for an uninitialized or invalid WAL LSN.
pub const INVALID_LSN: Lsn = 0;

/// 32-bit block (page) number within a relation, matching PostgreSQL `BlockNumber`.
pub type BlockNumber = u32;

/// Sentinel for an invalid block number (`InvalidBlockNumber` in PostgreSQL).
pub const INVALID_BLOCK_NUMBER: BlockNumber = u32::MAX;

/// 1-based line pointer slot index within a slotted page (`OffsetNumber` in PostgreSQL).
pub type OffsetNumber = u16;

/// Sentinel for an invalid line pointer offset (`InvalidOffsetNumber` in PostgreSQL).
pub const INVALID_OFFSET_NUMBER: OffsetNumber = 0;

/// First valid line pointer slot index on a page (`FirstOffsetNumber` in PostgreSQL).
pub const FIRST_OFFSET_NUMBER: OffsetNumber = 1;

/// 32-bit MVCC transaction identifier (`TransactionId` in PostgreSQL).
pub type TxnId = u32;

pub const INVALID_TXN_ID: TxnId = 0;
pub const BOOTSTRAP_TXN_ID: TxnId = 1;
pub const FROZEN_TXN_ID: TxnId = 2;
pub const FIRST_NORMAL_TXN_ID: TxnId = 3;

/// Statement/command counter within a single transaction (`CommandId` in PostgreSQL).
pub type CommandId = u32;

/// Physical tuple address (`ctid`), 6 bytes (2-byte aligned, matching PostgreSQL `ItemPointerData`).
///
/// PostgreSQL splits the 32-bit block number into two `u16` halves (`bi_hi`, `bi_lo`) so that
/// `ItemPointerData` requires only 2-byte alignment rather than 4-byte alignment. This allows
/// `t_ctid` to sit at byte offset 12..18 inside `HeapTupleHeaderData` without introducing
/// internal padding before `t_infomask2`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ItemPointerData {
    /// High 16 bits of the target block number.
    pub bi_hi: u16,
    /// Low 16 bits of the target block number.
    pub bi_lo: u16,
    /// 1-based line pointer slot index within the page (`0` indicates invalid).
    pub ip_posid: OffsetNumber,
}

impl ItemPointerData {
    /// Invalid item pointer constant (`InvalidBlockNumber`, offset `0`).
    pub const INVALID: Self = Self {
        bi_hi: 0xFFFF,
        bi_lo: 0xFFFF,
        ip_posid: INVALID_OFFSET_NUMBER,
    };

    #[inline]
    pub const fn new(block_num: BlockNumber, offset_num: OffsetNumber) -> Self {
        Self {
            bi_hi: (block_num >> 16) as u16,
            bi_lo: (block_num & 0xFFFF) as u16,
            ip_posid: offset_num,
        }
    }

    #[inline]
    pub const fn block_number(self) -> BlockNumber {
        ((self.bi_hi as u32) << 16) | (self.bi_lo as u32)
    }

    #[inline]
    pub const fn offset_number(self) -> OffsetNumber {
        self.ip_posid
    }

    /// Matches PostgreSQL `ItemPointerIsValid`: valid iff `ip_posid != 0`.
    #[inline]
    pub const fn is_valid(self) -> bool {
        self.ip_posid != INVALID_OFFSET_NUMBER
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, size_of};

    #[test]
    fn item_pointer_layout_matches_postgres() {
        assert_eq!(size_of::<ItemPointerData>(), 6);
        assert_eq!(align_of::<ItemPointerData>(), 2);

        let tid = ItemPointerData::new(0x1234_5678, 42);
        assert_eq!(tid.bi_hi, 0x1234);
        assert_eq!(tid.bi_lo, 0x5678);
        assert_eq!(tid.block_number(), 0x1234_5678);
        assert_eq!(tid.offset_number(), 42);
        assert!(tid.is_valid());
        assert!(!ItemPointerData::INVALID.is_valid());
    }
}
