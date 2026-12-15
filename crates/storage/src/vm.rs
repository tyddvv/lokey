//! Visibility Map (`_vm` fork, matching PostgreSQL `visibilitymap.c`).
//!
//! Packs **2 bits per heap block** (`ALL_VISIBLE`, `ALL_FROZEN`) into 8 KB pages after the
//! 24-byte `PageHeaderData` (`32,672` heap pages = ~255.25 MiB of heap per 8 KB VM page).
//! For a 1-billion-row table (~10M heap blocks), the entire Visibility Map occupies ~2.5 MiB,
//! fitting inside L3 cache so analytical scans bypass per-tuple MVCC CLOG lookups.

use lokey_common::{BlockNumber, ForkNumber, RelFileLocator};

use crate::error::StorageError;
use crate::page::{BLCKSZ, Page, SIZEOF_PAGE_HEADER};
use crate::smgr::MdStorageManager;

const VM_PAYLOAD_BYTES: usize = BLCKSZ - SIZEOF_PAGE_HEADER;
const BITS_PER_HEAP_BLOCK: usize = 2;
const HEAP_BLOCKS_PER_BYTE: usize = 8 / BITS_PER_HEAP_BLOCK;

/// Number of heap blocks covered by a single 8 KB Visibility Map page (`32,672`).
pub const VM_BLOCKS_PER_PAGE: usize = VM_PAYLOAD_BYTES * HEAP_BLOCKS_PER_BYTE;

/// 2-bit visibility state of a single heap page inside `<rel>_vm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmFlags(u8);

impl VmFlags {
    pub const NONE: Self = Self(0);
    /// Every tuple on the heap page is visible to all current and future MVCC snapshots.
    pub const ALL_VISIBLE: Self = Self(0b01);
    /// Every tuple on the heap page is frozen (`ALL_FROZEN` always implies `ALL_VISIBLE`).
    pub const ALL_FROZEN: Self = Self(0b11);

    #[inline]
    pub const fn is_all_visible(self) -> bool {
        (self.0 & 0b01) != 0
    }

    #[inline]
    pub const fn is_all_frozen(self) -> bool {
        (self.0 & 0b10) != 0
    }

    #[inline]
    const fn bits(self) -> u8 {
        self.0 & 0b11
    }
}

/// Fork-level Visibility Map accessor backed by [`MdStorageManager`] (`<rel>_vm`).
#[derive(Debug)]
pub struct VisibilityMap<'a> {
    smgr: &'a MdStorageManager,
}

impl<'a> VisibilityMap<'a> {
    #[inline]
    pub const fn new(smgr: &'a MdStorageManager) -> Self {
        Self { smgr }
    }

    /// Sets `flags` (`ALL_VISIBLE` or `ALL_FROZEN`) on `heap_block` inside `<rel>_vm`.
    pub fn set(
        &self,
        locator: RelFileLocator,
        heap_block: BlockNumber,
        flags: VmFlags,
    ) -> Result<(), StorageError> {
        let (vm_block, byte_off, shift) = vm_address(heap_block);
        self.smgr
            .extend_with(locator, ForkNumber::Vm, vm_block + 1, |_| Page::new_heap())?;

        let mut page = Page::new_heap();
        self.smgr
            .read_page(locator, ForkNumber::Vm, vm_block, &mut page)?;

        let old = page.bytes[byte_off];
        let updated = old | (flags.bits() << shift);
        if updated != old {
            page.bytes[byte_off] = updated;
            self.smgr
                .write_page(locator, ForkNumber::Vm, vm_block, &mut page)?;
        }
        Ok(())
    }

    /// Clears both `ALL_VISIBLE` and `ALL_FROZEN` bits for `heap_block` (called on `INSERT`/`UPDATE`/`DELETE`).
    pub fn clear(
        &self,
        locator: RelFileLocator,
        heap_block: BlockNumber,
    ) -> Result<(), StorageError> {
        let (vm_block, byte_off, shift) = vm_address(heap_block);
        let total_vm_blocks = self.smgr.nblocks(locator, ForkNumber::Vm)?;
        if vm_block >= total_vm_blocks {
            return Ok(());
        }

        let mut page = Page::new_heap();
        self.smgr
            .read_page(locator, ForkNumber::Vm, vm_block, &mut page)?;

        let mask = !(0b11u8 << shift);
        let old = page.bytes[byte_off];
        let updated = old & mask;
        if updated != old {
            page.bytes[byte_off] = updated;
            self.smgr
                .write_page(locator, ForkNumber::Vm, vm_block, &mut page)?;
        }
        Ok(())
    }

    /// Reads the current [`VmFlags`] of `heap_block` (returns `VmFlags::NONE` if `_vm` is not yet extended).
    pub fn status(
        &self,
        locator: RelFileLocator,
        heap_block: BlockNumber,
    ) -> Result<VmFlags, StorageError> {
        let (vm_block, byte_off, shift) = vm_address(heap_block);
        let total_vm_blocks = self.smgr.nblocks(locator, ForkNumber::Vm)?;
        if vm_block >= total_vm_blocks {
            return Ok(VmFlags::NONE);
        }

        let mut page = Page::new_heap();
        self.smgr
            .read_page(locator, ForkNumber::Vm, vm_block, &mut page)?;
        let bits = (page.bytes[byte_off] >> shift) & 0b11;
        Ok(VmFlags(bits))
    }
}

#[inline]
const fn vm_address(heap_block: BlockNumber) -> (BlockNumber, usize, usize) {
    let idx = heap_block as usize;
    let vm_block = (idx / VM_BLOCKS_PER_PAGE) as BlockNumber;
    let in_page = idx % VM_BLOCKS_PER_PAGE;
    let byte_off = SIZEOF_PAGE_HEADER + (in_page / HEAP_BLOCKS_PER_BYTE);
    let shift = (in_page % HEAP_BLOCKS_PER_BYTE) * BITS_PER_HEAP_BLOCK;
    (vm_block, byte_off, shift)
}
