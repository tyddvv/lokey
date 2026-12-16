//! PostgreSQL-compatible 8 KB slotted page layout (`bufpage.h` / `itemid.h`).

use std::fmt;
use std::mem::size_of;

use lokey_common::{FIRST_OFFSET_NUMBER, INVALID_LSN, INVALID_TXN_ID, Lsn, OffsetNumber, TxnId};

use crate::error::StorageError;

/// Fixed page size in bytes (8 KB, matching PostgreSQL's default `BLCKSZ`).
pub const BLCKSZ: usize = 8192;

/// Exact byte size of `PageHeaderData` at offsets `0..24`.
pub const SIZEOF_PAGE_HEADER: usize = 24;

/// PostgreSQL page layout version (`PG_PAGE_LAYOUT_VERSION` since PostgreSQL 8.3+).
pub const PG_PAGE_LAYOUT_VERSION: u16 = 4;

/// Platform maximum data alignment (`MAXALIGN` on 64-bit targets).
pub const MAXALIGN: usize = 8;

/// Maximum tuple/item length representable in `ItemIdData`'s 15-bit `lp_len` field
/// and bounded by an empty 8 KB page.
pub const MAX_PAGE_ITEM_SIZE: usize = BLCKSZ - SIZEOF_PAGE_HEADER - size_of::<ItemIdData>();

/// Rounds `len` up to the next multiple of [`MAXALIGN`] (8 bytes).
#[inline]
pub const fn maxalign(len: usize) -> usize {
    (len + (MAXALIGN - 1)) & !(MAXALIGN - 1)
}

/// 1. Page Header (24 bytes) — sits at bytes `0..24` of every 8 KB page.
///
/// Mirrors PostgreSQL `PageHeaderData` (`src/include/storage/bufpage.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageHeaderData {
    /// WAL LSN of the last change to this page.
    pub pd_lsn: Lsn,
    /// Page checksum (0 if checksums are disabled).
    pub pd_checksum: u16,
    /// Page hint flags (see [`pd_flags`]).
    pub pd_flags: u16,
    /// Byte offset to start of free space (end of line pointer array).
    pub pd_lower: u16,
    /// Byte offset to end of free space (start of tuples).
    pub pd_upper: u16,
    /// Byte offset to start of special space (`8192` for heap pages).
    pub pd_special: u16,
    /// Page size (high byte) and layout version (low byte).
    pub pd_pagesize_version: u16,
    /// Oldest prunable transaction ID on this page, or `0` if none.
    pub pd_prune_xid: TxnId,
}

impl PageHeaderData {
    /// Encodes `(pagesize, version)` matching PostgreSQL `PageSetPageSizeAndVersion`.
    #[inline]
    pub const fn encode_pagesize_version(pagesize: usize, version: u16) -> u16 {
        ((pagesize as u16) & 0xFF00) | (version & 0x00FF)
    }

    /// Extracts the encoded block size in bytes (`pd_pagesize_version & 0xFF00`).
    #[inline]
    pub const fn pagesize(&self) -> usize {
        (self.pd_pagesize_version & 0xFF00) as usize
    }

    /// Extracts the page layout version (`pd_pagesize_version & 0x00FF`).
    #[inline]
    pub const fn layout_version(&self) -> u16 {
        self.pd_pagesize_version & 0x00FF
    }
}

/// Bitmask constants for [`PageHeaderData::pd_flags`].
pub mod pd_flags {
    /// There is at least one `LP_UNUSED` line pointer slot in the array.
    pub const PD_HAS_FREE_LINES: u16 = 0x0001;
    /// Not enough free space remained on the last tuple insertion attempt.
    pub const PD_PAGE_FULL: u16 = 0x0002;
    /// All tuples on the page are visible to every active transaction.
    pub const PD_ALL_VISIBLE: u16 = 0x0004;
}

/// 2. Line Pointer (4 bytes) — array starts at byte 24 and grows to `pd_lower`.
///
/// Bit layout (little-endian): `lp_off` (15 bits) | `lp_flags` (2 bits) | `lp_len` (15 bits).
/// Mirrors PostgreSQL `ItemIdData` (`src/include/storage/itemid.h`).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemIdData(pub u32);

