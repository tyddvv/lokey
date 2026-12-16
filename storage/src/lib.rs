//! Low-level page layout, relation segments, free space map, and disk I/O primitives.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/tyddvv/lokey/main/assets/logo.png",
    html_favicon_url = "https://raw.githubusercontent.com/tyddvv/lokey/main/assets/logo.png"
)]

pub mod checksum;
pub mod cluster;
pub mod config;
pub mod control;
pub mod datum;
pub mod error;
pub mod fsm;
pub mod page;
pub mod pglz;
pub mod smgr;
pub mod toast;
pub mod tuple;
pub mod vm;

pub use checksum::{crc32c, pg_checksum_page};
pub use cluster::ClusterDataDir;
pub use config::PgConfig;
pub use control::{ControlFileData, DbState, PG_CONTROL_FILE_SIZE, PG_CONTROL_VERSION};
pub use datum::{
    DataType, Datum, MAX_TIME_OF_DAY_MICROS, NumericSign, POSTGRES_EPOCH_UNIX_DAYS,
    POSTGRES_EPOCH_UNIX_MICROS, PgNumeric, SIZEOF_TOAST_POINTER_VARLENA, TOAST_TUPLE_THRESHOLD,
    ToastPointer, decode_column, decode_row, encode_row,
};
pub use error::StorageError;
pub use fsm::{FSM_BLOCKS_PER_PAGE, FSM_GRAIN_BYTES, FreeSpaceMap, FsmPage};
pub use page::{
    BLCKSZ, ItemIdData, LpFlags, MAX_PAGE_ITEM_SIZE, MAXALIGN, PG_PAGE_LAYOUT_VERSION, Page,
    PageHeaderData, SIZEOF_PAGE_HEADER, maxalign, pd_flags,
};
pub use pglz::{PGLZ_MIN_INPUT_BYTES, pglz_compress, pglz_decompress};
pub use smgr::MdStorageManager;
pub use toast::{TOAST_MAX_CHUNK_SIZE, TOAST_TUPLE_TARGET, ToastTable};
pub use tuple::{
    HeapTuple, HeapTupleHeaderData, SIZEOF_HEAP_TUPLE_HEADER, heap_infomask, heap_infomask2,
};
pub use vm::{VM_BLOCKS_PER_PAGE, VisibilityMap, VmFlags};
