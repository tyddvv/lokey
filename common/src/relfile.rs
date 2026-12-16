//! PostgreSQL relation addressing (`RelFileLocator`, `ForkNumber`) and `$PGDATA` path layout.

use std::fmt;
use std::path::{Path, PathBuf};

/// Object identifier (`Oid` in PostgreSQL).
pub type Oid = u32;

/// Physical file number of a relation within a tablespace/database (`RelFileNumber` in PG 16+).
pub type RelFileNumber = u32;

pub const INVALID_OID: Oid = 0;

/// Template database cloned on `CREATE DATABASE` (`template1`).
pub const TEMPLATE1_DB_OID: Oid = 1;

/// Default user-facing database created by `initdb` (`postgres`).
pub const POSTGRES_DB_OID: Oid = 5;

/// Default per-database tablespace (`pg_default` -> `$PGDATA/base/<db_oid>/`).
pub const DEFAULTTABLESPACE_OID: Oid = 1663;

/// Cluster-wide shared catalog tablespace (`pg_global` -> `$PGDATA/global/`).
pub const GLOBALTABLESPACE_OID: Oid = 1664;

/// First OID / `RelFileNumber` assigned to user-created objects (`FirstNormalObjectId`).
pub const FIRST_NORMAL_OID: Oid = 16_384;

/// Default number of 8 KB blocks per 1 GiB relation segment file (`131,072 * 8,192 = 1 GiB`).
pub const RELSEG_SIZE: u32 = 131_072;

/// Default WAL segment file size in bytes (16 MiB).
pub const WAL_SEGMENT_SIZE: u64 = 16 * 1024 * 1024;

/// Physical fork of a relation (`ForkNumber` in PostgreSQL `common/relpath.h`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForkNumber {
    /// Main data heap or index pages (`16384`).
    Main = 0,
    /// Free Space Map fork (`16384_fsm`).
    Fsm = 1,
    /// Visibility Map fork (`16384_vm`).
    Vm = 2,
    /// Unlogged relation initialization fork (`16384_init`).
    Init = 3,
}

impl ForkNumber {
    /// Filename suffix appended to the `RelFileNumber` before any `.segno` extension.
    #[inline]
    pub const fn file_suffix(self) -> &'static str {
        match self {
            Self::Main => "",
            Self::Fsm => "_fsm",
            Self::Vm => "_vm",
            Self::Init => "_init",
        }
    }
}

/// Physical identity of a relation on disk (`RelFileLocator` in PostgreSQL `relfilelocator.h`).
///
/// Routes relation files either to `$PGDATA/base/<db_oid>/<rel_number>` (when
/// `spc_oid == DEFAULTTABLESPACE_OID`) or `$PGDATA/global/<rel_number>` (when
/// `spc_oid == GLOBALTABLESPACE_OID` and `db_oid == 0`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RelFileLocator {
    pub spc_oid: Oid,
    pub db_oid: Oid,
    pub rel_number: RelFileNumber,
}

impl RelFileLocator {
    /// Constructs a locator in `pg_default` (`$PGDATA/base/<db_oid>/<rel_number>`).
    #[inline]
    pub const fn new_in_db(db_oid: Oid, rel_number: RelFileNumber) -> Self {
        Self {
            spc_oid: DEFAULTTABLESPACE_OID,
            db_oid,
            rel_number,
        }
    }

    /// Constructs a cluster-wide relation locator in `pg_global` (`$PGDATA/global/<rel_number>`).
    #[inline]
    pub const fn new_global(rel_number: RelFileNumber) -> Self {
        Self {
            spc_oid: GLOBALTABLESPACE_OID,
            db_oid: INVALID_OID,
            rel_number,
        }
    }
}

/// Validation failure when resolving a [`RelFileLocator`] to an on-disk path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelPathError {
    InvalidRelNumber,
    GlobalTablespaceWithNonZeroDb(Oid),
    DefaultTablespaceWithZeroDb,
    UnsupportedTablespace(Oid),
}

impl fmt::Display for RelPathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRelNumber => write!(f, "rel_number cannot be 0"),
            Self::GlobalTablespaceWithNonZeroDb(db) => {
                write!(f, "pg_global relation must have db_oid == 0, got {db}")
            }
            Self::DefaultTablespaceWithZeroDb => {
                write!(f, "pg_default relation must specify a non-zero db_oid")
            }
            Self::UnsupportedTablespace(spc) => write!(f, "unsupported tablespace OID: {spc}"),
        }
    }
}

impl std::error::Error for RelPathError {}

/// Deterministic path resolver for a PostgreSQL-compatible `$PGDATA` directory hierarchy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgDataPaths {
    root: PathBuf,
}

impl PgDataPaths {
    #[inline]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[inline]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `$PGDATA/base` — per-database relation directories.
    #[inline]
    pub fn base_dir(&self) -> PathBuf {
        self.root.join("base")
    }

    /// `$PGDATA/base/<db_oid>` — directory holding all relation files for `db_oid`.
    #[inline]
    pub fn database_dir(&self, db_oid: Oid) -> PathBuf {
        self.base_dir().join(db_oid.to_string())
    }

    /// `$PGDATA/global` — cluster-wide catalogs and `pg_control`.
    #[inline]
    pub fn global_dir(&self) -> PathBuf {
        self.root.join("global")
    }

    /// `$PGDATA/global/pg_control` — cluster control state file.
    #[inline]
    pub fn pg_control_path(&self) -> PathBuf {
        self.global_dir().join("pg_control")
    }

    /// `$PGDATA/pg_wal` — 16 MiB write-ahead log segments.
    #[inline]
    pub fn pg_wal_dir(&self) -> PathBuf {
        self.root.join("pg_wal")
    }

