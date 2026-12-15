//! PostgreSQL-compatible heap tuple header and tuple slice views (`htup_details.h`).

use std::mem::{align_of, size_of};

use lokey_common::{CommandId, ItemPointerData, OffsetNumber, TxnId};

use crate::error::StorageError;
use crate::page::{MAXALIGN, Page, maxalign};

/// Logical byte size of [`HeapTupleHeaderData`] fields (`0..23`) prior to `t_bits`.
///
/// Note: Because `HeapTupleHeaderData` contains `u32` fields (`align(4)`), Rust's
/// `size_of::<HeapTupleHeaderData>()` is `24` (with 1 trailing padding byte at offset 23).
/// In PostgreSQL (`htup_details.h`), offset `23` is where the optional variable-length
/// NULL bitmap (`t_bits`) begins! Therefore, serialization MUST write only the first
/// `SIZEOF_HEAP_TUPLE_HEADER` (`23`) bytes before placing `null_bitmap` at byte `23`.
pub const SIZEOF_HEAP_TUPLE_HEADER: usize = 23;

/// 3. Heap Tuple Header (23 bytes of fields; padded to 24 by `#[repr(C)]`).
///
/// Followed immediately at byte 23 by an optional NULL bitmap (`t_bits`),
/// then zero-padding up to `t_hoff` (multiple of 8), then the raw column bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapTupleHeaderData {
    /// Inserting transaction ID.
    pub t_xmin: TxnId,
    /// Deleting / updating / locking transaction ID (`0` if live).
    pub t_xmax: TxnId,
    /// Command ID within the transaction.
    pub t_cid: CommandId,
    /// Current `(block, slot)` of this tuple, or newer version if updated.
    pub t_ctid: ItemPointerData,
    /// Lower 11 bits: number of columns (`natts`); upper 5 bits: HOT/update flags.
    pub t_infomask2: u16,
    /// Tuple status and MVCC visibility hint bits (see [`heap_infomask`]).
    pub t_infomask: u16,
    /// Byte offset from start of tuple to the start of column data (multiple of 8).
    pub t_hoff: u8,
}

/// Bitmask constants for [`HeapTupleHeaderData::t_infomask`].
pub mod heap_infomask {
    pub const HEAP_HASNULL: u16 = 0x0001;
    pub const HEAP_HASVARWIDTH: u16 = 0x0002;
    pub const HEAP_HASEXTERNAL: u16 = 0x0004;
    pub const HEAP_XMAX_KEYSHR_LOCK: u16 = 0x0010;
    pub const HEAP_COMBOCID: u16 = 0x0020;
    pub const HEAP_XMAX_EXCL_LOCK: u16 = 0x0040;
    pub const HEAP_XMAX_LOCK_ONLY: u16 = 0x0080;
    pub const HEAP_XMIN_COMMITTED: u16 = 0x0100;
    pub const HEAP_XMIN_INVALID: u16 = 0x0200;
    pub const HEAP_XMIN_FROZEN: u16 = HEAP_XMIN_COMMITTED | HEAP_XMIN_INVALID;
    pub const HEAP_XMAX_COMMITTED: u16 = 0x0400;
    pub const HEAP_XMAX_INVALID: u16 = 0x0800;
    pub const HEAP_UPDATED: u16 = 0x2000;
}

/// Bitmask constants for [`HeapTupleHeaderData::t_infomask2`].
pub mod heap_infomask2 {
    /// Mask for extracting column count (`natts`, up to 2047 attributes).
    pub const HEAP_NATTS_MASK: u16 = 0x07FF;
    /// Key columns were modified by an `UPDATE`.
    pub const HEAP_KEYS_UPDATED: u16 = 0x2000;
    /// Tuple was updated via Heap-Only Tuple (HOT) chain within the same page.
    pub const HEAP_HOT_UPDATED: u16 = 0x4000;
    /// Tuple is a heap-only tuple (not directly referenced by any index).
    pub const HEAP_ONLY_TUPLE: u16 = 0x8000;
}

impl HeapTupleHeaderData {
    /// Computes the aligned `t_hoff` byte offset to column data for `natts` columns.
    #[inline]
    pub const fn compute_hoff(natts: u16, has_nulls: bool) -> u8 {
        let bitmap_bytes = if has_nulls {
            (natts as usize).div_ceil(8)
        } else {
            0
        };
        maxalign(SIZEOF_HEAP_TUPLE_HEADER + bitmap_bytes) as u8
    }

    /// Number of attributes encoded in the lower 11 bits of `t_infomask2`.
    #[inline]
    pub const fn natts(&self) -> u16 {
        self.t_infomask2 & heap_infomask2::HEAP_NATTS_MASK
    }

    /// Returns `true` if a NULL bitmap (`t_bits`) follows at byte offset 23.
    #[inline]
    pub const fn has_nulls(&self) -> bool {
        (self.t_infomask & heap_infomask::HEAP_HASNULL) != 0
    }

