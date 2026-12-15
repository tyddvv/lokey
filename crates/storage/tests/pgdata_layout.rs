//! End-to-end `$PGDATA` directory layout, segment rollover, checksum, FSM, and VM tests.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use lokey_common::{
    FIRST_NORMAL_OID, ForkNumber, POSTGRES_DB_OID, RelFileLocator, TEMPLATE1_DB_OID,
};
use lokey_storage::{
    ClusterDataDir, FreeSpaceMap, MdStorageManager, Page, PgConfig, StorageError, VisibilityMap,
    VmFlags,
};

struct TempPgData(PathBuf);

impl TempPgData {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "lokey_pgdata_test_{tag}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempPgData {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn initdb_creates_exact_postgres_directory_hierarchy_and_forks() {
    let tmp = TempPgData::new("hierarchy");
    let cfg = PgConfig {
        fsync: false,
        data_checksums: true,
        ..PgConfig::default()
    };

    let cluster = ClusterDataDir::initdb(&tmp.0, cfg.clone()).expect("initdb succeeds");

    // Re-running initdb on non-empty $PGDATA must fail safely.
    assert!(matches!(
        ClusterDataDir::initdb(&tmp.0, cfg),
        Err(StorageError::ClusterDirNotEmpty(_))
    ));

    // Verify top-level $PGDATA layout from specification.
    assert!(tmp.0.join("base").is_dir());
    assert!(
        tmp.0
            .join("base")
            .join(TEMPLATE1_DB_OID.to_string())
            .is_dir()
    );
    assert!(
        tmp.0
            .join("base")
            .join(POSTGRES_DB_OID.to_string())
            .is_dir()
    );
    assert!(tmp.0.join("global").is_dir());
    assert!(tmp.0.join("global/pg_control").is_file());
    assert!(tmp.0.join("pg_wal").is_dir());
    assert!(tmp.0.join("pg_xact").is_dir());
    assert!(tmp.0.join("pg_xact/0000").is_file());
    assert!(tmp.0.join("postgresql.conf").is_file());

    // Create relation 16384 (main, _fsm, _vm) and index/relation 16389 inside base/5/.
    let smgr = MdStorageManager::from_cluster(&cluster);
    let rel_16384 = RelFileLocator::new_in_db(POSTGRES_DB_OID, FIRST_NORMAL_OID);
    let rel_16389 = RelFileLocator::new_in_db(POSTGRES_DB_OID, 16_389);

    let mut page0 = Page::new_heap();
    page0.add_item(b"student_row_1").expect("insert item");
    let blk0 = smgr
        .extend_page(rel_16384, ForkNumber::Main, &mut page0)
        .expect("extend 16384");
    assert_eq!(blk0, 0);

    let fsm = FreeSpaceMap::new(&smgr);
    fsm.record_free_space(rel_16384, blk0, page0.heap_free_space())
        .expect("record fsm");

    let vm = VisibilityMap::new(&smgr);
    vm.set(rel_16384, blk0, VmFlags::ALL_VISIBLE)
        .expect("set vm");

    smgr.create_fork(rel_16389, ForkNumber::Main)
        .expect("create 16389");

    assert!(tmp.0.join("base/5/16384").is_file());
    assert!(tmp.0.join("base/5/16384_fsm").is_file());
    assert!(tmp.0.join("base/5/16384_vm").is_file());
    assert!(tmp.0.join("base/5/16389").is_file());

    // Reopen cluster from disk and verify pg_control, page contents, FSM, and VM survive intact.
    let reopened = ClusterDataDir::open(&tmp.0).expect("open cluster");
    assert_eq!(
        reopened.control.system_identifier,
        cluster.control.system_identifier
    );

    let smgr2 = MdStorageManager::from_cluster(&reopened);
    let mut loaded = Page::new_heap();
    smgr2
        .read_page(rel_16384, ForkNumber::Main, 0, &mut loaded)
        .expect("read checksummed page");
    assert_eq!(
        loaded.get_item(1).expect("valid").expect("present"),
        b"student_row_1"
    );

    let fsm2 = FreeSpaceMap::new(&smgr2);
    assert_eq!(
        fsm2.search_page_with_space(rel_16384, 512)
            .expect("fsm search"),
        Some(0)
    );

