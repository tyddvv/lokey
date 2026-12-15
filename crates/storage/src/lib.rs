//! Low-level page layout, relation segments, free space map, and disk I/O primitives.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/tyddvv/lokey/main/assets/logo.png",
    html_favicon_url = "https://raw.githubusercontent.com/tyddvv/lokey/main/assets/logo.png"
)]

pub mod checksum;
pub mod error;
pub mod page;
pub mod tuple;

pub use checksum::{crc32c, pg_checksum_page};
pub use error::StorageError;
pub use page::{
    BLCKSZ, ItemIdData, LpFlags, MAX_PAGE_ITEM_SIZE, MAXALIGN, PG_PAGE_LAYOUT_VERSION, Page,
    PageHeaderData, SIZEOF_PAGE_HEADER, maxalign, pd_flags,
};
pub use tuple::{
    HeapTuple, HeapTupleHeaderData, SIZEOF_HEAP_TUPLE_HEADER, heap_infomask, heap_infomask2,
};
