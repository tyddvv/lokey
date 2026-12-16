//! Buffer pool manager, frame table, eviction policies, and asynchronous disk scheduler.
//!
//! A faithful port of PostgreSQL's shared buffer manager (`src/backend/storage/buffer/`):
//!
//! | PostgreSQL                 | Lokey                                   |
//! |----------------------------|-----------------------------------------|
//! | `BufferTag`                | [`BufferTag`]                           |
//! | `BufferDesc` / state word  | `desc::BufferDesc`                      |
//! | `buf_table.c`              | `table::BufTable` (128 partitions)      |
//! | `freelist.c` clock sweep   | `freelist::StrategyControl`             |
//! | `BufferAccessStrategy`     | [`BufferAccessStrategy`] (ring buffers) |
//! | `bufmgr.c`                 | [`BufferPool`] over [`lokey_storage::MdStorageManager`] |
//! | `bgwriter.c`               | [`BackgroundWriter`]                    |

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/tyddvv/lokey/main/assets/logo.png",
    html_favicon_url = "https://raw.githubusercontent.com/tyddvv/lokey/main/assets/logo.png"
)]

mod bgwriter;
mod desc;
mod error;
mod freelist;
mod guard;
mod manager;
mod table;
mod tag;
mod wal;

pub use bgwriter::{BackgroundWriter, DEFAULT_BGWRITER_DELAY, DEFAULT_BGWRITER_LRU_MAXPAGES};
pub use desc::{BM_MAX_USAGE_COUNT, BufferStateSnapshot};
pub use error::BufferError;
pub use freelist::{BufferAccessStrategy, BufferAccessStrategyType};
pub use guard::{BufferReadGuard, BufferWriteGuard, PinnedBuffer};
pub use manager::{BufferPool, BufferPoolStats, ReadBufferMode};
pub use table::NUM_BUFFER_PARTITIONS;
pub use tag::{BufferId, BufferTag};
pub use wal::{NoopWal, WalFlusher};
