//! Write-ahead-log hook enforcing the WAL-before-data rule on page write-out.

use std::fmt;
use std::io;

use lokey_common::Lsn;

/// Interface the buffer manager uses to make sure WAL is durable up to a page's `pd_lsn`
/// before that page is written to disk (`XLogFlush` / `XLogNeedsFlush` in PostgreSQL).
pub trait WalFlusher: Send + Sync + fmt::Debug {
    /// Blocks until WAL has been durably flushed up to at least `upto`.
    fn flush(&self, upto: Lsn) -> io::Result<()>;

    /// Returns `true` if writing a page stamped with `lsn` would first require a WAL flush.
    fn needs_flush(&self, lsn: Lsn) -> bool;
}

/// Placeholder WAL that treats every LSN as already durable (used until `wal/` lands).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopWal;

impl WalFlusher for NoopWal {
    fn flush(&self, _upto: Lsn) -> io::Result<()> {
        Ok(())
    }

    fn needs_flush(&self, _lsn: Lsn) -> bool {
        false
    }
}
