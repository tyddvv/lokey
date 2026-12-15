//! B-Tree index page layout and opaque special-space metadata (`nbtree.h`).

use lokey_common::BlockNumber;

/// Sentinel sibling link value in PostgreSQL B-Tree pages (`P_NONE = 0`, as block 0 is the metapage).
pub const BT_P_NONE: BlockNumber = 0;

/// Exact byte size of [`BtPageOpaqueData`] stored in a B-Tree page's tail special space.
pub const SIZEOF_BT_PAGE_OPAQUE: usize = 16;

/// 5. Special Space for a B-Tree index page (16 bytes; heap pages have none).
///
/// Mirrors PostgreSQL `BTPageOpaqueData` (`src/include/access/nbtree.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BtPageOpaqueData {
    /// Left sibling block number (or [`BT_P_NONE`]).
    pub btpo_prev: BlockNumber,
    /// Right sibling block number (or [`BT_P_NONE`]).
    pub btpo_next: BlockNumber,
    /// Tree level (`0` = leaf page).
    pub btpo_level: u32,
    /// Page type/state flags (see [`bt_page_flags`]).
    pub btpo_flags: u16,
    /// `VACUUM` split cycle ID.
    pub btpo_cycleid: u16,
}

/// Bitmask constants for [`BtPageOpaqueData::btpo_flags`].
pub mod bt_page_flags {
    pub const BTP_LEAF: u16 = 1 << 0;
    pub const BTP_ROOT: u16 = 1 << 1;
    pub const BTP_DELETED: u16 = 1 << 2;
    pub const BTP_META: u16 = 1 << 3;
    pub const BTP_HALF_DEAD: u16 = 1 << 4;
    pub const BTP_SPLIT_END: u16 = 1 << 5;
    pub const BTP_HAS_GARBAGE: u16 = 1 << 6;
}

#[cfg(test)]
mod tests {
    use super::*;
    use lokey_storage::{BLCKSZ, Page};
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn bt_page_opaque_matches_postgres_nbtree_h() {
        assert_eq!(size_of::<BtPageOpaqueData>(), SIZEOF_BT_PAGE_OPAQUE);
        assert_eq!(align_of::<BtPageOpaqueData>(), 4);
        assert_eq!(offset_of!(BtPageOpaqueData, btpo_prev), 0);
        assert_eq!(offset_of!(BtPageOpaqueData, btpo_next), 4);
        assert_eq!(offset_of!(BtPageOpaqueData, btpo_level), 8);
        assert_eq!(offset_of!(BtPageOpaqueData, btpo_flags), 12);
        assert_eq!(offset_of!(BtPageOpaqueData, btpo_cycleid), 14);

        let page = Page::new_with_special(SIZEOF_BT_PAGE_OPAQUE).expect("valid btree page");
        assert_eq!(page.header().pd_special as usize, BLCKSZ - 16);
        assert_eq!(page.special_space().len(), 16);
    }
}