    /// Required byte length of the NULL bitmap (`0` if `!has_nulls()`).
    #[inline]
    pub const fn null_bitmap_len(&self) -> usize {
        if self.has_nulls() {
            (self.natts() as usize).div_ceil(8)
        } else {
            0
        }
    }

    /// Serializes strictly the 23 logical header bytes into `dst[..23]` in native endianness,
    /// leaving `dst[23]` untouched so an adjacent NULL bitmap byte is never clobbered by C padding.
    pub fn write_header_bytes(&self, dst: &mut [u8; SIZEOF_HEAP_TUPLE_HEADER]) {
        dst[0..4].copy_from_slice(&self.t_xmin.to_ne_bytes());
        dst[4..8].copy_from_slice(&self.t_xmax.to_ne_bytes());
        dst[8..12].copy_from_slice(&self.t_cid.to_ne_bytes());
        dst[12..14].copy_from_slice(&self.t_ctid.bi_hi.to_ne_bytes());
        dst[14..16].copy_from_slice(&self.t_ctid.bi_lo.to_ne_bytes());
        dst[16..18].copy_from_slice(&self.t_ctid.ip_posid.to_ne_bytes());
        dst[18..20].copy_from_slice(&self.t_infomask2.to_ne_bytes());
        dst[20..22].copy_from_slice(&self.t_infomask.to_ne_bytes());
        dst[22] = self.t_hoff;
    }
}

/// 4. Complete zero-copy parsed view of a Heap Tuple inside an 8 KB [`crate::page::Page`].
#[derive(Debug, Clone, Copy)]
pub struct HeapTuple<'a> {
    pub header: &'a HeapTupleHeaderData,
    /// Present only if `header.has_nulls()` is `true` (1 bit per column: `1` = non-null, `0` = null).
    pub null_bitmap: Option<&'a [u8]>,
    /// Raw column values starting at `header.t_hoff`.
    pub data: &'a [u8],
}

impl<'a> HeapTuple<'a> {
    /// Parses a zero-copy [`HeapTuple`] view from an aligned tuple slice inside a page.
    pub fn parse(raw: &'a [u8]) -> Result<Self, StorageError> {
        // Every valid Postgres tuple has `t_hoff >= MAXALIGN(23) == 24`, so `raw` is always
        // at least `size_of::<HeapTupleHeaderData>()` (24) bytes long.
        if raw.len() < size_of::<HeapTupleHeaderData>() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "tuple slice shorter than 24-byte aligned header minimum",
            });
        }
        if !(raw.as_ptr() as usize).is_multiple_of(align_of::<HeapTupleHeaderData>()) {
            return Err(StorageError::InvalidTupleLayout {
                reason: "tuple slice pointer is not 4-byte aligned",
            });
        }

        // SAFETY: `raw` is at least `size_of::<HeapTupleHeaderData>()` (24) bytes long and
        // 4-byte aligned. Every field of `HeapTupleHeaderData` is an unsigned integer type
        // (`u32`, `u16`, `u8`) for which all bit patterns are valid.
        let header = unsafe { &*raw.as_ptr().cast::<HeapTupleHeaderData>() };

        let hoff = header.t_hoff as usize;
        let bitmap_len = header.null_bitmap_len();
        let min_hoff = maxalign(SIZEOF_HEAP_TUPLE_HEADER + bitmap_len);

        if hoff < min_hoff || !hoff.is_multiple_of(MAXALIGN) || hoff > raw.len() {
            return Err(StorageError::InvalidTupleLayout {
                reason: "t_hoff violates alignment or bounds for null bitmap and tuple length",
            });
        }

        let null_bitmap = if header.has_nulls() {
            Some(&raw[SIZEOF_HEAP_TUPLE_HEADER..SIZEOF_HEAP_TUPLE_HEADER + bitmap_len])
        } else {
            None
        };

        Ok(Self {
            header,
            null_bitmap,
            data: &raw[hoff..],
        })
    }

    /// Checks whether 0-based column `col_idx` is `NULL`, matching PostgreSQL `att_isnull`:
    /// in `t_bits`, a set bit (`1`) means the attribute is **not null**, and `0` means **null**.
    #[inline]
    pub fn is_null(&self, col_idx: usize) -> bool {
        match self.null_bitmap {
            None => false,
            Some(bits) => {
                let byte_idx = col_idx >> 3;
                let bit_mask = 1u8 << (col_idx & 0x07);
                match bits.get(byte_idx) {
                    Some(&b) => (b & bit_mask) == 0,
                    None => true,
                }
            }
        }
    }

    /// Encodes a heap tuple (`header` + optional `null_bitmap` at byte 23 + alignment padding + `data`)
    /// into `out`, clearing `out` first.
    pub fn encode(
        header: &HeapTupleHeaderData,
        null_bitmap: Option<&[u8]>,
        data: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), StorageError> {
        let expected_bitmap_len = header.null_bitmap_len();
        match (header.has_nulls(), null_bitmap) {
            (true, Some(bm)) if bm.len() == expected_bitmap_len => {}
            (false, None) => {}
            _ => {
                return Err(StorageError::InvalidTupleLayout {
                    reason: "null_bitmap presence or byte length disagrees with header flags/natts",
                });
            }
        }

        let expected_hoff = HeapTupleHeaderData::compute_hoff(header.natts(), header.has_nulls());
        if header.t_hoff != expected_hoff {
            return Err(StorageError::InvalidTupleLayout {
                reason: "header.t_hoff does not match computed MAXALIGN(23 + null_bitmap_len)",
            });
        }

        let hoff = expected_hoff as usize;
        out.clear();
        out.resize(hoff + data.len(), 0);

        let mut hdr_bytes = [0u8; SIZEOF_HEAP_TUPLE_HEADER];
        header.write_header_bytes(&mut hdr_bytes);
        out[..SIZEOF_HEAP_TUPLE_HEADER].copy_from_slice(&hdr_bytes);

        if let Some(bm) = null_bitmap {
            out[SIZEOF_HEAP_TUPLE_HEADER..SIZEOF_HEAP_TUPLE_HEADER + bm.len()].copy_from_slice(bm);
        }

        out[hoff..].copy_from_slice(data);
        Ok(())
    }
}