/// Lifecycle state stored in the 2-bit `lp_flags` field of [`ItemIdData`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LpFlags {
    /// `LP_UNUSED`: free slot, reusable immediately (`lp_len == 0`).
    Unused = 0,
    /// `LP_NORMAL`: points to an allocated tuple payload on this page.
    Normal = 1,
    /// `LP_REDIRECT`: HOT redirect (`lp_off` holds the target 1-based slot number).
    Redirect = 2,
    /// `LP_DEAD`: known-dead item awaiting `VACUUM` reclamation.
    Dead = 3,
}

impl ItemIdData {
    pub const UNUSED: Self = Self(0);

    #[inline]
    pub const fn new(off: u16, flags: LpFlags, len: u16) -> Self {
        let raw = ((off as u32) & 0x7FFF)
            | (((flags as u32) & 0x03) << 15)
            | (((len as u32) & 0x7FFF) << 17);
        Self(raw)
    }

    #[inline]
    pub const fn lp_off(self) -> u16 {
        (self.0 & 0x7FFF) as u16
    }

    #[inline]
    pub const fn lp_flags(self) -> LpFlags {
        match (self.0 >> 15) & 0x03 {
            0 => LpFlags::Unused,
            1 => LpFlags::Normal,
            2 => LpFlags::Redirect,
            _ => LpFlags::Dead,
        }
    }

    #[inline]
    pub const fn lp_len(self) -> u16 {
        ((self.0 >> 17) & 0x7FFF) as u16
    }

    #[inline]
    pub const fn is_used(self) -> bool {
        !matches!(self.lp_flags(), LpFlags::Unused)
    }

    #[inline]
    pub const fn is_normal(self) -> bool {
        matches!(self.lp_flags(), LpFlags::Normal)
    }
}

/// The full 8 KB PostgreSQL page buffer, 8-byte aligned in memory.
#[repr(C, align(8))]
#[derive(Clone)]
pub struct Page {
    pub bytes: [u8; BLCKSZ],
}

impl fmt::Debug for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Page")
            .field("header", self.header())
            .field("line_pointers", &self.max_offset_number())
            .finish()
    }
}

impl Default for Page {
    fn default() -> Self {
        Self::new_heap()
    }
}

impl Page {
    /// Initializes a blank 8 KB heap page with no special space (`pd_special = 8192`).
    #[inline]
    pub fn new_heap() -> Self {
        let mut page = Self {
            bytes: [0u8; BLCKSZ],
        };
        page.init_in_place(0);
        page
    }

    /// Initializes a blank 8 KB page reserving `maxalign(special_size)` bytes at the tail
    /// (for index opaque metadata such as B-Tree `BtPageOpaqueData`), matching PostgreSQL `PageInit`.
    pub fn new_with_special(special_size: usize) -> Result<Self, StorageError> {
        let aligned_special = maxalign(special_size);
        if aligned_special > BLCKSZ - SIZEOF_PAGE_HEADER {
            return Err(StorageError::InvalidSpecialSize {
                requested: special_size,
            });
        }
        let mut page = Self {
            bytes: [0u8; BLCKSZ],
        };
        page.init_in_place(aligned_special);
        Ok(page)
    }

    fn init_in_place(&mut self, aligned_special: usize) {
        self.bytes.fill(0);
        let special_offset = (BLCKSZ - aligned_special) as u16;
        let hdr = self.header_mut();
        hdr.pd_lsn = INVALID_LSN;
        hdr.pd_checksum = 0;
        hdr.pd_flags = 0;
        hdr.pd_lower = SIZEOF_PAGE_HEADER as u16;
        hdr.pd_upper = special_offset;
        hdr.pd_special = special_offset;
        hdr.pd_pagesize_version =
            PageHeaderData::encode_pagesize_version(BLCKSZ, PG_PAGE_LAYOUT_VERSION);
        hdr.pd_prune_xid = INVALID_TXN_ID;
    }