    /// `$PGDATA/pg_wal/<24-char hex>` matching PostgreSQL `XLogFileName` for 16 MiB segments.
    pub fn wal_segment_path(&self, timeline_id: u32, seg_no: u64) -> PathBuf {
        let segs_per_xlog_id = (1u64 << 32) / WAL_SEGMENT_SIZE;
        let log_id = (seg_no / segs_per_xlog_id) as u32;
        let log_seg = (seg_no % segs_per_xlog_id) as u32;
        self.pg_wal_dir()
            .join(format!("{timeline_id:08X}{log_id:08X}{log_seg:08X}"))
    }

    /// `$PGDATA/pg_xact` — transaction commit status log (CLOG) segments.
    #[inline]
    pub fn pg_xact_dir(&self) -> PathBuf {
        self.root.join("pg_xact")
    }

    /// `$PGDATA/pg_xact/<4-char hex>` (e.g. `0000`, `0001`).
    pub fn xact_segment_path(&self, seg_no: u32) -> PathBuf {
        self.pg_xact_dir().join(format!("{seg_no:04X}"))
    }

    /// `$PGDATA/postgresql.conf` — main cluster configuration file.
    #[inline]
    pub fn postgresql_conf_path(&self) -> PathBuf {
        self.root.join("postgresql.conf")
    }

    /// Parent directory for a relation locator (`$PGDATA/base/<db_oid>` or `$PGDATA/global`).
    pub fn relation_dir(&self, locator: RelFileLocator) -> Result<PathBuf, RelPathError> {
        if locator.rel_number == INVALID_OID {
            return Err(RelPathError::InvalidRelNumber);
        }
        match locator.spc_oid {
            DEFAULTTABLESPACE_OID => {
                if locator.db_oid == INVALID_OID {
                    return Err(RelPathError::DefaultTablespaceWithZeroDb);
                }
                Ok(self.database_dir(locator.db_oid))
            }
            GLOBALTABLESPACE_OID => {
                if locator.db_oid != INVALID_OID {
                    return Err(RelPathError::GlobalTablespaceWithNonZeroDb(locator.db_oid));
                }
                Ok(self.global_dir())
            }
            other => Err(RelPathError::UnsupportedTablespace(other)),
        }
    }

    /// Full filesystem path to segment `seg_no` of `(locator, fork)`, matching PostgreSQL `relpath.c`:
    /// - `seg_no == 0`: `<dir>/<rel_number><fork_suffix>` (e.g. `base/5/16384`, `base/5/16384_fsm`)
    /// - `seg_no > 0`:  `<dir>/<rel_number><fork_suffix>.<seg_no>` (e.g. `base/5/16384.1`, `base/5/16384_fsm.1`)
    pub fn relation_segment_path(
        &self,
        locator: RelFileLocator,
        fork: ForkNumber,
        seg_no: u32,
    ) -> Result<PathBuf, RelPathError> {
        let dir = self.relation_dir(locator)?;
        let suffix = fork.file_suffix();
        let filename = if seg_no == 0 {
            format!("{}{suffix}", locator.rel_number)
        } else {
            format!("{}{suffix}.{seg_no}", locator.rel_number)
        };
        Ok(dir.join(filename))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pgdata_paths_match_postgres_conventions() {
        let layout = PgDataPaths::new("/var/lib/lokey/data");

        let student = RelFileLocator::new_in_db(POSTGRES_DB_OID, FIRST_NORMAL_OID);
        assert_eq!(
            layout
                .relation_segment_path(student, ForkNumber::Main, 0)
                .expect("valid"),
            PathBuf::from("/var/lib/lokey/data/base/5/16384")
        );
        assert_eq!(
            layout
                .relation_segment_path(student, ForkNumber::Main, 2)
                .expect("valid"),
            PathBuf::from("/var/lib/lokey/data/base/5/16384.2")
        );
        assert_eq!(
            layout
                .relation_segment_path(student, ForkNumber::Fsm, 0)
                .expect("valid"),
            PathBuf::from("/var/lib/lokey/data/base/5/16384_fsm")
        );
        assert_eq!(
            layout
                .relation_segment_path(student, ForkNumber::Fsm, 1)
                .expect("valid"),
            PathBuf::from("/var/lib/lokey/data/base/5/16384_fsm.1")
        );
        assert_eq!(
            layout
                .relation_segment_path(student, ForkNumber::Vm, 0)
                .expect("valid"),
            PathBuf::from("/var/lib/lokey/data/base/5/16384_vm")
        );

        let pg_database = RelFileLocator::new_global(1262);
        assert_eq!(
            layout
                .relation_segment_path(pg_database, ForkNumber::Main, 0)
                .expect("valid"),
            PathBuf::from("/var/lib/lokey/data/global/1262")
        );

        assert_eq!(
            layout.wal_segment_path(1, 1),
            PathBuf::from("/var/lib/lokey/data/pg_wal/000000010000000000000001")
        );
        assert_eq!(
            layout.wal_segment_path(1, 256),
            PathBuf::from("/var/lib/lokey/data/pg_wal/000000010000000100000000")
        );
        assert_eq!(
            layout.xact_segment_path(0),
            PathBuf::from("/var/lib/lokey/data/pg_xact/0000")
        );
        assert_eq!(
            layout.pg_control_path(),
            PathBuf::from("/var/lib/lokey/data/global/pg_control")
        );
        assert_eq!(
            layout.postgresql_conf_path(),
            PathBuf::from("/var/lib/lokey/data/postgresql.conf")
        );
    }
}