impl Page {
    /// Parses the [`HeapTuple`] stored at 1-based `offset_num`, returning `Ok(None)` for non-normal slots.
    pub fn get_heap_tuple(
        &self,
        offset_num: OffsetNumber,
    ) -> Result<Option<HeapTuple<'_>>, StorageError> {
        match self.get_item(offset_num)? {
            Some(raw) => HeapTuple::parse(raw).map(Some),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::Page;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn heap_tuple_header_offsets_match_postgres_htup_details_h() {
        // Logical fields occupy offsets 0..23; #[repr(C)] pads struct size to 24 for align(4).
        assert_eq!(size_of::<HeapTupleHeaderData>(), 24);
        assert_eq!(align_of::<HeapTupleHeaderData>(), 4);
        assert_eq!(offset_of!(HeapTupleHeaderData, t_xmin), 0);
        assert_eq!(offset_of!(HeapTupleHeaderData, t_xmax), 4);
        assert_eq!(offset_of!(HeapTupleHeaderData, t_cid), 8);
        assert_eq!(offset_of!(HeapTupleHeaderData, t_ctid), 12);
        assert_eq!(offset_of!(HeapTupleHeaderData, t_infomask2), 18);
        assert_eq!(offset_of!(HeapTupleHeaderData, t_infomask), 20);
        assert_eq!(offset_of!(HeapTupleHeaderData, t_hoff), 22);
    }

    #[test]
    fn byte_23_null_bitmap_is_not_clobbered_by_header_padding() {
        // 7 columns (like btc_usdt_trades) WITH a null bitmap:
        // t_bits occupies byte 23, so 23 + 1 = 24 -> MAXALIGN(24) = 24 (`t_hoff == 24`!).
        let natts = 7u16;
        let hoff = HeapTupleHeaderData::compute_hoff(natts, true);
        assert_eq!(hoff, 24);

        let hdr = HeapTupleHeaderData {
            t_xmin: 42,
            t_xmax: 0,
            t_cid: 1,
            t_ctid: ItemPointerData::new(7, 3),
            t_infomask2: natts,
            t_infomask: heap_infomask::HEAP_HASNULL | heap_infomask::HEAP_XMIN_COMMITTED,
            t_hoff: hoff,
        };

        // Columns 0, 2, 6 present (bit=1); columns 1, 3, 4, 5 NULL (bit=0).
        let bitmap = [0b0100_0101u8];
        let payload = [1, 2, 3, 4, 5, 6, 7, 8];

        let mut encoded = Vec::new();
        HeapTuple::encode(&hdr, Some(&bitmap), &payload, &mut encoded).expect("encode ok");
        assert_eq!(encoded.len(), 24 + 8);
        assert_eq!(encoded[23], 0b0100_0101u8);

        let mut page = Page::new_heap();
        let slot = page.add_item(&encoded).expect("insert into page");
        let parsed = page
            .get_heap_tuple(slot)
            .expect("page valid")
            .expect("tuple live");

        assert_eq!(parsed.header.t_xmin, 42);
        assert_eq!(parsed.header.t_ctid, ItemPointerData::new(7, 3));
        assert_eq!(parsed.header.natts(), 7);
        assert_eq!(parsed.null_bitmap, Some(&bitmap[..]));
        assert!(!parsed.is_null(0));
        assert!(parsed.is_null(1));
        assert!(!parsed.is_null(2));
        assert!(parsed.is_null(3));
        assert!(!parsed.is_null(6));
        assert_eq!(parsed.data, &payload);
    }

    #[test]
    fn nine_columns_with_nulls_advances_hoff_to_32() {
        assert_eq!(HeapTupleHeaderData::compute_hoff(8, true), 24);
        assert_eq!(HeapTupleHeaderData::compute_hoff(9, true), 32);
    }
}