    /// Returns a shared reference to the 24-byte page header at offset 0.
    #[inline]
    pub fn header(&self) -> &PageHeaderData {
        // SAFETY: `Page` is `#[repr(C, align(8))]` with `BLCKSZ` (8192) initialized bytes,
        // and `PageHeaderData` is a 24-byte `#[repr(C)]` plain-old-data struct of primitive
        // unsigned integers requiring 8-byte alignment, for which every bit pattern is valid.
        unsafe { &*self.bytes.as_ptr().cast::<PageHeaderData>() }
    }

    /// Returns an exclusive reference to the 24-byte page header at offset 0.
    #[inline]
    pub fn header_mut(&mut self) -> &mut PageHeaderData {
        // SAFETY: Same layout and initialization guarantees as `header()`, with exclusive `&mut self`.
        unsafe { &mut *self.bytes.as_mut_ptr().cast::<PageHeaderData>() }
    }

    /// Verifies structural invariants of the page header before trusting untrusted disk offsets.
    pub fn validate_header(&self) -> Result<(), StorageError> {
        let h = self.header();
        if h.pagesize() != BLCKSZ || h.layout_version() != PG_PAGE_LAYOUT_VERSION {
            return Err(StorageError::PageCorrupted {
                reason: "unexpected pd_pagesize_version",
            });
        }
        let lower = h.pd_lower as usize;
        let upper = h.pd_upper as usize;
        let special = h.pd_special as usize;

        if lower < SIZEOF_PAGE_HEADER || lower > upper || upper > special || special > BLCKSZ {
            return Err(StorageError::PageCorrupted {
                reason: "header offsets violate 24 <= pd_lower <= pd_upper <= pd_special <= BLCKSZ",
            });
        }
        if !(lower - SIZEOF_PAGE_HEADER).is_multiple_of(size_of::<ItemIdData>()) {
            return Err(StorageError::PageCorrupted {
                reason: "pd_lower is not aligned to ItemIdData boundary",
            });
        }
        if !special.is_multiple_of(MAXALIGN) {
            return Err(StorageError::PageCorrupted {
                reason: "pd_special is not MAXALIGN-aligned",
            });
        }
        Ok(())
    }

    /// Number of line pointer slots currently present in the page (`PageGetMaxOffsetNumber`).
    #[inline]
    pub fn max_offset_number(&self) -> usize {
        let lower = (self.header().pd_lower as usize).min(BLCKSZ);
        lower.saturating_sub(SIZEOF_PAGE_HEADER) / size_of::<ItemIdData>()
    }

    /// Slice of all line pointers (`linp[0..N]`, corresponding to 1-based offsets `1..=N`).
    #[inline]
    pub fn line_pointers(&self) -> &[ItemIdData] {
        let count = self.max_offset_number();
        // SAFETY: `Page` is 8-byte aligned and `SIZEOF_PAGE_HEADER` is 24, so `ptr` is 4-byte
        // aligned as required by `ItemIdData(u32)`. `max_offset_number()` clamps `pd_lower`
        // to `BLCKSZ`, guaranteeing `24 + count * 4 <= BLCKSZ`.
        unsafe {
            let ptr = self
                .bytes
                .as_ptr()
                .add(SIZEOF_PAGE_HEADER)
                .cast::<ItemIdData>();
            std::slice::from_raw_parts(ptr, count)
        }
    }

    /// Mutable slice of all line pointers (`linp[0..N]`).
    #[inline]
    pub fn line_pointers_mut(&mut self) -> &mut [ItemIdData] {
        let count = self.max_offset_number();
        // SAFETY: Same alignment and bounds guarantees as `line_pointers()`, with exclusive `&mut self`.
        unsafe {
            let ptr = self
                .bytes
                .as_mut_ptr()
                .add(SIZEOF_PAGE_HEADER)
                .cast::<ItemIdData>();
            std::slice::from_raw_parts_mut(ptr, count)
        }
    }

    /// Raw unallocated byte slice between `pd_lower` and `pd_upper`.
    #[inline]
    pub fn free_space(&self) -> &[u8] {
        let h = self.header();
        let lower = (h.pd_lower as usize).min(BLCKSZ);
        let upper = (h.pd_upper as usize).clamp(lower, BLCKSZ);
        &self.bytes[lower..upper]
    }

