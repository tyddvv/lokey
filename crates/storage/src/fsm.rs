//! Free Space Map (`_fsm` fork, matching PostgreSQL `src/backend/storage/freespace/fsmpage.c`).
//!
//! Each 8 KB FSM page stores a complete binary max-heap tree of `u8` categories where each byte
//! encodes free space in 32-byte increments (`avail_bytes / 32`), covering `4,082` heap pages
//! (~32 MiB of relation data) per FSM page with $O(\log 4082)$ update and search time.

use lokey_common::{BlockNumber, ForkNumber, RelFileLocator};

use crate::error::StorageError;
use crate::page::{Page, SIZEOF_PAGE_HEADER};
use crate::smgr::MdStorageManager;

/// Granularity of a single FSM category step in bytes (`255 * 32 = 8,160` bytes max).
pub const FSM_GRAIN_BYTES: usize = 32;

/// Byte offset inside an 8 KB FSM page where the binary max-heap `nodes[]` array starts
/// (24-byte `PageHeaderData` + 4-byte `fp_next_slot` cursor).
const FSM_NODES_OFFSET: usize = SIZEOF_PAGE_HEADER + 4;

/// Number of internal max-heap nodes per 8 KB FSM page (`indices 0..4081`).
pub const FSM_NON_LEAF_NODES: usize = 4081;

/// Number of heap blocks tracked per 8 KB FSM leaf page (`indices 4081..8163`).
pub const FSM_BLOCKS_PER_PAGE: usize = 4082;

/// Total binary tree nodes stored per FSM page (`4081 + 4082 = 8163`; `28 + 8163 = 8191 < 8192`).
const FSM_TOTAL_NODES: usize = FSM_NON_LEAF_NODES + FSM_BLOCKS_PER_PAGE;

#[inline]
const fn avail_to_category(avail_bytes: usize) -> u8 {
    let cat = avail_bytes / FSM_GRAIN_BYTES;
    if cat > u8::MAX as usize {
        u8::MAX
    } else {
        cat as u8
    }
}

#[inline]
const fn needed_to_category(needed_bytes: usize) -> Option<u8> {
    if needed_bytes == 0 {
        return Some(1);
    }
    let cat = needed_bytes.div_ceil(FSM_GRAIN_BYTES);
    if cat > u8::MAX as usize {
        None
    } else {
        Some(cat as u8)
    }
}

/// Low-level binary max-heap manipulator over a single 8 KB FSM [`Page`].
#[derive(Debug)]
pub struct FsmPage;

impl FsmPage {
    #[inline]
    fn nodes(page: &Page) -> &[u8] {
        &page.bytes[FSM_NODES_OFFSET..FSM_NODES_OFFSET + FSM_TOTAL_NODES]
    }

    #[inline]
    fn nodes_mut(page: &mut Page) -> &mut [u8] {
        &mut page.bytes[FSM_NODES_OFFSET..FSM_NODES_OFFSET + FSM_TOTAL_NODES]
    }

    /// Root maximum category present anywhere on this FSM page.
    #[inline]
    pub fn max_category(page: &Page) -> u8 {
        Self::nodes(page)[0]
    }

    /// Reads the stored free-space category (`0..=255`) for `slot` (`0..FSM_BLOCKS_PER_PAGE`).
    #[inline]
    pub fn get_slot_category(page: &Page, slot: usize) -> u8 {
        debug_assert!(slot < FSM_BLOCKS_PER_PAGE);
        Self::nodes(page)[FSM_NON_LEAF_NODES + slot]
    }

    /// Sets `slot` (`0..FSM_BLOCKS_PER_PAGE`) to `category` and bubbles max-heap invariants to root.
    pub fn set_slot_category(page: &mut Page, slot: usize, category: u8) {
        assert!(slot < FSM_BLOCKS_PER_PAGE, "FSM leaf slot out of bounds");
        let nodes = Self::nodes_mut(page);
        let mut idx = FSM_NON_LEAF_NODES + slot;
        if nodes[idx] == category {
            return;
        }
        nodes[idx] = category;

        while idx > 0 {
            let parent = (idx - 1) / 2;
            let left = 2 * parent + 1;
            let right = left + 1;
            let new_parent_val = nodes[left].max(nodes[right]);
            if nodes[parent] == new_parent_val {
                break;
            }
            nodes[parent] = new_parent_val;
            idx = parent;
        }
    }

