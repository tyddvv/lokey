//! Error types for the physical storage layer.

use std::fmt;
use std::io;
use std::path::PathBuf;

use lokey_common::{BlockNumber, OffsetNumber, RelPathError};

/// Errors returned by low-level page, tuple, cluster bootstrap, and segment I/O operations.
#[derive(Debug)]
pub enum StorageError {
    /// Underlying OS filesystem or positional I/O error.
    Io(io::Error),
    /// Invalid relation locator or tablespace routing.
    RelPath(RelPathError),
    /// Target `$PGDATA` directory already exists and is non-empty during `initdb`.
    ClusterDirNotEmpty(PathBuf),
    /// Missing expected `$PGDATA` directory or file on cluster open.
    MissingClusterPath(PathBuf),
    /// `global/pg_control` failed magic, size, version, or CRC32C validation.
    ControlFileCorrupted { reason: &'static str },
    /// Invalid directive or value in `postgresql.conf`.
    ConfigParse { line: usize, message: String },
    /// Requested special-space size exceeds page capacity.
    InvalidSpecialSize { requested: usize },
    /// On-disk page header or line pointer failed structural validation.
    PageCorrupted { reason: &'static str },
    /// Computed 16-bit page checksum did not match `pd_checksum` on disk.
    ChecksumMismatch {
        block_num: BlockNumber,
        expected: u16,
        actual: u16,
    },
    /// Attempted to read a block number beyond the current end of the relation fork.
    BlockOutOfRange {
        block_num: BlockNumber,
        total_blocks: BlockNumber,
    },
    /// Page lacks contiguous free space for the requested item and line pointer.
    PageFull { needed: usize, available: usize },
    /// Line pointer slot number is 0 or exceeds `max_offset_number` / page limits.
    InvalidOffsetNumber(OffsetNumber),
    /// Heap tuple header, null bitmap, or alignment violates PostgreSQL layout rules.
    InvalidTupleLayout { reason: &'static str },
}

impl From<io::Error> for StorageError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<RelPathError> for StorageError {
    fn from(err: RelPathError) -> Self {
        Self::RelPath(err)
    }
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "storage I/O error: {err}"),
            Self::RelPath(err) => write!(f, "invalid relation path: {err}"),
            Self::ClusterDirNotEmpty(path) => {
                write!(f, "cluster data directory is not empty: {}", path.display())
            }
            Self::MissingClusterPath(path) => {
                write!(f, "missing cluster path: {}", path.display())
            }
            Self::ControlFileCorrupted { reason } => {
                write!(f, "corrupted pg_control file: {reason}")
            }
            Self::ConfigParse { line, message } => {
                write!(f, "postgresql.conf parse error at line {line}: {message}")
            }
            Self::InvalidSpecialSize { requested } => {
                write!(f, "invalid page special space size: {requested} bytes")
            }
            Self::PageCorrupted { reason } => write!(f, "corrupted page: {reason}"),
            Self::ChecksumMismatch {
                block_num,
                expected,
                actual,
            } => write!(
                f,
                "page checksum mismatch at block {block_num}: header has {expected:#06x}, computed {actual:#06x}"
            ),
            Self::BlockOutOfRange {
                block_num,
                total_blocks,
            } => write!(
                f,
                "block {block_num} out of range (fork has {total_blocks} blocks)"
            ),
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

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::RelPath(err) => Some(err),
            _ => None,
        }
    }
}