    /// Effective bytes available for inserting a new tuple (`PageGetHeapFreeSpace`),
    /// accounting for the 4-byte `ItemIdData` slot unless a free slot is reusable.
    pub fn heap_free_space(&self) -> usize {
        let raw_free = self.free_space().len();
        let has_reusable_slot = (self.header().pd_flags & pd_flags::PD_HAS_FREE_LINES) != 0
            && self
                .line_pointers()
                .iter()
                .any(|lp| lp.lp_flags() == LpFlags::Unused);

        if has_reusable_slot {
            raw_free
        } else {
            raw_free.saturating_sub(size_of::<ItemIdData>())
        }
    }

    /// Special space slice from `pd_special` to the end of the page (empty for heap pages).
    #[inline]
    pub fn special_space(&self) -> &[u8] {
        let special = (self.header().pd_special as usize).min(BLCKSZ);
        &self.bytes[special..BLCKSZ]
    }

    /// Mutable special space slice from `pd_special` to the end of the page.
    #[inline]
    pub fn special_space_mut(&mut self) -> &mut [u8] {
        let special = (self.header().pd_special as usize).min(BLCKSZ);
        &mut self.bytes[special..BLCKSZ]
    }

    /// Fetches the [`ItemIdData`] at a 1-based `offset_num`.
    #[inline]
    pub fn get_item_id(&self, offset_num: OffsetNumber) -> Option<ItemIdData> {
        if offset_num < FIRST_OFFSET_NUMBER {
            return None;
        }
        let idx = (offset_num - 1) as usize;
        self.line_pointers().get(idx).copied()
    }

    /// Fetches the raw item byte slice for a 1-based `offset_num` if the slot is `LpFlags::Normal`.
    /// Returns `Ok(None)` if the slot is `Unused`, `Redirect`, or `Dead`.
    pub fn get_item(&self, offset_num: OffsetNumber) -> Result<Option<&[u8]>, StorageError> {
        self.validate_header()?;
        let lp = self
            .get_item_id(offset_num)
            .ok_or(StorageError::InvalidOffsetNumber(offset_num))?;

        if !lp.is_normal() {
            return Ok(None);
        }

        let off = lp.lp_off() as usize;
        let len = lp.lp_len() as usize;
        let upper = self.header().pd_upper as usize;
        let special = self.header().pd_special as usize;

        if off < upper || !off.is_multiple_of(MAXALIGN) || off.saturating_add(len) > special {
            return Err(StorageError::PageCorrupted {
                reason: "line pointer target falls outside aligned tuple region",
            });
        }

        Ok(Some(&self.bytes[off..off + len]))
    }

    /// Fetches a mutable byte slice for the live `LpFlags::Normal` item at 1-based `offset_num`.
    /// Returns `Ok(None)` if the slot is `Unused`, `Redirect`, or `Dead`.
    pub fn get_item_mut(
        &mut self,
        offset_num: OffsetNumber,
    ) -> Result<Option<&mut [u8]>, StorageError> {
        self.validate_header()?;
        let lp = self
            .get_item_id(offset_num)
            .ok_or(StorageError::InvalidOffsetNumber(offset_num))?;

        if !lp.is_normal() {
            return Ok(None);
        }

        let off = lp.lp_off() as usize;
        let len = lp.lp_len() as usize;
        let upper = self.header().pd_upper as usize;
        let special = self.header().pd_special as usize;

        if off < upper || !off.is_multiple_of(MAXALIGN) || off.saturating_add(len) > special {
            return Err(StorageError::PageCorrupted {
                reason: "line pointer target falls outside aligned tuple region",
            });
        }

        Ok(Some(&mut self.bytes[off..off + len]))
    }

    /// Transitions a 1-based line pointer slot to `LP_DEAD` (`lp_off = 0, lp_len = 0`),
    /// detaching its dead tuple storage for reclamation by [`Self::repair_fragmentation`]
    /// (`ItemIdSetDead` in PostgreSQL).
    pub fn mark_item_dead(&mut self, offset_num: OffsetNumber) -> Result<(), StorageError> {
        self.validate_header()?;
        if offset_num < FIRST_OFFSET_NUMBER || (offset_num as usize) > self.max_offset_number() {
            return Err(StorageError::InvalidOffsetNumber(offset_num));
        }
        let idx = (offset_num - 1) as usize;
        self.line_pointers_mut()[idx] = ItemIdData::new(0, LpFlags::Dead, 0);
        Ok(())
    }

