//! End-to-end PostgreSQL TOAST (>2 KB inline compression and out-of-line multi-page chunk overflow) tests.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use lokey_common::{
    FIRST_NORMAL_OID, ForkNumber, ItemPointerData, Oid, POSTGRES_DB_OID, RelFileLocator,
};
use lokey_storage::{
    ClusterDataDir, DataType, Datum, HeapTupleHeaderData, MdStorageManager, Page, PgConfig,
    SIZEOF_TOAST_POINTER_VARLENA, TOAST_TUPLE_TARGET, ToastTable, decode_row, heap_infomask,
};

struct TempPgData(PathBuf);

impl TempPgData {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "lokey_toast_test_{tag}_{}_{seq}",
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
fn external_toast_slices_100kb_rows_across_overflow_pages_and_reclaims_via_fsm() {
    let tmp = TempPgData::new("overflow");
    let cluster = ClusterDataDir::initdb(
        &tmp.0,
        PgConfig {
            fsync: false,
            data_checksums: true,
            ..PgConfig::default()
        },
    )
    .expect("initdb");
    let smgr = MdStorageManager::from_cluster(&cluster);

    // Main table `foo(id INT, data INT, contents TEXT, attachment BYTEA)` at 16384;
    // Companion TOAST table `pg_toast_16384` at 16390.
    let main_rel = RelFileLocator::new_in_db(POSTGRES_DB_OID, FIRST_NORMAL_OID);
    let toast_rel_id = 16_390;
    let toast_table = ToastTable::new(&smgr, POSTGRES_DB_OID, toast_rel_id);

    let schema = [
        DataType::Int4,
        DataType::Int4,
        DataType::Text,
        DataType::Bytea,
    ];

    // 1. 72 KB compressible Markdown/SQL document (compressed size > 2 KB so it STILL externalizes!)
    let mut big_doc = String::with_capacity(75_000);
    for i in 0..1_200 {
        big_doc.push_str(&format!(
            "Section {i:04}: CREATE TABLE foo_{i} (id INT PRIMARY KEY, payload TEXT);\n"
        ));
    }
    assert!(big_doc.len() > 70_000);

    // 2. 45 KB incompressible pseudo-random binary payload (spans 23 chunks across 6 TOAST pages!)
    let mut random_blob = vec![0u8; 45_000];
    let mut lcg = 0xDEAD_BEEFu32;
    for b in &mut random_blob {
        lcg = lcg.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *b = (lcg >> 24) as u8;
    }

    let input_row = [
        Datum::Int4(1),
        Datum::Int4(42),
        Datum::text(&big_doc),
        Datum::bytea(&random_blob),
    ];

    let mut next_value_id: Oid = 1;
    let mut main_data = Vec::new();
    let mut main_nulls = Vec::new();
    let infomask = toast_table
        .toast_and_encode_row(
            &mut next_value_id,
            100,
            0,
            &schema,
            &input_row,
            &mut main_data,
            &mut main_nulls,
        )
        .expect("toast_and_encode_row");

    // Verify main tuple shrunk from ~117 KB down to 44 bytes (4B + 4B + 18B ToastPtr + 18B ToastPtr)!
    assert_ne!(infomask & heap_infomask::HEAP_HASEXTERNAL, 0);
    assert_eq!(main_data.len(), 4 + 4 + 2 * SIZEOF_TOAST_POINTER_VARLENA);
    assert!(24 + main_data.len() <= TOAST_TUPLE_TARGET);

    let mut main_page = Page::new_heap();
    let hdr = HeapTupleHeaderData {
        t_xmin: 100,
        t_xmax: 0,
        t_cid: 0,
        t_ctid: ItemPointerData::INVALID,
        t_infomask2: schema.len() as u16,
        t_infomask: infomask
            | heap_infomask::HEAP_XMIN_COMMITTED
            | heap_infomask::HEAP_XMAX_INVALID,
        t_hoff: HeapTupleHeaderData::compute_hoff(schema.len() as u16, false),
    };
    let (slot, _) = main_page
        .insert_heap_tuple(0, &hdr, None, &main_data)
        .expect("insert main tuple");
    smgr.extend_page(main_rel, ForkNumber::Main, &mut main_page)
        .expect("persist main page");

    // Confirm companion TOAST table files `base/5/16390` and `base/5/16390_fsm` exist on disk.
    assert!(tmp.0.join("base/5/16390").is_file());
    assert!(tmp.0.join("base/5/16390_fsm").is_file());
    let toast_blocks_before = smgr
        .nblocks(toast_table.locator(), ForkNumber::Main)
        .expect("toast nblocks");
    assert!(toast_blocks_before >= 6);

    // Reload main page from disk: raw `decode_row` inspects the 18-byte `ToastPointer`s directly...
    let mut loaded_main = Page::new_heap();
    smgr.read_page(main_rel, ForkNumber::Main, 0, &mut loaded_main)
        .expect("read main");
    let tup = loaded_main.get_heap_tuple(slot).expect("ok").expect("live");

    let mut raw_cols = Vec::new();
    decode_row(&schema, &tup, &mut raw_cols).expect("raw decode");
    let (ptr_text, ptr_blob) = match (&raw_cols[2], &raw_cols[3]) {
        (Datum::ToastPointer(p1), Datum::ToastPointer(p2)) => (*p1, *p2),
        other => panic!("expected two ToastPointers, got {other:?}"),
    };
    assert!(ptr_text.is_compressed);
    assert!(ptr_text.ext_size < ptr_text.raw_size);
    assert!(!ptr_blob.is_compressed);
    assert_eq!(ptr_blob.ext_size as usize, random_blob.len());

    // ...and `decode_and_detoast_row` transparently reassembles & decompresses all 117 KB!
    let mut detoasted_cols = Vec::new();
    toast_table
        .decode_and_detoast_row(&schema, &tup, &mut detoasted_cols)
        .expect("detoast row");
    assert_eq!(detoasted_cols, input_row);

    // Delete `ptr_blob` with immediate reclamation and store a new 40 KB blob:
    // `_fsm` must reuse the freed TOAST pages without extending `16390`!
    let removed_chunks = toast_table
        .delete_external_value(&ptr_blob, 101, 0, true)
        .expect("delete toast chunks");
    assert_eq!(removed_chunks, 23);

    let replacement_blob = vec![0x5Au8; 40_000];
    let _new_ptr = toast_table
        .store_external_bytes(&replacement_blob, next_value_id, 102, 0)
        .expect("reuse freed toast pages");
    let toast_blocks_after = smgr
        .nblocks(toast_table.locator(), ForkNumber::Main)
        .expect("toast nblocks after");
    assert_eq!(toast_blocks_after, toast_blocks_before);
}
