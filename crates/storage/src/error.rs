//! Error types for the physical storage layer.

use std::fmt;

use lokey_common::OffsetNumber;

/// Errors returned by low-level page, tuple, and disk storage operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageError {
    /// Requested special-space size exceeds page capacity.
    InvalidSpecialSize { requested: usize },
    /// On-disk page header or line pointer failed structural validation.
    PageCorrupted { reason: &'static str },
    /// Page lacks contiguous free space for the requested item and line pointer.
    PageFull { needed: usize, available: usize },
    /// Line pointer slot number is 0 or exceeds `max_offset_number` / page limits.
    InvalidOffsetNumber(OffsetNumber),
    /// Heap tuple header, null bitmap, or alignment violates PostgreSQL layout rules.
    InvalidTupleLayout { reason: &'static str },
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSpecialSize { requested } => {
                write!(f, "invalid page special space size: {requested} bytes")
            }
            Self::PageCorrupted { reason } => write!(f, "corrupted page: {reason}"),
            Self::PageFull { needed, available } => {
                write!(
                    f,
                    "page full: needed {needed} bytes, only {available} bytes available"
                )
            }
            Self::InvalidOffsetNumber(off) => write!(f, "invalid page offset number: {off}"),
            Self::InvalidTupleLayout { reason } => write!(f, "invalid heap tuple layout: {reason}"),
        }
    }
}

impl std::error::Error for StorageError {}