    /// Descends the binary max-heap in $O(\log N)$ steps to locate a leaf slot (`0..FSM_BLOCKS_PER_PAGE`)
    /// with category `>= min_category`, rotating `fp_next_slot` to spread sequential allocations.
    pub fn search_slot(page: &mut Page, min_category: u8) -> Option<usize> {
        if Self::max_category(page) < min_category {
            return None;
        }

        let next_slot = u32::from_le_bytes([
            page.bytes[SIZEOF_PAGE_HEADER],
            page.bytes[SIZEOF_PAGE_HEADER + 1],
            page.bytes[SIZEOF_PAGE_HEADER + 2],
            page.bytes[SIZEOF_PAGE_HEADER + 3],
        ]) as usize;
        let prefer_right_bias = (next_slot & 1) != 0;

        let nodes = Self::nodes(page);
        let mut idx = 0usize;
        while idx < FSM_NON_LEAF_NODES {
            let left = 2 * idx + 1;
            let right = left + 1;
            let left_ok = nodes[left] >= min_category;
            let right_ok = nodes[right] >= min_category;

            idx = match (left_ok, right_ok) {
                (true, true) => {
                    if prefer_right_bias {
                        right
                    } else {
                        left
                    }
                }
                (true, false) => left,
                (false, true) => right,
                (false, false) => return None,
            };
        }

        let slot = idx - FSM_NON_LEAF_NODES;
        let updated_next = ((slot + 1) % FSM_BLOCKS_PER_PAGE) as u32;
        page.bytes[SIZEOF_PAGE_HEADER..SIZEOF_PAGE_HEADER + 4]
            .copy_from_slice(&updated_next.to_le_bytes());
        Some(slot)
    }
}

/// Fork-level Free Space Map accessor backed by [`MdStorageManager`] (`<rel>_fsm`).
#[derive(Debug)]
pub struct FreeSpaceMap<'a> {
    smgr: &'a MdStorageManager,
}

impl<'a> FreeSpaceMap<'a> {
    #[inline]
    pub const fn new(smgr: &'a MdStorageManager) -> Self {
        Self { smgr }
    }

    /// Records that `heap_block` of `locator` currently has `avail_bytes` of free space.
    pub fn record_free_space(
        &self,
        locator: RelFileLocator,
        heap_block: BlockNumber,
        avail_bytes: usize,
    ) -> Result<(), StorageError> {
        let fsm_block = (heap_block as usize / FSM_BLOCKS_PER_PAGE) as BlockNumber;
        let slot = (heap_block as usize) % FSM_BLOCKS_PER_PAGE;
        let cat = avail_to_category(avail_bytes);

        self.smgr
            .extend_with(locator, ForkNumber::Fsm, fsm_block + 1, |_| {
                Page::new_heap()
            })?;

        let mut page = Page::new_heap();
        self.smgr
            .read_page(locator, ForkNumber::Fsm, fsm_block, &mut page)?;
        FsmPage::set_slot_category(&mut page, slot, cat);
        self.smgr
            .write_page(locator, ForkNumber::Fsm, fsm_block, &mut page)?;
        Ok(())
    }

    /// Returns the approximate recorded free bytes (rounded down to 32-byte steps) for `heap_block`.
    pub fn get_free_space(
        &self,
        locator: RelFileLocator,
        heap_block: BlockNumber,
    ) -> Result<usize, StorageError> {
        let fsm_block = (heap_block as usize / FSM_BLOCKS_PER_PAGE) as BlockNumber;
        let slot = (heap_block as usize) % FSM_BLOCKS_PER_PAGE;

        let total_fsm_blocks = self.smgr.nblocks(locator, ForkNumber::Fsm)?;
        if fsm_block >= total_fsm_blocks {
            return Ok(0);
        }

        let mut page = Page::new_heap();
        self.smgr
            .read_page(locator, ForkNumber::Fsm, fsm_block, &mut page)?;
        Ok((FsmPage::get_slot_category(&page, slot) as usize) * FSM_GRAIN_BYTES)
    }

    /// Searches `<rel>_fsm` for a `BlockNumber` with at least `needed_bytes` of free space.
    pub fn search_page_with_space(
        &self,
        locator: RelFileLocator,
        needed_bytes: usize,
    ) -> Result<Option<BlockNumber>, StorageError> {
        let Some(min_cat) = needed_to_category(needed_bytes) else {
            return Ok(None);
        };

        let total_fsm_blocks = self.smgr.nblocks(locator, ForkNumber::Fsm)?;
        let mut page = Page::new_heap();

        for fsm_block in 0..total_fsm_blocks {
            self.smgr
                .read_page(locator, ForkNumber::Fsm, fsm_block, &mut page)?;
            if let Some(slot) = FsmPage::search_slot(&mut page, min_cat) {
                self.smgr
                    .write_page(locator, ForkNumber::Fsm, fsm_block, &mut page)?;
                let heap_block = (fsm_block as usize) * FSM_BLOCKS_PER_PAGE + slot;
                return Ok(Some(heap_block as BlockNumber));
            }
        }
        Ok(None)
    }
}