    /// Transitions a 1-based line pointer slot to `LP_REDIRECT` pointing to `target_offset`
    /// within the same page for Heap-Only Tuple (HOT) chains (`ItemIdSetRedirect` in PostgreSQL).
    pub fn set_item_redirect(
        &mut self,
        offset_num: OffsetNumber,
        target_offset: OffsetNumber,
    ) -> Result<(), StorageError> {
        self.validate_header()?;
        let max_off = self.max_offset_number();
        if offset_num < FIRST_OFFSET_NUMBER || (offset_num as usize) > max_off {
            return Err(StorageError::InvalidOffsetNumber(offset_num));
        }
        if target_offset < FIRST_OFFSET_NUMBER || (target_offset as usize) > max_off {
            return Err(StorageError::InvalidOffsetNumber(target_offset));
        }
        let idx = (offset_num - 1) as usize;
        self.line_pointers_mut()[idx] = ItemIdData::new(target_offset, LpFlags::Redirect, 0);
        Ok(())
    }

    /// Marks a 1-based line pointer slot as `LP_UNUSED` and sets `PD_HAS_FREE_LINES`
    /// so future insertions recycle the slot (`ItemIdSetUnused` in PostgreSQL).
    pub fn mark_item_unused(&mut self, offset_num: OffsetNumber) -> Result<(), StorageError> {
        self.validate_header()?;
        if offset_num < FIRST_OFFSET_NUMBER || (offset_num as usize) > self.max_offset_number() {
            return Err(StorageError::InvalidOffsetNumber(offset_num));
        }
        let idx = (offset_num - 1) as usize;
        self.line_pointers_mut()[idx] = ItemIdData::UNUSED;
        self.header_mut().pd_flags |= pd_flags::PD_HAS_FREE_LINES;
        Ok(())
    }

    /// Compacts all live (`LpFlags::Normal`) items tightly toward `pd_special`, reclaiming
    /// fragmented holes left by `LP_DEAD`, `LP_REDIRECT`, and `LP_UNUSED` slots, and truncates
    /// any trailing `LP_UNUSED` line pointers (`PageRepairFragmentation` in PostgreSQL).
    ///
    /// Returns the total increase in contiguous `[pd_lower..pd_upper]` free bytes.
    pub fn repair_fragmentation(&mut self) -> Result<usize, StorageError> {
        self.validate_header()?;
        let old_free = (self.header().pd_upper as usize) - (self.header().pd_lower as usize);
        let old_upper = self.header().pd_upper as usize;
        let special = self.header().pd_special as usize;
        let nlines = self.max_offset_number();

        let mut scratch = [0u8; BLCKSZ];
        let mut new_upper = special;
        let mut last_used_count = 0usize;
        let mut has_unused_before_end = false;

        // First validate and pack every LP_NORMAL payload into `scratch` from `special` downward.
        for idx in 0..nlines {
            let lp = self.line_pointers()[idx];
            match lp.lp_flags() {
                LpFlags::Unused => {}
                LpFlags::Dead | LpFlags::Redirect => {
                    last_used_count = idx + 1;
                }
                LpFlags::Normal => {
                    last_used_count = idx + 1;
                    let off = lp.lp_off() as usize;
                    let len = lp.lp_len() as usize;
                    if off < old_upper
                        || !off.is_multiple_of(MAXALIGN)
                        || off.saturating_add(len) > special
                    {
                        return Err(StorageError::PageCorrupted {
                            reason: "line pointer target out of bounds during defragmentation",
                        });
                    }
                    let aligned_len = maxalign(len);
                    if new_upper.saturating_sub(aligned_len)
                        < SIZEOF_PAGE_HEADER + nlines * size_of::<ItemIdData>()
                    {
                        return Err(StorageError::PageCorrupted {
                            reason: "overlapping live items exceed page capacity",
                        });
                    }
                    new_upper -= aligned_len;
                    scratch[new_upper..new_upper + len]
                        .copy_from_slice(&self.bytes[off..off + len]);
                    self.line_pointers_mut()[idx] =
                        ItemIdData::new(new_upper as u16, LpFlags::Normal, len as u16);
                }
            }
        }

        for idx in 0..last_used_count {
            if self.line_pointers()[idx].lp_flags() == LpFlags::Unused {
                has_unused_before_end = true;
                break;
            }
        }

        let new_lower = SIZEOF_PAGE_HEADER + last_used_count * size_of::<ItemIdData>();
        // Zero newly freed line-pointer tail and unallocated free space, then copy compacted tuples.
        self.bytes[new_lower..new_upper].fill(0);
        self.bytes[new_upper..special].copy_from_slice(&scratch[new_upper..special]);

        let hdr = self.header_mut();
        hdr.pd_lower = new_lower as u16;
        hdr.pd_upper = new_upper as u16;
        if has_unused_before_end {
            hdr.pd_flags |= pd_flags::PD_HAS_FREE_LINES;
        } else {
            hdr.pd_flags &= !pd_flags::PD_HAS_FREE_LINES;
        }
        if new_upper > new_lower {
            hdr.pd_flags &= !pd_flags::PD_PAGE_FULL;
        }

        let new_free = new_upper - new_lower;
        Ok(new_free.saturating_sub(old_free))
    }

