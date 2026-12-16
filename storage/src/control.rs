//! Cluster control file (`$PGDATA/global/pg_control`, matching PostgreSQL `pg_control.h`).

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

use lokey_common::{
    FIRST_NORMAL_OID, FIRST_NORMAL_TXN_ID, Lsn, Oid, RELSEG_SIZE, TxnId, WAL_SEGMENT_SIZE,
};

use crate::checksum::crc32c;
use crate::error::StorageError;
use crate::page::BLCKSZ;

/// Physical file size of `global/pg_control` (padded to 8 KB like PostgreSQL `PG_CONTROL_FILE_SIZE`
/// so updates occur within a single atomic filesystem block).
pub const PG_CONTROL_FILE_SIZE: usize = BLCKSZ;

/// Version identifier for Lokey's PostgreSQL-17-style `pg_control` binary layout.
pub const PG_CONTROL_VERSION: u32 = 1700;

/// Serialized payload bytes preceding the trailing 4-byte CRC32C field.
const CONTROL_PAYLOAD_LEN: usize = 64;

/// Lifecycle state recorded in `global/pg_control` (`DBState` in PostgreSQL).
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbState {
    Shutdowned = 0,
    ShutdownInProgress = 1,
    InCrashRecovery = 2,
    InProduction = 3,
}

impl DbState {
    const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Shutdowned),
            1 => Some(Self::ShutdownInProgress),
            2 => Some(Self::InCrashRecovery),
            3 => Some(Self::InProduction),
            _ => None,
        }
    }
}

/// Binary metadata persisted in `$PGDATA/global/pg_control`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlFileData {
    pub system_identifier: u64,
    pub pg_control_version: u32,
    pub state: DbState,
    pub timeline_id: u32,
    pub check_point_lsn: Lsn,
    pub redo_lsn: Lsn,
    pub next_xid: TxnId,
    pub next_oid: Oid,
    pub blcksz: u32,
    pub relseg_size: u32,
    pub wal_seg_size: u64,
    pub data_checksum_version: u32,
}

impl ControlFileData {
    /// Creates a fresh bootstrap control record for `initdb`.
    pub const fn new_bootstrap(system_identifier: u64, data_checksums: bool) -> Self {
        Self {
            system_identifier,
            pg_control_version: PG_CONTROL_VERSION,
            state: DbState::Shutdowned,
            timeline_id: 1,
            check_point_lsn: 0,
            redo_lsn: 0,
            next_xid: FIRST_NORMAL_TXN_ID,
            next_oid: FIRST_NORMAL_OID,
            blcksz: BLCKSZ as u32,
            relseg_size: RELSEG_SIZE,
            wal_seg_size: WAL_SEGMENT_SIZE,
            data_checksum_version: if data_checksums { 1 } else { 0 },
        }
    }

    #[inline]
    pub const fn checksums_enabled(&self) -> bool {
        self.data_checksum_version > 0
    }

    /// Encodes `ControlFileData` + CRC32C into an 8 KB block buffer.
    pub fn to_block_bytes(&self) -> [u8; PG_CONTROL_FILE_SIZE] {
        let mut buf = [0u8; PG_CONTROL_FILE_SIZE];
        buf[0..8].copy_from_slice(&self.system_identifier.to_le_bytes());
        buf[8..12].copy_from_slice(&self.pg_control_version.to_le_bytes());
        buf[12..16].copy_from_slice(&(self.state as u32).to_le_bytes());
        buf[16..20].copy_from_slice(&self.timeline_id.to_le_bytes());
        buf[20..28].copy_from_slice(&self.check_point_lsn.to_le_bytes());
        buf[28..36].copy_from_slice(&self.redo_lsn.to_le_bytes());
        buf[36..40].copy_from_slice(&self.next_xid.to_le_bytes());
        buf[40..44].copy_from_slice(&self.next_oid.to_le_bytes());
        buf[44..48].copy_from_slice(&self.blcksz.to_le_bytes());
        buf[48..52].copy_from_slice(&self.relseg_size.to_le_bytes());
        buf[52..60].copy_from_slice(&self.wal_seg_size.to_le_bytes());
        buf[60..64].copy_from_slice(&self.data_checksum_version.to_le_bytes());

        let crc = crc32c(&buf[..CONTROL_PAYLOAD_LEN]);
        buf[64..68].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    /// Decodes and validates an 8 KB `pg_control` block, verifying CRC32C and page size compatibility.
    pub fn from_block_bytes(buf: &[u8]) -> Result<Self, StorageError> {
        if buf.len() != PG_CONTROL_FILE_SIZE {
            return Err(StorageError::ControlFileCorrupted {
                reason: "unexpected pg_control file size",
            });
        }

        let stored_crc = u32::from_le_bytes([buf[64], buf[65], buf[66], buf[67]]);
        let computed_crc = crc32c(&buf[..CONTROL_PAYLOAD_LEN]);
        if stored_crc != computed_crc {
            return Err(StorageError::ControlFileCorrupted {
                reason: "pg_control CRC32C mismatch",
            });
        }

        let u32_at = |o: usize| u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
        let u64_at = |o: usize| {
            u64::from_le_bytes([
                buf[o],
                buf[o + 1],
                buf[o + 2],
                buf[o + 3],
                buf[o + 4],
                buf[o + 5],
                buf[o + 6],
                buf[o + 7],
            ])
        };

        let pg_control_version = u32_at(8);
        if pg_control_version != PG_CONTROL_VERSION {
            return Err(StorageError::ControlFileCorrupted {
                reason: "incompatible pg_control_version",
            });
        }

        let state = DbState::from_u32(u32_at(12)).ok_or(StorageError::ControlFileCorrupted {
            reason: "invalid DbState enum discriminant",
        })?;

        let blcksz = u32_at(44);
        if blcksz as usize != BLCKSZ {
            return Err(StorageError::ControlFileCorrupted {
                reason: "cluster BLCKSZ does not match compiled 8192-byte page size",
            });
        }

        Ok(Self {
            system_identifier: u64_at(0),
            pg_control_version,
            state,
            timeline_id: u32_at(16),
            check_point_lsn: u64_at(20),
            redo_lsn: u64_at(28),
            next_xid: u32_at(36),
            next_oid: u32_at(40),
            blcksz,
            relseg_size: u32_at(48),
            wal_seg_size: u64_at(52),
            data_checksum_version: u32_at(60),
        })
    }

    /// Writes `pg_control` as a single 8 KB block write and optionally `fsync`s the file.
    pub fn write_to_file(&self, path: &Path, fsync: bool) -> Result<(), StorageError> {
        let block = self.to_block_bytes();
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        file.write_all(&block)?;
        if fsync {
            file.sync_all()?;
        }
        Ok(())
    }

    /// Reads and validates `pg_control` from disk.
    pub fn read_from_file(path: &Path) -> Result<Self, StorageError> {
        let mut file = File::open(path)?;
        let mut buf = Vec::with_capacity(PG_CONTROL_FILE_SIZE);
        file.read_to_end(&mut buf)?;
        Self::from_block_bytes(&buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_file_round_trip_and_crc_detection() {
        let ctrl = ControlFileData::new_bootstrap(0xCAFE_BABE_1234_5678, true);
        let mut bytes = ctrl.to_block_bytes();
        let decoded = ControlFileData::from_block_bytes(&bytes).expect("valid control file");
        assert_eq!(decoded, ctrl);

        bytes[10] ^= 0xFF;
        assert!(matches!(
            ControlFileData::from_block_bytes(&bytes),
            Err(StorageError::ControlFileCorrupted { .. })
        ));
    }
}
