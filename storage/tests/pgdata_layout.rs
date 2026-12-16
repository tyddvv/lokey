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
    let rel = RelFileLocator::new_in_db(POSTGRES_DB_OID, 16_384);

    for expected_blk in 0..10u32 {
        let mut p = Page::new_heap();
        let payload = format!("heap_block_payload_{expected_blk:04}");
        p.add_item(payload.as_bytes()).expect("add item");
        let allocated = smgr
            .extend_page(rel, ForkNumber::Main, &mut p)
            .expect("extend");
        assert_eq!(allocated, expected_blk);
    }

    assert_eq!(smgr.nblocks(rel, ForkNumber::Main).expect("nblocks"), 10);
    assert!(tmp.0.join("base/5/16384").is_file()); // blocks 0..4
    assert!(tmp.0.join("base/5/16384.1").is_file()); // blocks 4..8
    assert!(tmp.0.join("base/5/16384.2").is_file()); // blocks 8..10

    for blk in (0..10u32).rev() {
        let mut p = Page::new_heap();
        smgr.read_page(rel, ForkNumber::Main, blk, &mut p)
            .expect("read across segments");
        let expected = format!("heap_block_payload_{blk:04}");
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
        smgr.read_page(rel, ForkNumber::Main, 5, &mut corrupted),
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

#[test]
fn full_heap_crud_hot_update_defrag_and_truncate_on_raw_files() {
    use lokey_common::ItemPointerData;
    use lokey_storage::{
        DataType, Datum, HeapTupleHeaderData, LpFlags, PgNumeric, decode_row, encode_row,
        heap_infomask, heap_infomask2,
    };

    let tmp = TempPgData::new("heap_crud");
    let cluster = ClusterDataDir::initdb(
        &tmp.0,
        PgConfig {
            fsync: false,
            data_checksums: true,
            ..PgConfig::default()
        },
    )
    .expect("initdb");
    let smgr = MdStorageManager::with_options(cluster.paths.clone(), 4, true, false, 16);
    let orders_rel = RelFileLocator::new_in_db(POSTGRES_DB_OID, FIRST_NORMAL_OID);

    let orders_schema = [
        DataType::Int8,    // order_id
        DataType::Int8,    // created_at_ms
        DataType::Numeric, // unit_price NUMERIC(18,8)
        DataType::Numeric, // quantity NUMERIC(18,8)
        DataType::Numeric, // total_amount NUMERIC(18,8)
        DataType::Boolean, // is_priority
        DataType::Boolean, // is_active
    ];

    let make_row = |order_id: i64, price_e8: i128, qty_e8: i128, total_e8: i128, priority: bool| {
        [
            Datum::Int8(order_id),
            Datum::Int8(1_672_531_200_123),
            Datum::Numeric(PgNumeric::from_scaled_i128(price_e8, 8).expect("price")),
            Datum::Numeric(PgNumeric::from_scaled_i128(qty_e8, 8).expect("qty")),
            Datum::Numeric(PgNumeric::from_scaled_i128(total_e8, 8).expect("total")),
            Datum::Bool(priority),
            Datum::Bool(true),
        ]
    };

    let mut page = Page::new_heap();
    let mut data_buf = Vec::new();
    let mut null_buf = Vec::new();

    // 1. INSERT two rows into block 0; verify self-referencing `t_ctid`.
    let row1 = make_row(1001, 6_423_150_000_000, 12_500_000, 802_893_750_000, false);
    let mask1 = encode_row(&orders_schema, &row1, &mut data_buf, &mut null_buf).expect("encode 1");
    let hdr1 = HeapTupleHeaderData {
        t_xmin: 10,
        t_xmax: 0,
        t_cid: 0,
        t_ctid: ItemPointerData::INVALID,
        t_infomask2: orders_schema.len() as u16,
        t_infomask: mask1 | heap_infomask::HEAP_XMIN_COMMITTED | heap_infomask::HEAP_XMAX_INVALID,
        t_hoff: HeapTupleHeaderData::compute_hoff(orders_schema.len() as u16, !null_buf.is_empty()),
    };
    let (slot1, tid1) = page
        .insert_heap_tuple(0, &hdr1, None, &data_buf)
        .expect("insert row 1");
    assert_eq!(slot1, 1);
    assert_eq!(tid1, ItemPointerData::new(0, 1));

    let row2 = make_row(1002, 6_423_200_000_000, 50_000_000, 3_211_600_000_000, true);
    let mask2 = encode_row(&orders_schema, &row2, &mut data_buf, &mut null_buf).expect("encode 2");
    let hdr2 = HeapTupleHeaderData { t_xmin: 11, ..hdr1 };
    let _ = mask2;
    let (slot2, tid2) = page
        .insert_heap_tuple(0, &hdr2, None, &data_buf)
        .expect("insert row 2");
    assert_eq!(slot2, 2);
    assert_eq!(tid2, ItemPointerData::new(0, 2));

    // 2. HOT UPDATE row 1 -> new version at slot 3; chain slot 1 `t_ctid -> (0, 3)`.
    let row1_v2 = make_row(1001, 6_423_500_000_000, 12_500_000, 802_937_500_000, false);
    let mask1_v2 =
        encode_row(&orders_schema, &row1_v2, &mut data_buf, &mut null_buf).expect("encode v2");
    let hdr1_v2 = HeapTupleHeaderData {
        t_xmin: 12,
        t_xmax: 0,
        t_cid: 0,
        t_ctid: ItemPointerData::INVALID,
        t_infomask2: (orders_schema.len() as u16) | heap_infomask2::HEAP_ONLY_TUPLE,
        t_infomask: mask1_v2
            | heap_infomask::HEAP_XMIN_COMMITTED
            | heap_infomask::HEAP_XMAX_INVALID,
        t_hoff: HeapTupleHeaderData::compute_hoff(orders_schema.len() as u16, false),
    };
    let (slot3, tid3) = page
        .insert_heap_tuple(0, &hdr1_v2, None, &data_buf)
        .expect("insert v2");
    assert_eq!(slot3, 3);
    page.mark_tuple_updated(slot1, 12, 0, tid3, true)
        .expect("mark old updated");

    let old_v1 = page.get_heap_tuple(slot1).expect("ok").expect("present");
    assert_eq!(old_v1.header.t_xmax, 12);
    assert_eq!(old_v1.header.t_ctid, tid3);
    assert_ne!(
        old_v1.header.t_infomask2 & heap_infomask2::HEAP_HOT_UPDATED,
        0
    );

    // 3. DELETE row 2, prune slot 1 -> LP_REDIRECT(3) and slot 2 -> LP_DEAD, then defragment!
    page.mark_tuple_deleted(slot2, 13, 0).expect("delete row 2");
    page.set_item_redirect(slot1, slot3).expect("hot redirect");
    page.mark_item_dead(slot2).expect("mark dead");
    let reclaimed = page.repair_fragmentation().expect("defragment");
    assert!(reclaimed >= 100);
    assert_eq!(
        page.get_item_id(slot1).expect("slot1").lp_flags(),
        LpFlags::Redirect
    );
    assert_eq!(page.get_item_id(slot1).expect("slot1").lp_off(), slot3);
    assert_eq!(
        page.get_item_id(slot2).expect("slot2").lp_flags(),
        LpFlags::Dead
    );

    // Persist block 0 to disk, plus 6 extra blocks (blocks 0..7 across `.0` and `.1` segments).
    smgr.extend_page(orders_rel, ForkNumber::Main, &mut page)
        .expect("persist blk 0");
    for _ in 1..7 {
        let mut blank = Page::new_heap();
        smgr.extend_page(orders_rel, ForkNumber::Main, &mut blank)
            .expect("extend");
    }
    assert!(tmp.0.join("base/5/16384.1").is_file());

    // 4. SELECT back from raw disk file via redirect slot 1 -> target slot 3 and decode row!
    let mut disk_page = Page::new_heap();
    smgr.read_page(orders_rel, ForkNumber::Main, 0, &mut disk_page)
        .expect("read blk 0");
    let lp1 = disk_page.get_item_id(1).expect("lp1");
    assert_eq!(lp1.lp_flags(), LpFlags::Redirect);
    let target_slot = lp1.lp_off();
    let live_tup = disk_page
        .get_heap_tuple(target_slot)
        .expect("valid")
        .expect("live");
    assert_eq!(live_tup.header.t_ctid, ItemPointerData::new(0, 3));

    let mut decoded = Vec::new();
    decode_row(&orders_schema, &live_tup, &mut decoded).expect("decode row");
    assert_eq!(decoded, row1_v2);

    // 5. Truncate relation from 7 blocks down to 2 blocks (unlinks segment `.1`!) and then to 0.
    smgr.truncate_fork(orders_rel, ForkNumber::Main, 2)
        .expect("truncate to 2");
    assert_eq!(
        smgr.nblocks(orders_rel, ForkNumber::Main).expect("nblocks"),
        2
    );
    assert!(!tmp.0.join("base/5/16384.1").exists());

    smgr.truncate_fork(orders_rel, ForkNumber::Main, 0)
        .expect("truncate to 0");
    assert_eq!(
        smgr.nblocks(orders_rel, ForkNumber::Main).expect("nblocks"),
        0
    );
    assert!(tmp.0.join("base/5/16384").is_file());
}