    /// Inserts a serialized item (e.g., an encoded heap or index tuple) into the page,
    /// placing the payload at an 8-byte `MAXALIGN` boundary growing upward from `pd_upper`
    /// and returning its 1-based [`OffsetNumber`] (`PageAddItem` in PostgreSQL).
    pub fn add_item(&mut self, item: &[u8]) -> Result<OffsetNumber, StorageError> {
        self.validate_header()?;
        if item.is_empty() || item.len() > MAX_PAGE_ITEM_SIZE {
            return Err(StorageError::InvalidTupleLayout {
                reason: "item length must be within 1..=MAX_PAGE_ITEM_SIZE",
            });
        }

        let aligned_len = maxalign(item.len());

        // Check whether an existing LP_UNUSED slot can be recycled.
        let mut reuse_idx: Option<usize> = None;
        let mut remaining_free_lines = false;
        if (self.header().pd_flags & pd_flags::PD_HAS_FREE_LINES) != 0 {
            for (idx, lp) in self.line_pointers().iter().enumerate() {
                if lp.lp_flags() == LpFlags::Unused {
                    if reuse_idx.is_none() {
                        reuse_idx = Some(idx);
                    } else {
                        remaining_free_lines = true;
                        break;
                    }
                }
            }
            if reuse_idx.is_none() {
                self.header_mut().pd_flags &= !pd_flags::PD_HAS_FREE_LINES;
            }
        }

        let line_ptr_cost = if reuse_idx.is_some() {
            0
        } else {
            size_of::<ItemIdData>()
        };

        let lower = self.header().pd_lower as usize;
        let upper = self.header().pd_upper as usize;
        let available = upper.saturating_sub(lower);
        let needed = aligned_len + line_ptr_cost;

        if available < needed {
            self.header_mut().pd_flags |= pd_flags::PD_PAGE_FULL;
            return Err(StorageError::PageFull { needed, available });
        }

        let new_upper = upper - aligned_len;
        let slot_idx = match reuse_idx {
            Some(idx) => {
                if !remaining_free_lines {
                    self.header_mut().pd_flags &= !pd_flags::PD_HAS_FREE_LINES;
                }
                idx
            }
            None => {
                let idx = self.max_offset_number();
                if idx >= u16::MAX as usize {
                    return Err(StorageError::InvalidOffsetNumber(u16::MAX));
                }
                self.header_mut().pd_lower = (lower + size_of::<ItemIdData>()) as u16;
                idx
            }
        };

        // Copy item payload and zero any trailing alignment slack bytes for deterministic disk pages.
        self.bytes[new_upper..new_upper + item.len()].copy_from_slice(item);
        if aligned_len > item.len() {
            self.bytes[new_upper + item.len()..new_upper + aligned_len].fill(0);
        }

        self.header_mut().pd_upper = new_upper as u16;
        self.line_pointers_mut()[slot_idx] =
            ItemIdData::new(new_upper as u16, LpFlags::Normal, item.len() as u16);

        Ok((slot_idx + 1) as OffsetNumber)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn page_header_layout_matches_postgres_bufpage_h() {
        assert_eq!(size_of::<PageHeaderData>(), SIZEOF_PAGE_HEADER);
        assert_eq!(align_of::<PageHeaderData>(), 8);
        assert_eq!(offset_of!(PageHeaderData, pd_lsn), 0);
        assert_eq!(offset_of!(PageHeaderData, pd_checksum), 8);
        assert_eq!(offset_of!(PageHeaderData, pd_flags), 10);
        assert_eq!(offset_of!(PageHeaderData, pd_lower), 12);
        assert_eq!(offset_of!(PageHeaderData, pd_upper), 14);
        assert_eq!(offset_of!(PageHeaderData, pd_special), 16);
        assert_eq!(offset_of!(PageHeaderData, pd_pagesize_version), 18);
        assert_eq!(offset_of!(PageHeaderData, pd_prune_xid), 20);

        assert_eq!(size_of::<Page>(), BLCKSZ);
        assert_eq!(align_of::<Page>(), 8);
    }

    #[test]
    fn item_id_bitfield_matches_postgres_itemid_h() {
        assert_eq!(size_of::<ItemIdData>(), 4);
        assert_eq!(align_of::<ItemIdData>(), 4);

        for flag in [
            LpFlags::Unused,
            LpFlags::Normal,
            LpFlags::Redirect,
            LpFlags::Dead,
        ] {
            let lp = ItemIdData::new(8128, flag, 73);
            assert_eq!(lp.lp_off(), 8128);
            assert_eq!(lp.lp_flags(), flag);
            assert_eq!(lp.lp_len(), 73);
        }
    }

    #[test]
    fn page_insert_reuse_slot_and_exhaustion() {
        let mut page = Page::new_heap();
        assert_eq!(page.header().pd_lower, 24);
        assert_eq!(page.header().pd_upper, 8192);
        assert_eq!(page.header().pd_special, 8192);
        assert_eq!(page.header().pagesize(), 8192);
        assert_eq!(page.header().layout_version(), 4);
        assert_eq!(page.heap_free_space(), 8192 - 24 - 4);

        let item = [0xAAu8; 37];

        let off1 = page.add_item(&item).expect("insert 1");
        let off2 = page.add_item(&item).expect("insert 2");
        assert_eq!(off1, 1);
        assert_eq!(off2, 2);
        assert_eq!(page.max_offset_number(), 2);
        // maxalign(37) == 40 bytes per item
        assert_eq!(page.header().pd_lower, 24 + 8);
        assert_eq!(page.header().pd_upper, 8192 - 80);

        // Mark slot 1 LP_UNUSED + PD_HAS_FREE_LINES and verify add_item recycles slot 1.
        page.line_pointers_mut()[0] = ItemIdData::UNUSED;
        page.header_mut().pd_flags |= pd_flags::PD_HAS_FREE_LINES;
        let recycled = page.add_item(&item).expect("recycle slot 1");
        assert_eq!(recycled, 1);
        assert_eq!(page.max_offset_number(), 2);
        assert_eq!(page.header().pd_flags & pd_flags::PD_HAS_FREE_LINES, 0);

        let stored = page.get_item(1).expect("valid page").expect("live slot");
        assert_eq!(stored, &item);
    }

    #[test]
    fn corrupted_header_never_causes_out_of_bounds_slice() {
        let mut page = Page::new_heap();
        page.header_mut().pd_lower = 60_000;
        page.header_mut().pd_upper = 12;
        page.header_mut().pd_special = 65_000;

        assert!(page.validate_header().is_err());
        assert!(page.line_pointers().len() <= (BLCKSZ - SIZEOF_PAGE_HEADER) / 4);
        assert_eq!(page.free_space().len(), 0);
        assert_eq!(page.special_space().len(), 0);
        assert!(page.get_item(1).is_err());
    }
}
