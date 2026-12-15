//! `$PGDATA` cluster bootstrap (`initdb`) and startup directory verification.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use lokey_common::{
    BOOTSTRAP_TXN_ID, FROZEN_TXN_ID, POSTGRES_DB_OID, PgDataPaths, TEMPLATE1_DB_OID,
};

use crate::config::PgConfig;
use crate::control::ControlFileData;
use crate::error::StorageError;
use crate::page::BLCKSZ;

/// 2-bit CLOG status for a committed transaction (`XID_COMMITTED = 0x01` in PostgreSQL `clog.h`).
const XACT_STATUS_COMMITTED: u8 = 0b01;

/// Bootstrapped `$PGDATA` cluster handle bundling resolved paths, `postgresql.conf`, and `pg_control`.
#[derive(Debug, Clone)]
pub struct ClusterDataDir {
    pub paths: PgDataPaths,
    pub config: PgConfig,
    pub control: ControlFileData,
}

impl ClusterDataDir {
    /// Bootstraps a fresh `$PGDATA` directory layout matching PostgreSQL `initdb`:
    ///
    /// ```text
    /// $PGDATA/
    /// ├── base/
    /// │   ├── 1/                 (template1)
    /// │   └── 5/                 (default 'postgres' database)
    /// ├── global/
    /// │   └── pg_control         (8 KB CRC32C-protected control file)
    /// ├── pg_wal/                (16 MiB WAL segment directory)
    /// ├── pg_xact/
    /// │   └── 0000               (initial CLOG page with XIDs 1 & 2 committed)
    /// └── postgresql.conf        (cluster configuration)
    /// ```
    pub fn initdb(root: impl Into<PathBuf>, config: PgConfig) -> Result<Self, StorageError> {
        let paths = PgDataPaths::new(root);
        let root_path = paths.root();

        if root_path.exists() && fs::read_dir(root_path)?.next().is_some() {
            return Err(StorageError::ClusterDirNotEmpty(root_path.to_path_buf()));
        }

        fs::create_dir_all(paths.database_dir(TEMPLATE1_DB_OID))?;
        fs::create_dir_all(paths.database_dir(POSTGRES_DB_OID))?;
        fs::create_dir_all(paths.global_dir())?;
        fs::create_dir_all(paths.pg_wal_dir())?;
        fs::create_dir_all(paths.pg_xact_dir())?;

        // 1. Write postgresql.conf
        config.write_to_file(&paths.postgresql_conf_path())?;

        // 2. Bootstrap pg_xact/0000 (initial 8 KB CLOG page marking BOOTSTRAP_TXN_ID=1
        //    and FROZEN_TXN_ID=2 as committed, 2 bits per XID -> 4 XIDs per byte).
        let mut xact_page = [0u8; BLCKSZ];
        set_xid_committed_in_clog_page(&mut xact_page, BOOTSTRAP_TXN_ID);
        set_xid_committed_in_clog_page(&mut xact_page, FROZEN_TXN_ID);
        let mut xact_file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(paths.xact_segment_path(0))?;
        xact_file.write_all(&xact_page)?;
        if config.fsync {
            xact_file.sync_all()?;
        }

        // 3. Write global/pg_control
        let sys_id = generate_system_identifier();
        let control = ControlFileData::new_bootstrap(sys_id, config.data_checksums);
        control.write_to_file(&paths.pg_control_path(), config.fsync)?;

        Ok(Self {
            paths,
            config,
            control,
        })
    }

    /// Opens and validates an existing `$PGDATA` directory on server startup.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let paths = PgDataPaths::new(root);

        for required in [
            paths.base_dir(),
            paths.database_dir(TEMPLATE1_DB_OID),
            paths.database_dir(POSTGRES_DB_OID),
            paths.global_dir(),
            paths.pg_wal_dir(),
            paths.pg_xact_dir(),
            paths.postgresql_conf_path(),
            paths.pg_control_path(),
        ] {
            if !required.exists() {
                return Err(StorageError::MissingClusterPath(required));
            }
        }

        let config = PgConfig::load_from_file(&paths.postgresql_conf_path())?;
        let control = ControlFileData::read_from_file(&paths.pg_control_path())?;

        Ok(Self {
            paths,
            config,
            control,
        })
    }
}

fn set_xid_committed_in_clog_page(page: &mut [u8; BLCKSZ], xid: u32) {
    let byte_idx = (xid as usize) / 4;
    let bit_shift = ((xid as usize) % 4) * 2;
    page[byte_idx] &= !(0b11 << bit_shift);
    page[byte_idx] |= XACT_STATUS_COMMITTED << bit_shift;
}

fn generate_system_identifier() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    nanos ^ ((std::process::id() as u64) << 32)
}
