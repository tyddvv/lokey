//! Error types for the shared buffer manager.

use std::fmt;
use std::io;

use lokey_storage::StorageError;

use crate::tag::BufferTag;

/// Errors returned by [`crate::BufferPool`] operations.
#[derive(Debug)]
pub enum BufferError {
    /// Underlying storage-manager (`smgr`) read, write, extend, or truncate failure.
    Storage(StorageError),
    /// The WAL could not be flushed up to a dirty page's `pd_lsn` before write-out,
    /// so the WAL-before-data rule forbids writing the page.
    WalFlush(io::Error),
    /// The clock sweep completed a full pass over every buffer without finding an
    /// unpinned one (`"no unpinned buffers available"` in PostgreSQL `freelist.c`).
    NoUnpinnedBuffers,
    /// A buffer that had to be invalidated (relation truncate / drop) is still pinned.
    BufferPinned(BufferTag),
}

impl From<StorageError> for BufferError {
    fn from(err: StorageError) -> Self {
        Self::Storage(err)
    }
}

impl fmt::Display for BufferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(err) => write!(f, "buffer storage error: {err}"),
            Self::WalFlush(err) => write!(f, "failed to flush WAL before page write: {err}"),
            Self::NoUnpinnedBuffers => write!(f, "no unpinned buffers available"),
            Self::BufferPinned(tag) => write!(f, "buffer {tag} is still pinned"),
        }
    }
}

impl std::error::Error for BufferError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(err) => Some(err),
            Self::WalFlush(err) => Some(err),
            _ => None,
        }
    }
}