    let vm2 = VisibilityMap::new(&smgr2);
    let status = vm2.status(rel_16384, 0).expect("vm status");
    assert!(status.is_all_visible());
    assert!(!status.is_all_frozen());
}

#[test]
fn segment_rollover_fd_eviction_and_disk_corruption_detection() {
    let tmp = TempPgData::new("rollover");
    let cluster = ClusterDataDir::initdb(
        &tmp.0,
        PgConfig {
            fsync: false,
            data_checksums: true,
            ..PgConfig::default()
        },
    )
    .expect("initdb");

    // Use 4 blocks per segment and tiny VFD cache (8 FDs) to exercise `.1`, `.2` rollover & LRU eviction.
    let smgr = MdStorageManager::with_options(cluster.paths.clone(), 4, true, false, 8);
    let trades = RelFileLocator::new_in_db(POSTGRES_DB_OID, 16_384);

    for expected_blk in 0..10u32 {
        let mut p = Page::new_heap();
        let payload = format!("btc_trade_block_{expected_blk:04}");
        p.add_item(payload.as_bytes()).expect("add item");
        let allocated = smgr
            .extend_page(trades, ForkNumber::Main, &mut p)
            .expect("extend");
        assert_eq!(allocated, expected_blk);
    }

    assert_eq!(smgr.nblocks(trades, ForkNumber::Main).expect("nblocks"), 10);
    assert!(tmp.0.join("base/5/16384").is_file()); // blocks 0..4
    assert!(tmp.0.join("base/5/16384.1").is_file()); // blocks 4..8
    assert!(tmp.0.join("base/5/16384.2").is_file()); // blocks 8..10

    for blk in (0..10u32).rev() {
        let mut p = Page::new_heap();
        smgr.read_page(trades, ForkNumber::Main, blk, &mut p)
            .expect("read across segments");
        let expected = format!("btc_trade_block_{blk:04}");
        assert_eq!(
            p.get_item(1).expect("ok").expect("live"),
            expected.as_bytes()
        );
    }

    // Flip 1 bit on disk inside segment `.1` (block 5 -> local block 1 at byte offset 8192 + 100).
    let seg1 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(tmp.0.join("base/5/16384.1"))
        .expect("open seg1");
    let mut byte = [0u8; 1];
    seg1.read_at(&mut byte, 8192 + 100).expect("pread byte");
    byte[0] ^= 0x04;
    seg1.write_at(&byte, 8192 + 100)
        .expect("pwrite flipped byte");

    let mut corrupted = Page::new_heap();
    assert!(matches!(
        smgr.read_page(trades, ForkNumber::Main, 5, &mut corrupted),
        Err(StorageError::ChecksumMismatch { block_num: 5, .. })
    ));
}

#[test]
fn fsm_and_vm_span_multiple_metadata_pages() {
    let tmp = TempPgData::new("fsm_vm_multipage");
    let cluster = ClusterDataDir::initdb(
        &tmp.0,
        PgConfig {
            fsync: false,
            ..PgConfig::default()
        },
    )
    .expect("initdb");
    let smgr = MdStorageManager::from_cluster(&cluster);
    let rel = RelFileLocator::new_in_db(POSTGRES_DB_OID, 16_384);

    // Heap block 5,000 lands on FSM page 1 (5000 > 4082).
    let fsm = FreeSpaceMap::new(&smgr);
    fsm.record_free_space(rel, 12, 256).expect("fsm blk 12");
    fsm.record_free_space(rel, 5_000, 4_096)
        .expect("fsm blk 5000");

    assert_eq!(
        fsm.search_page_with_space(rel, 2_048).expect("search 2KB"),
        Some(5_000)
    );
    assert_eq!(
        fsm.search_page_with_space(rel, 7_000).expect("search 7KB"),
        None
    );

    // Heap block 40,000 lands on VM page 1 (40000 > 32672).
    let vm = VisibilityMap::new(&smgr);
    vm.set(rel, 40_000, VmFlags::ALL_FROZEN)
        .expect("set frozen");
    let flags = vm.status(rel, 40_000).expect("read flags");
    assert!(flags.is_all_visible());
    assert!(flags.is_all_frozen());

    vm.clear(rel, 40_000).expect("clear flags");
    let cleared = vm.status(rel, 40_000).expect("read cleared");
    assert!(!cleared.is_all_visible());
    assert!(!cleared.is_all_frozen());
}
